use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, Sender, channel},
};

use super::guidelines::PlaylistGuidelines;
use super::library::{LibraryIndex, parse_song_name};
use super::backfill::{
    BackfillTarget, MetadataBackfillMode, NetworkMetadataBackend, TrackMetadataUpdate,
    run_metadata_backfill_with_backend,
};
use super::recommend::{
    ARTIST_PROFILE_CACHE_FILE, LbRateLimiter, MbRateLimiter, RecommendedTrack,
    StreamingConfigSnapshot, artists_match, fetch_recording_metadata_batch,
    generate_recommendations, load_artist_profile_cache, lookup_recording_with_mbid,
    normalize_artist_name, resolve_artist_profile, sanitize_filename, save_artist_profile_cache,
};
use super::scoring::{
    ScoringContext, canonical_track_key, is_track_allowed, rank_candidates_for_ui,
};
use super::tags::{TagProfile, split_genre_and_mood};
use super::track_cache::{MetadataLookupStatus, TrackFacts, file_mtime_secs, update_cache_locked};
use super::ytdlp;

/// How many of the library's most-represented artists to use as recommendation
/// seeds per refresh. Independent of `recommendations_per_fetch` (which caps the
/// final result count) — a wider seed pool gives `generate_recommendations` more
/// chances to find candidates before falling back or running out.
const SEED_ARTIST_COUNT: usize = 8;

/// How many yt-dlp search results to consider per track when picking the best match.
const SEARCH_RESULT_COUNT: u32 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamingDisplayMode {
    Recommendations,
    Search { query: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshMode {
    /// Populates Streaming View UI once ready + adds to global/coordinator pools.
    UiAndPool,
    /// Silent background refresh (streaming cadence or post-refresh preload). Never alters UI list.
    PoolOnly,
}

#[derive(Clone, Debug, Default)]
pub struct DownloadOptions {
    pub ytdlp_path: String,
    pub ffmpeg_path: String,
    pub download_format: crate::configuration::DownloadFormat,
    pub mp4: crate::configuration::Mp4Config,
    pub metadata: crate::configuration::MetadataConfig,
    pub track_cache_path: Option<PathBuf>,
    pub artist_profile_cache_path: Option<PathBuf>,
}

impl DownloadOptions {
    pub fn from_streaming(cfg: &crate::configuration::StreamingConfig) -> Self {
        Self {
            ytdlp_path: cfg.ytdlp_path.clone(),
            ffmpeg_path: cfg.ffmpeg_path.clone(),
            download_format: cfg.download_format,
            mp4: cfg.mp4.clone(),
            metadata: cfg.metadata.clone(),
            track_cache_path: None,
            artist_profile_cache_path: None,
        }
    }

    pub fn with_cache_paths(mut self, track_cache: PathBuf, artist_cache: PathBuf) -> Self {
        self.track_cache_path = Some(track_cache);
        self.artist_profile_cache_path = Some(artist_cache);
        self
    }
}

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

struct StagingDirGuard(PathBuf);

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn move_staged_file(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(src, dst)?;
            let _ = std::fs::remove_file(src);
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadOrigin {
    Manual {
        playlist_dir: PathBuf,
        insert_after_key: Option<String>,
    },
    Streaming {
        playlist_dir: PathBuf,
    },
}

#[derive(Clone, Debug, Default)]
pub struct TrackContext {
    pub recording_mbid: Option<String>,
    pub artists: Vec<String>,
    pub tag_profile: TagProfile,
}

pub enum StreamingEvent {
    RecommendationsReady {
        generation: u64,
        tracks: Vec<RecommendedTrack>,
        playlist_profile: TagProfile,
        seed_artists: Vec<String>,
        ui_tracks: Vec<RecommendedTrack>,
        update_ui: bool,
    },
    RecommendationsFailed {
        generation: u64,
        error: String,
        ui_tracks: Vec<RecommendedTrack>,
        update_ui: bool,
    },
    SearchResultsReady(String, Vec<RecommendedTrack>),
    SearchResultsFailed(String, String),
    DownloadStarted(String),
    DownloadStatus(String, String),
    DownloadComplete {
        in_flight_key: String,
        song_key: String,
        path: PathBuf,
        origin: DownloadOrigin,
        recording_mbid: Option<String>,
        artists: Vec<String>,
        tags: Vec<(String, f32)>,
    },
    DownloadFailed(String, String),
    LyricsBackfillStarted {
        generation: u64,
        total: usize,
    },
    LyricsBackfillUpdated {
        generation: u64,
        path: PathBuf,
        granularity: super::lyrics::SyncGranularity,
    },
    LyricsBackfillFinished {
        generation: u64,
        checked: usize,
        updated: usize,
        skipped: usize,
        failed: usize,
    },
    MetadataBackfillStarted {
        generation: u64,
        total: usize,
    },
    TrackMetadataUpdated {
        generation: u64,
        update: TrackMetadataUpdate,
    },
    MetadataBackfillFinished {
        generation: u64,
        checked: usize,
        updated: usize,
        embedded: usize,
        skipped: usize,
        failed: usize,
    },
}

/// Owns the channel and in-memory state for the streaming feature. Lives in the
/// app's top-level state alongside `PlayerSession`, polled once per main-loop
/// iteration exactly like the existing Discord-presence/media-controls channel.
pub struct StreamingSession {
    pub recommendations: Vec<RecommendedTrack>,
    pub global_pool: Vec<RecommendedTrack>,
    pub unshown_pool: Vec<RecommendedTrack>,
    pub in_flight: HashSet<String>,
    pub refreshing: bool,
    pub searching: bool,
    pub display_mode: StreamingDisplayMode,
    pub ui_refresh_pending: bool,
    pub refresh_generation: u64,
    backfill_generation: Arc<AtomicU64>,
    metadata_generation: Arc<AtomicU64>,
    metadata_backfill_mode_this_gen: Option<MetadataBackfillMode>,
    pub ui_batch_size: usize,
    pub last_manual_anchor: Option<String>,
    pub guidelines: PlaylistGuidelines,
    pub playlist_profile: TagProfile,
    pub seed_artists: Vec<String>,
    pub library_artists: Vec<String>,
    pub track_contexts: HashMap<String, TrackContext>,
    pub scoring_context: ScoringContext,
    models_dir: Option<PathBuf>,
    tx: Sender<StreamingEvent>,
    rx: Receiver<StreamingEvent>,
}

impl StreamingSession {
    pub fn new() -> Self {
        Self::with_batch_size(8)
    }

    pub fn with_batch_size(ui_batch_size: usize) -> Self {
        let (tx, rx) = channel();
        Self {
            recommendations: Vec::new(),
            global_pool: Vec::new(),
            unshown_pool: Vec::new(),
            in_flight: HashSet::new(),
            refreshing: false,
            searching: false,
            display_mode: StreamingDisplayMode::Recommendations,
            ui_refresh_pending: false,
            refresh_generation: 0,
            backfill_generation: Arc::new(AtomicU64::new(0)),
            metadata_generation: Arc::new(AtomicU64::new(0)),
            metadata_backfill_mode_this_gen: None,
            ui_batch_size: ui_batch_size.max(1),
            last_manual_anchor: None,
            guidelines: PlaylistGuidelines::default(),
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            library_artists: Vec::new(),
            track_contexts: HashMap::new(),
            scoring_context: ScoringContext::default(),
            models_dir: None,
            tx,
            rx,
        }
    }

    pub fn with_models_dir(mut self, models_dir: PathBuf) -> Self {
        self.models_dir = Some(models_dir);
        self
    }

    pub fn set_guidelines(&mut self, guidelines: PlaylistGuidelines) {
        self.guidelines = guidelines.clone();
        self.scoring_context.guidelines = guidelines;
    }

    pub fn update_scoring_context(&mut self, ctx: ScoringContext) {
        self.scoring_context = ctx;
    }

    pub fn register_track_context(&mut self, song_key: String, ctx: TrackContext) {
        self.track_contexts.insert(song_key, ctx);
    }

    pub fn active_track_profile(
        &self,
        song_key: Option<&str>,
        song_path: Option<&str>,
        artist_cache_path: &Path,
    ) -> Option<TagProfile> {
        if let Some(key) = song_key
            && let Some(ctx) = self.track_contexts.get(key)
            && !ctx.tag_profile.is_empty()
        {
            return Some(ctx.tag_profile.clone());
        }

        let mut combined = TagProfile::default();
        if let Some(path_str) = song_path
            && !path_str.is_empty()
        {
            let file_tags = ytdlp::read_track_genre_and_mood(Path::new(path_str));
            if !file_tags.is_empty() {
                combined.merge_profile(&TagProfile::from_raw_names(&file_tags, 1.0), 1.0);
            }
        }

        if let Some(key) = song_key {
            let (artists, _) = parse_song_name(key);
            if !artists.is_empty() {
                let cache = load_artist_profile_cache(artist_cache_path, None);
                for artist in artists {
                    let norm = normalize_artist_name(&artist);
                    if let Some(entry) = cache.get(&norm)
                        && !entry.tags.is_empty()
                    {
                        combined.merge_profile(&TagProfile::from_weighted_pairs(&entry.tags), 0.75);
                    }
                }
            }
        }

        if combined.is_empty() {
            None
        } else {
            Some(combined)
        }
    }

    pub fn backfill_generation(&self) -> u64 {
        self.backfill_generation.load(Ordering::SeqCst)
    }

    pub fn metadata_generation(&self) -> u64 {
        self.metadata_generation.load(Ordering::SeqCst)
    }

    pub fn send_event(&self, event: StreamingEvent) {
        let _ = self.tx.send(event);
    }

    /// Invalidates any in-flight recommendation refreshes and clears all per-playlist pools.
    pub fn invalidate_and_clear_for_playlist_switch(&mut self) {
        self.refresh_generation += 1;
        self.backfill_generation.fetch_add(1, Ordering::SeqCst);
        self.metadata_generation.fetch_add(1, Ordering::SeqCst);
        self.metadata_backfill_mode_this_gen = None;
        self.refreshing = false;
        self.ui_refresh_pending = false;
        self.display_mode = StreamingDisplayMode::Recommendations;
        self.last_manual_anchor = None;
        self.recommendations.clear();
        self.global_pool.clear();
        self.unshown_pool.clear();
        self.playlist_profile = TagProfile::default();
        self.seed_artists.clear();
        self.library_artists.clear();
        self.track_contexts.clear();
        self.scoring_context = ScoringContext {
            guidelines: self.guidelines.clone(),
            ..Default::default()
        };
    }

    fn merge_into_pools(&mut self, incoming: &[RecommendedTrack]) {
        for track in incoming {
            if !is_track_allowed(track, &self.guidelines, &self.library_artists) {
                continue;
            }
            let cand_key = canonical_track_key(&track.artists, &track.title);
            let exists = self.global_pool.iter().any(|existing| {
                (track.recording_mbid.is_some() && existing.recording_mbid == track.recording_mbid)
                    || canonical_track_key(&existing.artists, &existing.title) == cand_key
            });
            if !exists {
                self.global_pool.push(track.clone());
                self.unshown_pool.push(track.clone());
            }
        }
    }

    /// Draws up to `count` eligible unseen tracks from `unshown_pool` ranked by
    /// `scoring_context` (padding short tails from `global_pool` so UI slots stay full).
    pub fn take_next_ui_batch(&mut self, count: usize) -> Option<Vec<RecommendedTrack>> {
        if count == 0 {
            return None;
        }
        let guidelines = &self.guidelines;
        let lib_artists = &self.library_artists;
        self.unshown_pool
            .retain(|t| is_track_allowed(t, guidelines, lib_artists));
        if self.unshown_pool.is_empty() {
            return None;
        }

        let mut batch = rank_candidates_for_ui(
            &self.unshown_pool,
            &self.scoring_context,
            &self.library_artists,
            count,
        );
        if batch.is_empty() {
            return None;
        }
        for picked in &batch {
            let picked_key = canonical_track_key(&picked.artists, &picked.title);
            if let Some(pos) = self.unshown_pool.iter().position(|t| {
                (picked.recording_mbid.is_some() && t.recording_mbid == picked.recording_mbid)
                    || canonical_track_key(&t.artists, &t.title) == picked_key
            }) {
                self.unshown_pool.swap_remove(pos);
            }
        }

        if batch.len() < count && self.global_pool.len() > batch.len() {
            let remaining_pool: Vec<RecommendedTrack> = self
                .global_pool
                .iter()
                .filter(|t| {
                    let k = canonical_track_key(&t.artists, &t.title);
                    !batch.iter().any(|b| canonical_track_key(&b.artists, &b.title) == k)
                })
                .cloned()
                .collect();
            let needed = count - batch.len();
            batch.extend(rank_candidates_for_ui(
                &remaining_pool,
                &self.scoring_context,
                &self.library_artists,
                needed,
            ));
        }

        self.recommendations = batch.clone();
        self.ui_refresh_pending = false;
        Some(batch)
    }

    /// Scores up to `count` eligible tracks from `global_pool` into `self.recommendations`
    /// when returning to recommendations without unseen tracks left.
    pub fn restore_pool_batch_if_available(&mut self, count: usize) -> Option<Vec<RecommendedTrack>> {
        if self.global_pool.is_empty() || count == 0 {
            return None;
        }
        let batch = rank_candidates_for_ui(
            &self.global_pool,
            &self.scoring_context,
            &self.library_artists,
            count,
        );
        if batch.is_empty() {
            return None;
        }
        self.recommendations = batch.clone();
        Some(batch)
    }

    /// Spawns a background thread that builds fresh recommendations from the given
    /// library snapshot. `library` should be built fresh (via `LibraryIndex::from_song_keys`)
    /// right before calling this, so it reflects any tracks downloaded since the last
    /// refresh. No-ops if a refresh is already in flight.
    pub fn refresh_recommendations(
        &mut self,
        library: LibraryIndex,
        config: StreamingConfigSnapshot,
        profile_cache_path: PathBuf,
        mode: RefreshMode,
    ) {
        if mode == RefreshMode::UiAndPool {
            self.ui_refresh_pending = true;
        }
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.library_artists = library.artist_names();
        let generation = self.refresh_generation;
        let legacy_mbid_path = profile_cache_path
            .parent()
            .map(|p| p.join("mbid_cache.json"))
            .filter(|p| p != &profile_cache_path);
        let cache_file_path = if profile_cache_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "mbid_cache.json")
        {
            profile_cache_path
                .parent()
                .map(|p| p.join(ARTIST_PROFILE_CACHE_FILE))
                .unwrap_or_else(|| profile_cache_path.clone())
        } else {
            profile_cache_path.clone()
        };

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let seed_artists = library.seed_artists(SEED_ARTIST_COUNT);
            let result = generate_recommendations(
                &library,
                &seed_artists,
                &config,
                &cache_file_path,
                legacy_mbid_path.as_deref(),
            );
            let event = match result {
                Ok(batch) => StreamingEvent::RecommendationsReady {
                    generation,
                    tracks: batch.tracks,
                    playlist_profile: batch.playlist_profile,
                    seed_artists: batch.seed_artists,
                    ui_tracks: Vec::new(),
                    update_ui: false,
                },
                Err(e) => StreamingEvent::RecommendationsFailed {
                    generation,
                    error: e.to_string(),
                    ui_tracks: Vec::new(),
                    update_ui: false,
                },
            };
            let _ = tx.send(event);
        });
    }

    /// Spawns a background thread that searches for tracks or direct URLs using yt-dlp,
    /// populating recommendations with the results.
    pub fn search(&mut self, query: String, ytdlp_path: String, max_results: usize) {
        self.display_mode = StreamingDisplayMode::Search {
            query: query.clone(),
        };
        self.ui_refresh_pending = false;
        if self.searching {
            return;
        }
        self.searching = true;

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ytdlp::search_query_or_url(&ytdlp_path, &query, max_results as u32);
            let event = match result {
                Ok(candidates) => {
                    let tracks: Vec<RecommendedTrack> = candidates
                        .into_iter()
                        .map(|c| ytdlp::parse_candidate(c, &query))
                        .collect();
                    StreamingEvent::SearchResultsReady(query, tracks)
                }
                Err(e) => StreamingEvent::SearchResultsFailed(query, e.to_string()),
            };
            let _ = tx.send(event);
        });
    }

    /// Spawns a background thread that downloads and extracts audio, tagging the resulting file.
    /// If `track.video_id` is already known (e.g. from a search result or direct URL), it skips
    /// re-searching and immediately downloads that exact target.
    pub fn start_download(
        &mut self,
        track: RecommendedTrack,
        download_dir: PathBuf,
        options: DownloadOptions,
        lyrics_config: crate::configuration::LyricsConfig,
        origin: DownloadOrigin,
    ) {
        let in_flight_key = sanitize_filename(&track.song_name());
        if self.in_flight.contains(&in_flight_key) {
            return;
        }
        self.in_flight.insert(in_flight_key.clone());

        let models_dir = self.models_dir.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(StreamingEvent::DownloadStarted(in_flight_key.clone()));

            let download_mbid = track.recording_mbid.clone();
            let download_tags = track.tags.clone();

            let result = (|| -> anyhow::Result<(
                String,
                PathBuf,
                Vec<String>,
                Option<String>,
                Vec<(String, f32)>,
            )> {
                let mut dl_mbid = download_mbid;
                let mut dl_tags = download_tags;
                let sync_cached_track =
                    |path: &Path,
                     artists: &[String],
                     title: &str,
                     mbid: &mut Option<String>,
                     tags: &mut Vec<(String, f32)>| {
                        if tags.is_empty() {
                            let disk = ytdlp::read_track_genre_and_mood(path);
                            if !disk.is_empty() {
                                *tags = TagProfile::from_raw_names(&disk, 1.0).into_sorted_pairs();
                            }
                        }
                        if mbid.is_none() {
                            *mbid = ytdlp::read_track_recording_mbid(path);
                        }
                        if let Some(ref tc_path) = options.track_cache_path
                            && (!tags.is_empty() || mbid.is_some())
                        {
                            let profile = TagProfile::from_weighted_pairs(tags);
                            let (genre, mood) = split_genre_and_mood(&profile);
                            let key = canonical_track_key(artists, title);
                            let path_key = super::cache::normalize_cache_key(path);
                            let mtime = file_mtime_secs(path);
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let embedded = !ytdlp::read_track_genre_and_mood(path).is_empty()
                                || ytdlp::read_track_recording_mbid(path).is_some();
                            let status = if embedded {
                                MetadataLookupStatus::EmbeddedTags
                            } else {
                                MetadataLookupStatus::Resolved
                            };
                            let _ = update_cache_locked(tc_path, |cache| {
                                cache.upsert_track(
                                    path_key,
                                    key,
                                    mtime,
                                    now,
                                    status,
                                    embedded,
                                    Some(TrackFacts {
                                        recording_mbid: mbid.clone(),
                                        artists: artists.to_vec(),
                                        genre,
                                        mood,
                                        tag_pairs: tags.clone(),
                                        release_year: None,
                                        duration_ms: track.duration_ms,
                                        updated_at: now,
                                    }),
                                );
                            });
                        }
                    };

                let ext = options.download_format.extension();
                let initial_song_key = sanitize_filename(&track.song_name());
                let initial_output_path = download_dir.join(format!("{}.{}", initial_song_key, ext));
                if initial_output_path.exists() {
                    log::debug!("Reusing cached media file: {:?}", initial_output_path);
                    sync_cached_track(
                        &initial_output_path,
                        &track.artists,
                        &track.title,
                        &mut dl_mbid,
                        &mut dl_tags,
                    );
                    return Ok((
                        initial_song_key,
                        initial_output_path,
                        track.artists.clone(),
                        dl_mbid,
                        dl_tags,
                    ));
                }

                let video_id = if let Some(id) = &track.video_id {
                    id.clone()
                } else {
                    let query = ytdlp::search_query(&track);
                    let candidates = ytdlp::search(&options.ytdlp_path, &query, SEARCH_RESULT_COUNT)?;
                    let artist_string = track.artists.join(", ");
                    let best = ytdlp::pick_best(
                        &candidates,
                        &artist_string,
                        &track.title,
                        track.duration_ms.map(|ms| ms as f64 / 1000.0),
                        options.download_format,
                    )
                    .ok_or_else(|| {
                        anyhow::anyhow!("no matching search results for {}", query)
                    })?;
                    best.id.clone()
                };

                // Tier 2: Skip redundant MusicBrainz lookup when ListenBrainz already supplied MBID + metadata.
                let (final_artists, final_title, album) = if track.recording_mbid.is_some()
                    && !track.artists.is_empty()
                    && !track.title.trim().is_empty()
                {
                    (track.artists.clone(), track.title.clone(), track.album.clone())
                } else if let Some(primary_artist) = track.artists.first() {
                    let mut limiter = MbRateLimiter::new();
                    if let Some(mb_res) =
                        lookup_recording_with_mbid(primary_artist, &track.title, &mut limiter)
                    {
                        if dl_mbid.is_none() {
                            dl_mbid = mb_res.recording_mbid;
                        }
                        let mut combined = mb_res.artists;
                        if track.artists.len() > 1 {
                            for extra in &track.artists[1..] {
                                if !combined.iter().any(|a| artists_match(a, extra)) {
                                    combined.push(extra.clone());
                                }
                            }
                        }
                        (combined, mb_res.title, mb_res.album)
                    } else {
                        (track.artists.clone(), track.title.clone(), track.album.clone())
                    }
                } else {
                    (track.artists.clone(), track.title.clone(), track.album.clone())
                };

                let final_song_name = if final_artists.is_empty() {
                    final_title.clone()
                } else {
                    format!("{} - {}", final_artists.join(", "), final_title)
                };
                let song_key = sanitize_filename(&final_song_name);

                let output_path = download_dir.join(format!("{}.{}", song_key, ext));
                if output_path.exists() {
                    log::debug!("Reusing cached media file: {:?}", output_path);
                    sync_cached_track(
                        &output_path,
                        &final_artists,
                        &final_title,
                        &mut dl_mbid,
                        &mut dl_tags,
                    );
                    return Ok((song_key, output_path, final_artists, dl_mbid, dl_tags));
                }

                let staging_id = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
                let staging_dir = download_dir.join(format!(
                    ".retro_dl_{}_{}",
                    std::process::id(),
                    staging_id
                ));
                std::fs::create_dir_all(&staging_dir)?;
                let _staging_guard = StagingDirGuard(staging_dir.clone());
                let staged_media = staging_dir.join(format!("media.{}", ext));

                ytdlp::download_media(
                    &options.ytdlp_path,
                    &options.ffmpeg_path,
                    options.download_format,
                    &options.mp4,
                    &video_id,
                    &staged_media,
                )?;

                if options.download_format == crate::configuration::DownloadFormat::Mp4 {
                    let audio_supported =
                        crate::playback::is_symphonia_audio_supported(&staged_media);
                    let profile = options.mp4.resolve_profile();
                    let staged_processed = staging_dir.join("processed.mp4");
                    if ytdlp::build_ffmpeg_mp4_args(
                        &staged_media,
                        &staged_processed,
                        &profile,
                        audio_supported,
                    )
                    .is_some()
                    {
                        let _ = tx.send(StreamingEvent::DownloadStatus(
                            in_flight_key.clone(),
                            format!("Processing MP4: {}", song_key),
                        ));
                        if ytdlp::process_mp4_with_ffmpeg(
                            &options.ffmpeg_path,
                            &staged_media,
                            &staged_processed,
                            &options.mp4,
                            audio_supported,
                        )? {
                            // Keep staged_media path aligned with the sibling .jpg thumbnail.
                            move_staged_file(&staged_processed, &staged_media)?;
                        }
                    }
                }

                let url = if video_id.starts_with("http://") || video_id.starts_with("https://") {
                    video_id
                } else {
                    format!("https://www.youtube.com/watch?v={}", video_id)
                };

                // Fetch lyrics if enabled
                let mut lyrics_str: Option<String> = None;
                let mut pending_lrc_save: Option<String> = None;
                let duration_secs = ytdlp::read_track_metadata(&staged_media).duration_secs;
                if lyrics_config.enabled {
                    let query = super::lyrics::LyricsQuery {
                        artists: &final_artists,
                        title: &final_title,
                        album: album.as_deref(),
                        duration_secs,
                        video_url_or_id: Some(&url),
                        ytdlp_path: Some(&options.ytdlp_path),
                        apple_developer_token: lyrics_config.apple_developer_token.as_deref(),
                        genius_access_token: lyrics_config.genius_access_token.as_deref(),
                    };
                    if let Some(mut track_lyrics) = super::lyrics::fetch_best_lyrics(&query) {
                        if lyrics_config.prefer_synced
                            && lyrics_config.alignment.enabled
                            && lyrics_config.alignment.auto_align_on_download
                            && let Some(ref mdir) = models_dir
                        {
                            let outcome = super::align_adapter::enhance_lyrics_with_alignment(
                                &staged_media,
                                &mut track_lyrics,
                                &lyrics_config.alignment,
                                mdir,
                                &|| false,
                            );
                            if let super::align_adapter::AlignmentOutcome::FailedRetryable(ref err) =
                                outcome
                            {
                                log::warn!(
                                    "Download lyrics alignment skipped for {:?}: {}",
                                    staged_media,
                                    err
                                );
                            }
                        }
                        let content = serialize_track_lyrics(&track_lyrics, lyrics_config.prefer_synced);
                        if lyrics_config.save_lrc_file {
                            pending_lrc_save = Some(content.clone());
                        }
                        if lyrics_config.embed_in_audio {
                            lyrics_str = Some(content);
                        }
                    }
                }

                if dl_tags.is_empty() {
                    if let Some(ref mbid) = dl_mbid {
                        let mut lb_limiter = LbRateLimiter::new();
                        if let Ok(mut map) = fetch_recording_metadata_batch(
                            std::slice::from_ref(mbid),
                            &mut lb_limiter,
                        ) && let Some(meta) = map.remove(mbid)
                        {
                            dl_tags = meta.tags;
                        }
                    }
                    if dl_tags.is_empty()
                        && let Some(ref artist_cache_path) = options.artist_profile_cache_path
                        && !final_artists.is_empty()
                    {
                        let mut artist_cache = load_artist_profile_cache(artist_cache_path, None);
                        let mut mb_limiter = MbRateLimiter::new();
                        let mut combined = TagProfile::default();
                        let mut changed = false;
                        for artist in &final_artists {
                            let before = artist_cache.len();
                            if let Ok(prof) = resolve_artist_profile(
                                artist,
                                Some(&final_title),
                                &mut artist_cache,
                                &mut mb_limiter,
                            ) {
                                if artist_cache.len() != before {
                                    changed = true;
                                }
                                if !prof.tags.is_empty() {
                                    combined.merge_profile(
                                        &TagProfile::from_weighted_pairs(&prof.tags),
                                        1.0,
                                    );
                                }
                            }
                        }
                        if changed {
                            let _ = save_artist_profile_cache(artist_cache_path, &artist_cache);
                        }
                        if !combined.is_empty() {
                            dl_tags = combined.into_sorted_pairs();
                        }
                    }
                }

                let tag_profile = TagProfile::from_weighted_pairs(&dl_tags);
                let (genre, mood) = split_genre_and_mood(&tag_profile);
                let extra_payload = if options.metadata.embed_in_audio {
                    ytdlp::TrackTagWritePayload {
                        genre: genre.clone(),
                        mood: mood.clone(),
                        recording_mbid: dl_mbid.clone(),
                    }
                } else {
                    ytdlp::TrackTagWritePayload::default()
                };

                ytdlp::tag_file_with_metadata(
                    &staged_media,
                    &final_artists,
                    &final_title,
                    album.as_deref(),
                    &url,
                    lyrics_str.as_deref(),
                    &extra_payload,
                )?;
                move_staged_file(&staged_media, &output_path)?;
                if let Some(content) = pending_lrc_save {
                    let _ = ytdlp::save_lrc_file(&output_path, &content);
                }
                if let Some(ref tc_path) = options.track_cache_path
                    && (!dl_tags.is_empty() || dl_mbid.is_some())
                {
                    let embedded = options.metadata.embed_in_audio && !extra_payload.is_empty();
                    let status = if embedded {
                        MetadataLookupStatus::EmbeddedTags
                    } else {
                        MetadataLookupStatus::Resolved
                    };
                    let key = canonical_track_key(&final_artists, &final_title);
                    let path_key = super::cache::normalize_cache_key(&output_path);
                    let mtime = file_mtime_secs(&output_path);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = update_cache_locked(tc_path, |cache| {
                        cache.upsert_track(
                            path_key,
                            key,
                            mtime,
                            now,
                            status,
                            embedded,
                            Some(TrackFacts {
                                recording_mbid: dl_mbid.clone(),
                                artists: final_artists.clone(),
                                genre: genre.clone(),
                                mood: mood.clone(),
                                tag_pairs: dl_tags.clone(),
                                release_year: None,
                                duration_ms: track.duration_ms,
                                updated_at: now,
                            }),
                        );
                    });
                }
                Ok((song_key, output_path, final_artists, dl_mbid, dl_tags))
            })();

            let event = match result {
                Ok((song_key, path, final_artists, resolved_mbid, resolved_tags)) => {
                    StreamingEvent::DownloadComplete {
                        in_flight_key,
                        song_key,
                        path,
                        origin,
                        recording_mbid: resolved_mbid,
                        artists: final_artists,
                        tags: resolved_tags,
                    }
                }
                Err(e) => StreamingEvent::DownloadFailed(in_flight_key, e.to_string()),
            };
            let _ = tx.send(event);
        });
    }

    /// Spawns a sequential background worker that checks existing audio files for missing
    /// or lower-granularity lyrics and upgrades them toward word-synced lyrics.
    pub fn start_lyrics_backfill(
        &self,
        targets: Vec<PathBuf>,
        ytdlp_path: String,
        lyrics_config: crate::configuration::LyricsConfig,
        cache_path: PathBuf,
    ) {
        if !lyrics_config.enabled || targets.is_empty() {
            return;
        }
        let filtered: Vec<PathBuf> = targets
            .into_iter()
            .filter(|p| {
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                !self.in_flight.contains(&stem)
            })
            .collect();
        if filtered.is_empty() {
            return;
        }

        let backfill_gen = self.backfill_generation();
        let gen_arc = Arc::clone(&self.backfill_generation);
        let models_dir = self.models_dir.clone();
        let tx = self.tx.clone();

        std::thread::spawn(move || {
            let _ = tx.send(StreamingEvent::LyricsBackfillStarted {
                generation: backfill_gen,
                total: filtered.len(),
            });

            let mut cache = super::cache::LyricsBackfillCache::load(&cache_path);
            cache.prune_missing();
            let mut checked = 0usize;
            let mut updated = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            let mut runtime_unavailable = false;

            for path in filtered {
                if gen_arc.load(Ordering::SeqCst) != backfill_gen {
                    return;
                }

                let local_state = super::lyrics::inspect_local_lyrics_state(&path);
                let key = super::cache::normalize_cache_key(&path);

                if local_state.quality == super::lyrics::LocalLyricsQuality::Instrumental {
                    cache.clear(&key);
                    skipped += 1;
                    continue;
                }

                let wants_online_upgrade =
                    super::lyrics::should_attempt_upgrade(local_state, lyrics_config.prefer_synced);
                let wants_local_align = needs_local_alignment_catchup(
                    local_state,
                    &lyrics_config,
                    models_dir.is_some(),
                    runtime_unavailable,
                );

                if !wants_online_upgrade && !wants_local_align {
                    cache.clear(&key);
                    skipped += 1;
                    continue;
                }

                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let cooldown_hours = effective_backfill_cooldown_hours(local_state, &lyrics_config);
                if cache.should_skip(&key, cooldown_hours, now_secs) {
                    skipped += 1;
                    continue;
                }

                let meta = ytdlp::read_track_metadata(&path);
                let can_query_online = wants_online_upgrade && !meta.title.is_empty();
                if !can_query_online && !wants_local_align {
                    if let Some(status) = super::lyrics::state_to_backfill_status(local_state) {
                        cache.record(key, status, now_secs);
                    }
                    skipped += 1;
                    continue;
                }

                checked += 1;
                let mut track_updated = false;
                let mut track_write_failed = false;

                if can_query_online {
                    let query = super::lyrics::LyricsQuery {
                        artists: &meta.artists,
                        title: &meta.title,
                        album: meta.album.as_deref(),
                        duration_secs: meta.duration_secs,
                        video_url_or_id: meta.video_url.as_deref(),
                        ytdlp_path: Some(&ytdlp_path),
                        apple_developer_token: lyrics_config.apple_developer_token.as_deref(),
                        genius_access_token: lyrics_config.genius_access_token.as_deref(),
                    };
                    let fetched = super::lyrics::fetch_best_lyrics(&query);

                    if gen_arc.load(Ordering::SeqCst) != backfill_gen {
                        return;
                    }

                    if let Some(mut lyrics) =
                        fetched.filter(|l| super::lyrics::is_strict_upgrade(local_state, l))
                    {
                        let upgrading_ai_plain_to_sentence = local_state.quality
                            == super::lyrics::LocalLyricsQuality::AiWordFromPlain
                            && lyrics.granularity == super::lyrics::SyncGranularity::Sentence;

                        if lyrics_config.prefer_synced
                            && lyrics_config.alignment.enabled
                            && lyrics_config.alignment.auto_align_on_backfill
                            && !runtime_unavailable
                            && let Some(ref mdir) = models_dir
                        {
                            let outcome = super::align_adapter::enhance_lyrics_with_alignment(
                                &path,
                                &mut lyrics,
                                &lyrics_config.alignment,
                                mdir,
                                &|| gen_arc.load(Ordering::SeqCst) != backfill_gen,
                            );
                            match outcome {
                                super::align_adapter::AlignmentOutcome::UnavailablePermanent(_) => {
                                    runtime_unavailable = true;
                                }
                                super::align_adapter::AlignmentOutcome::FailedRetryable(ref err) => {
                                    log::warn!(
                                        "Backfill online alignment skipped for {:?}: {}",
                                        path,
                                        err
                                    );
                                }
                                _ => {}
                            }
                            if gen_arc.load(Ordering::SeqCst) != backfill_gen {
                                return;
                            }
                        }

                        if !(upgrading_ai_plain_to_sentence
                            && lyrics.granularity == super::lyrics::SyncGranularity::Sentence)
                        {
                            let (wrote_any, write_failed) =
                                persist_upgraded_lyrics(&path, &lyrics, &lyrics_config);
                            if wrote_any {
                                track_updated = true;
                                record_post_write_cache(
                                    &mut cache,
                                    &key,
                                    &path,
                                    &lyrics_config,
                                    models_dir.is_some(),
                                    runtime_unavailable,
                                    now_secs,
                                );
                                let _ = tx.send(StreamingEvent::LyricsBackfillUpdated {
                                    generation: backfill_gen,
                                    path: path.clone(),
                                    granularity: lyrics.granularity,
                                });
                                updated += 1;
                            } else if write_failed {
                                track_write_failed = true;
                                failed += 1;
                            }
                        }
                    }
                }

                if !track_updated
                    && !track_write_failed
                    && wants_local_align
                    && !runtime_unavailable
                    && let Some(ref mdir) = models_dir
                    && let Some((mut local_lyrics, _)) = super::lyrics::load_local_lyrics_for_alignment(
                        &path,
                        meta.duration_secs.map(|s| (s * 1000.0).round().max(0.0) as u64),
                    )
                {
                    let outcome = super::align_adapter::enhance_lyrics_with_alignment(
                        &path,
                        &mut local_lyrics,
                        &lyrics_config.alignment,
                        mdir,
                        &|| gen_arc.load(Ordering::SeqCst) != backfill_gen,
                    );
                    if gen_arc.load(Ordering::SeqCst) != backfill_gen {
                        return;
                    }
                    match outcome {
                        super::align_adapter::AlignmentOutcome::AlignedWords { .. }
                        | super::align_adapter::AlignmentOutcome::CalibratedOffset { .. } => {
                            let (wrote_any, write_failed) =
                                persist_upgraded_lyrics(&path, &local_lyrics, &lyrics_config);
                            if wrote_any {
                                track_updated = true;
                                record_post_write_cache(
                                    &mut cache,
                                    &key,
                                    &path,
                                    &lyrics_config,
                                    true,
                                    runtime_unavailable,
                                    now_secs,
                                );
                                let _ = tx.send(StreamingEvent::LyricsBackfillUpdated {
                                    generation: backfill_gen,
                                    path: path.clone(),
                                    granularity: local_lyrics.granularity,
                                });
                                updated += 1;
                            } else if write_failed {
                                failed += 1;
                            }
                        }
                        super::align_adapter::AlignmentOutcome::UnavailablePermanent(_) => {
                            runtime_unavailable = true;
                        }
                        super::align_adapter::AlignmentOutcome::FailedRetryable(ref err) => {
                            log::warn!("Local backfill alignment skipped for {:?}: {}", path, err);
                        }
                        super::align_adapter::AlignmentOutcome::Skipped => {}
                    }
                }

                if !track_updated && let Some(status) = super::lyrics::state_to_backfill_status(local_state) {
                    cache.record(key, status, now_secs);
                }

                let _ = cache.save(&cache_path);
                if can_query_online {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                }
            }

            let _ = cache.save(&cache_path);
            let _ = tx.send(StreamingEvent::LyricsBackfillFinished {
                generation: backfill_gen,
                checked,
                updated,
                skipped,
                failed,
            });
        });
    }

    pub fn start_metadata_backfill(
        &mut self,
        targets: Vec<BackfillTarget>,
        mode: MetadataBackfillMode,
        embed_in_audio: bool,
        cooldown_hours: u64,
        track_cache_path: PathBuf,
        artist_cache_path: PathBuf,
    ) {
        if targets.is_empty() {
            return;
        }
        if let Some(existing) = self.metadata_backfill_mode_this_gen
            && (existing == mode
                || (existing == MetadataBackfillMode::IndexAndEmbed
                    && mode == MetadataBackfillMode::IndexOnly))
        {
            return;
        }

        let filtered: Vec<BackfillTarget> = targets
            .into_iter()
            .filter(|t| {
                let stem = t
                    .path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                !self.in_flight.contains(&stem)
            })
            .collect();
        if filtered.is_empty() {
            return;
        }

        self.metadata_backfill_mode_this_gen = Some(mode);
        let expected_gen = self.metadata_generation();
        let gen_arc = Arc::clone(&self.metadata_generation);
        let tx = self.tx.clone();

        std::thread::spawn(move || {
            let _ = tx.send(StreamingEvent::MetadataBackfillStarted {
                generation: expected_gen,
                total: filtered.len(),
            });
            let mut backend = NetworkMetadataBackend::new(artist_cache_path);
            let summary = run_metadata_backfill_with_backend(
                &filtered,
                mode,
                embed_in_audio,
                cooldown_hours,
                &track_cache_path,
                &gen_arc,
                expected_gen,
                &mut backend,
                |update| {
                    let _ = tx.send(StreamingEvent::TrackMetadataUpdated {
                        generation: expected_gen,
                        update,
                    });
                },
            );
            let _ = tx.send(StreamingEvent::MetadataBackfillFinished {
                generation: expected_gen,
                checked: summary.checked,
                updated: summary.updated,
                embedded: summary.embedded,
                skipped: summary.skipped,
                failed: summary.failed,
            });
        });
    }

    /// Drains all pending events. Call once per main-loop iteration; the caller is
    /// responsible for acting on each event (updating `player.songs`, the
    /// recommendations Grid's labels, and the log).
    pub fn poll(&mut self) -> Vec<StreamingEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            match event {
                StreamingEvent::RecommendationsReady {
                    generation,
                    tracks,
                    playlist_profile,
                    seed_artists,
                    ..
                } => {
                    if generation != self.refresh_generation {
                        continue;
                    }
                    self.refreshing = false;
                    self.playlist_profile = playlist_profile.clone();
                    self.seed_artists = seed_artists.clone();
                    self.scoring_context.playlist_profile = playlist_profile.clone();
                    self.scoring_context.seed_artists = seed_artists.clone();
                    self.merge_into_pools(&tracks);

                    let should_update_ui = self.display_mode == StreamingDisplayMode::Recommendations
                        && self.ui_refresh_pending;
                    let mut ui_tracks = Vec::new();
                    if should_update_ui {
                        self.ui_refresh_pending = false;
                        if let Some(batch) = self.take_next_ui_batch(self.ui_batch_size) {
                            ui_tracks = batch;
                        } else if !self.recommendations.is_empty() {
                            ui_tracks = self.recommendations.clone();
                        } else if let Some(restored) =
                            self.restore_pool_batch_if_available(self.ui_batch_size)
                        {
                            ui_tracks = restored;
                        }
                    }

                    events.push(StreamingEvent::RecommendationsReady {
                        generation,
                        tracks,
                        playlist_profile,
                        seed_artists,
                        ui_tracks,
                        update_ui: should_update_ui,
                    });
                }
                StreamingEvent::RecommendationsFailed {
                    generation, error, ..
                } => {
                    if generation != self.refresh_generation {
                        continue;
                    }
                    self.refreshing = false;

                    let should_update_ui = self.display_mode == StreamingDisplayMode::Recommendations
                        && self.ui_refresh_pending;
                    let mut ui_tracks = Vec::new();
                    if should_update_ui {
                        self.ui_refresh_pending = false;
                        if !self.recommendations.is_empty() {
                            ui_tracks = self.recommendations.clone();
                        } else if let Some(restored) =
                            self.restore_pool_batch_if_available(self.ui_batch_size)
                        {
                            ui_tracks = restored;
                        }
                    }

                    events.push(StreamingEvent::RecommendationsFailed {
                        generation,
                        error,
                        ui_tracks,
                        update_ui: should_update_ui,
                    });
                }
                StreamingEvent::SearchResultsReady(query, tracks) => {
                    self.searching = false;
                    if matches!(&self.display_mode, StreamingDisplayMode::Search { query: q } if q == &query)
                    {
                        self.recommendations = tracks.clone();
                        events.push(StreamingEvent::SearchResultsReady(query, tracks));
                    }
                }
                StreamingEvent::SearchResultsFailed(query, err) => {
                    self.searching = false;
                    if matches!(&self.display_mode, StreamingDisplayMode::Search { query: q } if q == &query)
                    {
                        events.push(StreamingEvent::SearchResultsFailed(query, err));
                    }
                }
                StreamingEvent::DownloadComplete {
                    in_flight_key,
                    song_key,
                    path,
                    origin,
                    recording_mbid,
                    artists,
                    tags,
                } => {
                    self.in_flight.remove(&in_flight_key);
                    if self.in_flight.is_empty() {
                        self.last_manual_anchor = None;
                    }
                    events.push(StreamingEvent::DownloadComplete {
                        in_flight_key,
                        song_key,
                        path,
                        origin,
                        recording_mbid,
                        artists,
                        tags,
                    });
                }
                StreamingEvent::DownloadFailed(key, err) => {
                    self.in_flight.remove(&key);
                    if self.in_flight.is_empty() {
                        self.last_manual_anchor = None;
                    }
                    events.push(StreamingEvent::DownloadFailed(key, err));
                }
                StreamingEvent::DownloadStarted(key) => {
                    events.push(StreamingEvent::DownloadStarted(key));
                }
                StreamingEvent::DownloadStatus(key, status) => {
                    events.push(StreamingEvent::DownloadStatus(key, status));
                }
                StreamingEvent::LyricsBackfillStarted { generation, total } => {
                    if generation == self.backfill_generation() {
                        events.push(StreamingEvent::LyricsBackfillStarted { generation, total });
                    }
                }
                StreamingEvent::LyricsBackfillUpdated {
                    generation,
                    path,
                    granularity,
                } => {
                    if generation == self.backfill_generation() {
                        events.push(StreamingEvent::LyricsBackfillUpdated {
                            generation,
                            path,
                            granularity,
                        });
                    }
                }
                StreamingEvent::LyricsBackfillFinished {
                    generation,
                    checked,
                    updated,
                    skipped,
                    failed,
                } => {
                    if generation == self.backfill_generation() {
                        events.push(StreamingEvent::LyricsBackfillFinished {
                            generation,
                            checked,
                            updated,
                            skipped,
                            failed,
                        });
                    }
                }
                StreamingEvent::MetadataBackfillStarted { generation, total } => {
                    if generation == self.metadata_generation() {
                        events.push(StreamingEvent::MetadataBackfillStarted { generation, total });
                    }
                }
                StreamingEvent::TrackMetadataUpdated { generation, update } => {
                    if generation == self.metadata_generation() {
                        events.push(StreamingEvent::TrackMetadataUpdated { generation, update });
                    }
                }
                StreamingEvent::MetadataBackfillFinished {
                    generation,
                    checked,
                    updated,
                    embedded,
                    skipped,
                    failed,
                } => {
                    if generation == self.metadata_generation() {
                        events.push(StreamingEvent::MetadataBackfillFinished {
                            generation,
                            checked,
                            updated,
                            embedded,
                            skipped,
                            failed,
                        });
                    }
                }
            }
        }
        events
    }
}

impl Default for StreamingSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cached_recommendation_reuse() {
        let temp_dir = std::env::temp_dir().join(format!("retro_test_cache_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let track = RecommendedTrack {
            artists: vec!["Cached Artist".to_string()],
            title: "Cached Title".to_string(),
            source_artist: "Seed Artist".to_string(),
            recording_mbid: None,
            video_id: Some("cached_id_123".to_string()),
            ..Default::default()
        };
        let song_key = sanitize_filename(&track.song_name());
        let cached_file = temp_dir.join(format!("{}.mp3", song_key));
        std::fs::write(&cached_file, b"test cached audio content").unwrap();

        let mut session = StreamingSession::new();
        let lyrics_config = crate::configuration::LyricsConfig::default();
        let options = DownloadOptions {
            ytdlp_path: "nonexistent-ytdlp".to_string(),
            ffmpeg_path: "nonexistent-ffmpeg".to_string(),
            download_format: crate::configuration::DownloadFormat::Mp3,
            mp4: Default::default(),
            ..Default::default()
        };
        session.start_download(
            track,
            temp_dir.clone(),
            options,
            lyrics_config,
            DownloadOrigin::Streaming {
                playlist_dir: temp_dir.clone(),
            },
        );

        // Allow worker thread to detect existing file and emit DownloadComplete
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let events = session.poll();
            if events.iter().any(|e| matches!(
                e,
                StreamingEvent::DownloadComplete { path, origin, .. }
                    if path == &cached_file
                        && matches!(origin, DownloadOrigin::Streaming { playlist_dir } if playlist_dir == &temp_dir)
            )) {
                let _ = std::fs::remove_file(&cached_file);
                let _ = std::fs::remove_dir_all(&temp_dir);
                return;
            }
        }
        let _ = std::fs::remove_file(&cached_file);
        let _ = std::fs::remove_dir_all(&temp_dir);
        panic!("Timed out waiting for cached DownloadComplete event");
    }

    #[test]
    fn test_cached_mp4_reuse_ignores_other_format_mp3() {
        let temp_dir =
            std::env::temp_dir().join(format!("retro_test_cache_mp4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Use empty artists so the non-cache miss reaches ytdlp::download_media offline
        // without hitting MusicBrainz over HTTPS.
        let track = RecommendedTrack {
            artists: Vec::new(),
            title: "Cached MP4 Track".to_string(),
            source_artist: "Seed Artist".to_string(),
            recording_mbid: None,
            video_id: Some("cached_id_123".to_string()),
            ..Default::default()
        };
        let song_key = sanitize_filename(&track.song_name());
        // Only .mp3 exists while DownloadFormat::Mp4 is configured -> must NOT reuse .mp3.
        let mp3_file = temp_dir.join(format!("{}.mp3", song_key));
        let mp4_file = temp_dir.join(format!("{}.mp4", song_key));
        std::fs::write(&mp3_file, b"mp3").unwrap();

        let mut session = StreamingSession::new();
        let options = DownloadOptions {
            ytdlp_path: "nonexistent-ytdlp".to_string(),
            ffmpeg_path: "nonexistent-ffmpeg".to_string(),
            download_format: crate::configuration::DownloadFormat::Mp4,
            mp4: Default::default(),
            ..Default::default()
        };
        session.start_download(
            track.clone(),
            temp_dir.clone(),
            options.clone(),
            crate::configuration::LyricsConfig::default(),
            DownloadOrigin::Streaming {
                playlist_dir: temp_dir.clone(),
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_failure = false;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if matches!(ev, StreamingEvent::DownloadFailed(_, _)) {
                    saw_failure = true;
                }
            }
            if saw_failure {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_failure);

        // Now write .mp4 -> DownloadFormat::Mp4 reuses the cached .mp4.
        std::fs::write(&mp4_file, b"mp4").unwrap();
        session.start_download(
            track,
            temp_dir.clone(),
            options,
            crate::configuration::LyricsConfig::default(),
            DownloadOrigin::Streaming {
                playlist_dir: temp_dir.clone(),
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_mp4_complete = false;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if let StreamingEvent::DownloadComplete { path, .. } = ev {
                    assert_eq!(path, mp4_file);
                    saw_mp4_complete = true;
                }
            }
            if saw_mp4_complete {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_mp4_complete);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_display_mode_protects_search() {
        let mut session = StreamingSession::new();
        session.display_mode = StreamingDisplayMode::Search {
            query: "rock".to_string(),
        };

        let track = RecommendedTrack {
            artists: vec!["Artist".to_string()],
            title: "Title".to_string(),
            source_artist: "Seed".to_string(),
            recording_mbid: None,
            video_id: None,
            ..Default::default()
        };

        // Emit RecommendationsReady event while in Search mode
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: vec![track.clone()],
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let _ = session.poll();

        // Visible recommendations must NOT be overwritten by recommendations event!
        assert!(session.recommendations.is_empty());

        // Now emit SearchResultsReady for the matching query
        session.send_event(StreamingEvent::SearchResultsReady(
            "rock".to_string(),
            vec![track.clone()],
        ));
        let _ = session.poll();

        // Search results must populate recommendations
        assert_eq!(session.recommendations.len(), 1);
        assert_eq!(session.recommendations[0].title, "Title");
    }

    #[test]
    fn test_stale_search_dropped() {
        let mut session = StreamingSession::new();
        session.display_mode = StreamingDisplayMode::Search {
            query: "query_b".to_string(),
        };

        let track_a = RecommendedTrack {
            artists: vec!["Artist A".to_string()],
            title: "Song A".to_string(),
            source_artist: "Search".to_string(),
            recording_mbid: None,
            video_id: None,
            ..Default::default()
        };

        // Late response arrives for query_a
        session.send_event(StreamingEvent::SearchResultsReady(
            "query_a".to_string(),
            vec![track_a],
        ));
        let events = session.poll();

        // Late response for old query must be dropped
        assert!(events.is_empty());
        assert!(session.recommendations.is_empty());
    }

    fn dummy_track(artist: &str, title: &str) -> RecommendedTrack {
        RecommendedTrack {
            artists: vec![artist.to_string()],
            title: title.to_string(),
            source_artist: artist.to_string(),
            recording_mbid: None,
            video_id: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_recommendations_protection_blocks_background_refresh() {
        let mut session = StreamingSession::with_batch_size(2);
        session.ui_refresh_pending = true;

        let initial = vec![
            dummy_track("A", "1"),
            dummy_track("A", "2"),
            dummy_track("A", "3"),
        ];
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: initial,
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let events = session.poll();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            StreamingEvent::RecommendationsReady { update_ui: true, ui_tracks, .. } if ui_tracks.len() == 2
        ));
        let initial_shown = session.recommendations.clone();
        assert_eq!(initial_shown.len(), 2);
        assert!(!session.ui_refresh_pending);

        // Background PoolOnly refresh arrives while ui_refresh_pending is false
        let bg = vec![dummy_track("B", "4"), dummy_track("B", "5")];
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: bg,
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let bg_events = session.poll();
        assert!(matches!(
            &bg_events[0],
            StreamingEvent::RecommendationsReady { update_ui: false, .. }
        ));
        // Displayed recommendations stayed locked, while pools gained the new tracks
        assert_eq!(session.recommendations, initial_shown);
        assert_eq!(session.global_pool.len(), 5);
        assert_eq!(session.unshown_pool.len(), 3);
    }

    #[test]
    fn test_pool_first_refresh_and_padding() {
        let mut session = StreamingSession::with_batch_size(3);
        session.ui_refresh_pending = true;

        // Fetch 4 tracks total -> 3 displayed on initial fill, 1 left in unshown_pool
        let tracks = vec![
            dummy_track("A", "1"),
            dummy_track("A", "2"),
            dummy_track("A", "3"),
            dummy_track("A", "4"),
        ];
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks,
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let _ = session.poll();
        assert_eq!(session.recommendations.len(), 3);
        assert_eq!(session.unshown_pool.len(), 1);
        let remaining_unshown_title = session.unshown_pool[0].title.clone();

        // Explicit Refresh draws the 1 unshown track + pads 2 unique tracks from global_pool so there are no N/A slots
        let batch = session.take_next_ui_batch(3).unwrap();
        assert_eq!(batch.len(), 3);
        assert!(batch.iter().any(|t| t.title == remaining_unshown_title));
        let unique_titles: std::collections::HashSet<&str> =
            batch.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(unique_titles.len(), 3);
        assert!(session.unshown_pool.is_empty());
    }

    #[test]
    fn test_empty_or_failed_refresh_preserves_existing_list() {
        let mut session = StreamingSession::with_batch_size(2);
        session.ui_refresh_pending = true;

        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: vec![dummy_track("A", "1"), dummy_track("A", "2")],
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let _ = session.poll();
        let locked_list = session.recommendations.clone();

        // Explicit UiAndPool refresh runs when pool is empty, and returns 0 tracks
        session.ui_refresh_pending = true;
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: Vec::new(),
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let empty_events = session.poll();
        assert!(matches!(
            &empty_events[0],
            StreamingEvent::RecommendationsReady { update_ui: true, ui_tracks, .. } if ui_tracks == &locked_list
        ));
        assert_eq!(session.recommendations, locked_list);

        // Now API errors instead
        session.ui_refresh_pending = true;
        session.send_event(StreamingEvent::RecommendationsFailed {
            generation: 0,
            error: "rate limit".to_string(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let err_events = session.poll();
        assert!(matches!(
            &err_events[0],
            StreamingEvent::RecommendationsFailed { update_ui: true, ui_tracks, .. } if ui_tracks == &locked_list
        ));
        assert_eq!(session.recommendations, locked_list);
    }

    #[test]
    fn test_playlist_switch_invalidates_generation_and_clears_pools() {
        let mut session = StreamingSession::with_batch_size(2);
        session.ui_refresh_pending = true;
        session.refreshing = true;

        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: vec![dummy_track("Old", "1"), dummy_track("Old", "2")],
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let _ = session.poll();
        assert_eq!(session.recommendations.len(), 2);

        // User switches playlist while a gen-0 refresh was still in flight
        session.refreshing = true;
        session.invalidate_and_clear_for_playlist_switch();
        assert_eq!(session.refresh_generation, 1);
        assert!(!session.refreshing);
        assert!(session.recommendations.is_empty());
        assert!(session.global_pool.is_empty());
        assert!(session.unshown_pool.is_empty());

        // Stale gen-0 result arrives from the previous playlist -> must be completely dropped
        session.ui_refresh_pending = true;
        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks: vec![dummy_track("Old", "Stale")],
            playlist_profile: TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let events = session.poll();
        assert!(events.is_empty());
        assert!(session.recommendations.is_empty());
        assert!(session.global_pool.is_empty());
    }

    #[test]
    fn test_playlist_switch_cancels_backfill_generation() {
        let mut session = StreamingSession::new();
        let g0 = session.backfill_generation();
        session.invalidate_and_clear_for_playlist_switch();
        let g1 = session.backfill_generation();
        assert!(g1 > g0);

        // Stale backfill event from previous playlist must be dropped by poll()
        session.send_event(StreamingEvent::LyricsBackfillUpdated {
            generation: g0,
            path: PathBuf::from("C:/Music/old.mp3"),
            granularity: crate::streaming::lyrics::SyncGranularity::Word,
        });
        assert!(session.poll().is_empty());
    }

    #[test]
    fn test_backfill_worker_respects_terminal_and_cooldown_without_network() {
        let temp_root = std::env::temp_dir().join(format!(
            "retro_test_backfill_worker_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        let lyrics_dir = temp_root.join("lyrics");
        std::fs::create_dir_all(&lyrics_dir).unwrap();

        let word_song = temp_root.join("Word Track.mp3");
        let cooled_song = temp_root.join("Cooled Track.mp3");
        std::fs::write(&word_song, b"audio").unwrap();
        std::fs::write(&cooled_song, b"audio").unwrap();
        std::fs::write(
            lyrics_dir.join("Word Track.lrc"),
            "[00:01.00] <00:01.00>Already <00:01.50>synced\n",
        )
        .unwrap();

        let cache_path = temp_root.join("lyrics_backfill_cache.json");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut cache = crate::streaming::cache::LyricsBackfillCache::default();
        cache.record(
            crate::streaming::cache::normalize_cache_key(&cooled_song),
            crate::streaming::cache::BackfillStatus::NotFound,
            now,
        );
        cache.save(&cache_path).unwrap();

        let mut session = StreamingSession::new();
        let mut cfg = crate::configuration::LyricsConfig::default();
        cfg.backfill_missing = true;
        cfg.backfill_cooldown_hours = 24;

        session.start_lyrics_backfill(
            vec![word_song, cooled_song],
            "yt-dlp".to_string(),
            cfg,
            cache_path,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut finished = None;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if let StreamingEvent::LyricsBackfillFinished {
                    checked,
                    updated,
                    skipped,
                    failed,
                    ..
                } = ev
                {
                    finished = Some((checked, updated, skipped, failed));
                }
            }
            if finished.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(finished, Some((0, 0, 2, 0)));
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    fn write_minimal_tagged_mp3(path: &std::path::Path, artist: &str, title: &str) {
        use lofty::config::WriteOptions;
        use lofty::file::TaggedFileExt;
        use lofty::probe::Probe;
        use lofty::tag::{Accessor, Tag, TagExt};

        let mut frame = vec![0u8; 417 * 2];
        for off in [0usize, 417usize] {
            frame[off] = 0xFF;
            frame[off + 1] = 0xFB;
            frame[off + 2] = 0x90;
            frame[off + 3] = 0x00;
        }
        std::fs::write(path, &frame).unwrap();
        let tagged = Probe::open(path).unwrap().read().unwrap();
        let mut tag = Tag::new(tagged.primary_tag_type());
        tag.set_artist(artist.to_string());
        tag.set_title(title.to_string());
        let mut opts = WriteOptions::new();
        opts.use_id3v23(true);
        tag.save_to_path(path, opts).unwrap();
    }

    #[test]
    fn test_backfill_ai_upgrade_cooldown_and_checked_word_skip() {
        let temp_root = std::env::temp_dir().join(format!(
            "retro_test_backfill_ai_cooldown_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        let lyrics_dir = temp_root.join("lyrics");
        std::fs::create_dir_all(&lyrics_dir).unwrap();

        let ai_plain_song = temp_root.join("AiPlain Track.mp3");
        let checked_word_song = temp_root.join("CheckedWord Track.mp3");
        write_minimal_tagged_mp3(&ai_plain_song, "ArtistA", "AiPlain");
        write_minimal_tagged_mp3(&checked_word_song, "ArtistB", "CheckedWord");

        std::fs::write(
            lyrics_dir.join("AiPlain Track.lrc"),
            "[x-align-source:ai_plain]\n[x-align-offset:checked]\n[00:01.00] <00:01.00>Hello <00:01.50>world\n",
        )
        .unwrap();
        std::fs::write(
            lyrics_dir.join("CheckedWord Track.lrc"),
            "[x-align-offset:checked]\n[00:01.00] <00:01.00>Human <00:01.50>word\n",
        )
        .unwrap();

        let cache_path = temp_root.join("lyrics_backfill_cache.json");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut cache = crate::streaming::cache::LyricsBackfillCache::default();
        // Checked 30h ago: past 24h normal cooldown, still inside 168h AI cooldown.
        cache.record(
            crate::streaming::cache::normalize_cache_key(&ai_plain_song),
            crate::streaming::cache::BackfillStatus::AiFromPlain,
            now.saturating_sub(30 * 3600),
        );
        // Stale cache entry on a checked human word track should be cleared.
        let checked_key = crate::streaming::cache::normalize_cache_key(&checked_word_song);
        cache.record(
            checked_key.clone(),
            crate::streaming::cache::BackfillStatus::Sentence,
            now,
        );
        cache.save(&cache_path).unwrap();

        let mut session = StreamingSession::new();
        let mut cfg = crate::configuration::LyricsConfig::default();
        cfg.backfill_missing = true;
        cfg.backfill_cooldown_hours = 24;
        cfg.ai_upgrade_cooldown_hours = 168;
        cfg.alignment.enabled = false;

        session.start_lyrics_backfill(
            vec![ai_plain_song, checked_word_song],
            "yt-dlp".to_string(),
            cfg,
            cache_path.clone(),
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut finished = None;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if let StreamingEvent::LyricsBackfillFinished {
                    checked,
                    updated,
                    skipped,
                    failed,
                    ..
                } = ev
                {
                    finished = Some((checked, updated, skipped, failed));
                }
            }
            if finished.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(finished, Some((0, 0, 2, 0)));
        let reloaded = crate::streaming::cache::LyricsBackfillCache::load(&cache_path);
        assert!(!reloaded.entries.contains_key(&checked_key));
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    fn write_silence_wav(path: &std::path::Path, sample_rate: u32, channels: u16, frames: usize) {
        use std::io::Write;
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16_u32.to_le_bytes());
        buf.extend_from_slice(&1_u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        buf.extend_from_slice(&(channels * 2).to_le_bytes());
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        buf.resize(44 + data_bytes as usize, 0);
        std::fs::File::create(path).unwrap().write_all(&buf).unwrap();
    }

    #[test]
    fn test_backfill_local_catchup_disables_runtime_for_batch_when_ort_missing() {
        let temp_root = std::env::temp_dir().join(format!(
            "retro_test_backfill_ort_latch_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        let lyrics_dir = temp_root.join("lyrics");
        let models_dir = temp_root.join("models");
        std::fs::create_dir_all(&lyrics_dir).unwrap();
        std::fs::create_dir_all(&models_dir).unwrap();

        let wav1 = temp_root.join("WordOne.wav");
        let wav2 = temp_root.join("WordTwo.wav");
        write_silence_wav(&wav1, 16_000, 1, 16_000);
        write_silence_wav(&wav2, 16_000, 1, 16_000);
        std::fs::write(
            lyrics_dir.join("WordOne.lrc"),
            "[00:00.10] <00:00.10>Line <00:00.40>one\n",
        )
        .unwrap();
        std::fs::write(
            lyrics_dir.join("WordTwo.lrc"),
            "[00:00.10] <00:00.10>Line <00:00.40>two\n",
        )
        .unwrap();

        let mut session = StreamingSession::new().with_models_dir(models_dir);
        let mut cfg = crate::configuration::LyricsConfig::default();
        cfg.backfill_missing = true;
        cfg.alignment.enabled = true;
        cfg.alignment.auto_download_models = false;

        let cache_path = temp_root.join("lyrics_backfill_cache.json");
        session.start_lyrics_backfill(vec![wav1, wav2], "yt-dlp".to_string(), cfg, cache_path);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut finished = None;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if let StreamingEvent::LyricsBackfillFinished {
                    checked,
                    updated,
                    skipped,
                    failed,
                    ..
                } = ev
                {
                    finished = Some((checked, updated, skipped, failed));
                }
            }
            if finished.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // First track hits UnavailablePermanent and disables alignment for second track in batch.
        assert_eq!(finished, Some((1, 0, 1, 0)));
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_ui_batch_respects_guidelines_and_prefers_scoring_context() {
        let mut session = StreamingSession::with_batch_size(2);
        session.ui_refresh_pending = true;
        session.set_guidelines(crate::streaming::guidelines::PlaylistGuidelines {
            block_artists: vec!["Blocked Artist".to_string()],
            prefer_genres: vec!["synthwave".to_string()],
            ..Default::default()
        });
        session.update_scoring_context(crate::streaming::scoring::ScoringContext {
            playlist_profile: crate::streaming::tags::TagProfile::from_raw_names(&["synthwave".into()], 1.0),
            current_track_profile: Some(crate::streaming::tags::TagProfile::from_raw_names(&["synthwave".into()], 1.0)),
            guidelines: session.guidelines.clone(),
            ..Default::default()
        });

        let tracks = vec![
            RecommendedTrack {
                artists: vec!["Blocked Artist".to_string()],
                title: "Bad".to_string(),
                source_artist: "Blocked Artist".to_string(),
                tags: vec![("synthwave".to_string(), 1.0)],
                ..Default::default()
            },
            RecommendedTrack {
                artists: vec!["Kavinsky".to_string()],
                title: "Nightcall".to_string(),
                source_artist: "Kavinsky".to_string(),
                tags: vec![("synthwave".to_string(), 1.0)],
                ..Default::default()
            },
            RecommendedTrack {
                artists: vec!["Timecop1983".to_string()],
                title: "On the Run".to_string(),
                source_artist: "Timecop1983".to_string(),
                tags: vec![("synthwave".to_string(), 0.9)],
                ..Default::default()
            },
        ];

        session.send_event(StreamingEvent::RecommendationsReady {
            generation: 0,
            tracks,
            playlist_profile: crate::streaming::tags::TagProfile::default(),
            seed_artists: vec!["Kavinsky".to_string()],
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        let events = session.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(session.recommendations.len(), 2);
        assert!(session
            .recommendations
            .iter()
            .all(|t| t.artists != vec!["Blocked Artist".to_string()]));
    }

    #[test]
    fn test_start_download_cached_file_populates_track_cache_and_tags_on_reuse() {
        let temp_dir =
            std::env::temp_dir().join(format!("retro_test_dl_tcache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let rec_dir = temp_dir.join("recommendations");
        std::fs::create_dir_all(&rec_dir).unwrap();

        let track = RecommendedTrack {
            artists: vec!["Kavinsky".to_string()],
            title: "Nightcall".to_string(),
            recording_mbid: Some("mbid-nc".to_string()),
            source_artist: "Kavinsky".to_string(),
            tags: vec![("synthwave".to_string(), 1.0), ("dreamy".to_string(), 0.9)],
            ..Default::default()
        };

        let cached_file = rec_dir.join("Kavinsky - Nightcall.mp3");
        let mut mp3_bytes = vec![0u8; 417 * 2];
        for off in [0usize, 417usize] {
            mp3_bytes[off] = 0xFF;
            mp3_bytes[off + 1] = 0xFB;
            mp3_bytes[off + 2] = 0x90;
            mp3_bytes[off + 3] = 0x00;
        }
        std::fs::write(&cached_file, mp3_bytes).unwrap();
        let (genre, mood) = super::super::tags::split_genre_and_mood(
            &TagProfile::from_weighted_pairs(&track.tags),
        );
        ytdlp::tag_file_with_metadata(
            &cached_file,
            &track.artists,
            &track.title,
            None,
            "https://music.youtube.com/watch?v=nc",
            None,
            &ytdlp::TrackTagWritePayload {
                genre,
                mood,
                recording_mbid: track.recording_mbid.clone(),
            },
        )
        .unwrap();

        let track_cache_path = temp_dir.join("track_metadata_cache.json");
        let mut session = StreamingSession::new();
        let options = DownloadOptions {
            ytdlp_path: "nonexistent-ytdlp".to_string(),
            ffmpeg_path: "nonexistent-ffmpeg".to_string(),
            download_format: crate::configuration::DownloadFormat::Mp3,
            mp4: Default::default(),
            metadata: Default::default(),
            track_cache_path: Some(track_cache_path.clone()),
            artist_profile_cache_path: None,
        };

        session.start_download(
            track,
            rec_dir.clone(),
            options,
            crate::configuration::LyricsConfig::default(),
            DownloadOrigin::Streaming {
                playlist_dir: temp_dir.clone(),
            },
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_complete = false;
        while std::time::Instant::now() < deadline {
            for ev in session.poll() {
                if let StreamingEvent::DownloadComplete {
                    tags,
                    recording_mbid,
                    ..
                } = ev
                {
                    assert_eq!(recording_mbid.as_deref(), Some("mbid-nc"));
                    assert!(tags.iter().any(|(t, _)| t == "synthwave"));
                    saw_complete = true;
                }
            }
            if saw_complete {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_complete);
        let tcache = super::super::track_cache::load_track_metadata_cache(&track_cache_path);
        assert!(tcache.get_facts_for_track("kavinsky|nightcall").is_some());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_invalidate_increments_metadata_generation_and_take_next_filters_skipped_keys() {
        let mut session = StreamingSession::new();
        let l0 = session.backfill_generation();
        let m0 = session.metadata_generation();
        session.invalidate_and_clear_for_playlist_switch();
        assert_eq!(session.backfill_generation(), l0 + 1);
        assert_eq!(session.metadata_generation(), m0 + 1);

        let blocked = RecommendedTrack {
            artists: vec!["Blocked".to_string()],
            title: "Skip Me".to_string(),
            tags: vec![("synthwave".to_string(), 1.0)],
            ..Default::default()
        };
        let keep = RecommendedTrack {
            artists: vec!["Allowed".to_string()],
            title: "Keep Me".to_string(),
            tags: vec![("synthwave".to_string(), 1.0)],
            ..Default::default()
        };
        session.unshown_pool = vec![blocked.clone(), keep.clone()];
        session.global_pool = session.unshown_pool.clone();
        let mut ctx = ScoringContext::default();
        ctx.skipped_track_keys
            .insert(canonical_track_key(&blocked.artists, &blocked.title));
        session.update_scoring_context(ctx);

        let batch = session.take_next_ui_batch(5).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].title, "Keep Me");
    }
}

fn serialize_track_lyrics(lyrics: &super::lyrics::TrackLyrics, prefer_synced: bool) -> String {
    if prefer_synced {
        lyrics.to_elrc_string()
    } else {
        lyrics.plain_text.clone()
    }
}

fn persist_upgraded_lyrics(
    path: &std::path::Path,
    lyrics: &super::lyrics::TrackLyrics,
    cfg: &crate::configuration::LyricsConfig,
) -> (bool, bool) {
    let content = serialize_track_lyrics(lyrics, cfg.prefer_synced);
    let mut wrote_any = false;
    let mut write_failed = false;

    if cfg.save_lrc_file {
        match ytdlp::save_lrc_file(path, &content) {
            Ok(()) => wrote_any = true,
            Err(e) => {
                log::warn!("Backfill failed saving .lrc for {:?}: {}", path, e);
                write_failed = true;
            }
        }
    }
    if cfg.embed_in_audio {
        match ytdlp::embed_lyrics_only(path, &content) {
            Ok(()) => wrote_any = true,
            Err(e) => {
                log::warn!("Backfill failed embedding lyrics for {:?}: {}", path, e);
                write_failed = true;
            }
        }
    }
    (wrote_any, write_failed)
}

fn effective_backfill_cooldown_hours(
    state: super::lyrics::LocalLyricsState,
    cfg: &crate::configuration::LyricsConfig,
) -> u64 {
    if matches!(
        state.quality,
        super::lyrics::LocalLyricsQuality::AiWordFromPlain
            | super::lyrics::LocalLyricsQuality::AiWordFromSentence
    ) {
        cfg.ai_upgrade_cooldown_hours
    } else {
        cfg.backfill_cooldown_hours
    }
}

fn needs_local_alignment_catchup(
    state: super::lyrics::LocalLyricsState,
    cfg: &crate::configuration::LyricsConfig,
    has_models_dir: bool,
    runtime_unavailable: bool,
) -> bool {
    if !has_models_dir
        || runtime_unavailable
        || !cfg.prefer_synced
        || !cfg.alignment.enabled
        || !cfg.alignment.auto_align_on_backfill
    {
        return false;
    }
    match state.quality {
        super::lyrics::LocalLyricsQuality::Plain | super::lyrics::LocalLyricsQuality::Sentence => {
            true
        }
        super::lyrics::LocalLyricsQuality::AiWordFromPlain
        | super::lyrics::LocalLyricsQuality::AiWordFromSentence
        | super::lyrics::LocalLyricsQuality::HumanWord
        | super::lyrics::LocalLyricsQuality::HumanSyllable => {
            cfg.alignment.calibrate_offsets && !state.offset_checked
        }
        super::lyrics::LocalLyricsQuality::Missing
        | super::lyrics::LocalLyricsQuality::Instrumental => false,
    }
}

fn record_post_write_cache(
    cache: &mut super::cache::LyricsBackfillCache,
    key: &str,
    path: &std::path::Path,
    cfg: &crate::configuration::LyricsConfig,
    has_models_dir: bool,
    runtime_unavailable: bool,
    now_secs: u64,
) {
    let new_state = super::lyrics::inspect_local_lyrics_state(path);
    let more_online = super::lyrics::should_attempt_upgrade(new_state, cfg.prefer_synced);
    let more_local =
        needs_local_alignment_catchup(new_state, cfg, has_models_dir, runtime_unavailable);
    if !more_online && !more_local {
        cache.clear(key);
    } else if let Some(status) = super::lyrics::state_to_backfill_status(new_state) {
        cache.record(key.to_string(), status, now_secs);
    }
}

