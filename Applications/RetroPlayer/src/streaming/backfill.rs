use indexmap::IndexMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::cache::normalize_cache_key;
use super::recommend::{
    ArtistProfileCache, LbRateLimiter, MbRateLimiter, fetch_recording_metadata_batch,
    load_artist_profile_cache, lookup_recording_with_mbid, resolve_artist_profile,
    save_artist_profile_cache,
};
use super::scoring::canonical_track_key;
use super::tags::{TagProfile, split_genre_and_mood};
use super::track_cache::{
    MetadataLookupStatus, TrackFacts, file_mtime_secs, load_track_metadata_cache,
    update_cache_locked,
};
use super::ytdlp::{
    TrackTagWritePayload, embed_tags_only, read_track_genre_and_mood, read_track_metadata,
    read_track_recording_mbid,
};

const MBID_BATCH_SIZE: usize = 25;
const CHECKPOINT_INTERVAL: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataBackfillMode {
    IndexOnly,
    IndexAndEmbed,
}

#[derive(Clone, Debug)]
pub struct BackfillTarget {
    pub song_key: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct TrackMetadataUpdate {
    pub song_key: String,
    #[allow(dead_code)]
    pub path: PathBuf,
    pub recording_mbid: Option<String>,
    pub artists: Vec<String>,
    pub profile: TagProfile,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataBackfillSummary {
    pub checked: usize,
    pub updated: usize,
    pub embedded: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ResolvedTrackTags {
    pub recording_mbid: Option<String>,
    pub artists: Vec<String>,
    pub duration_ms: Option<u64>,
    pub tags: Vec<(String, f32)>,
}

pub trait MetadataLookupBackend {
    fn lookup_recording(
        &mut self,
        artists: &[String],
        title: &str,
    ) -> Option<(Option<String>, Vec<String>, Option<u64>)>;
    fn fetch_recording_tags(&mut self, mbids: &[String]) -> HashMap<String, ResolvedTrackTags>;
    fn resolve_artist_tags(
        &mut self,
        artist: &str,
        sample_title: Option<&str>,
    ) -> Option<TagProfile>;
    fn finish(&mut self) {}
}

pub struct NetworkMetadataBackend {
    mb_limiter: MbRateLimiter,
    lb_limiter: LbRateLimiter,
    artist_cache_path: PathBuf,
    artist_cache: ArtistProfileCache,
    artist_cache_dirty: bool,
}

impl NetworkMetadataBackend {
    pub fn new(artist_cache_path: PathBuf) -> Self {
        let artist_cache = load_artist_profile_cache(&artist_cache_path, None);
        Self {
            mb_limiter: MbRateLimiter::new(),
            lb_limiter: LbRateLimiter::new(),
            artist_cache_path,
            artist_cache,
            artist_cache_dirty: false,
        }
    }
}

impl MetadataLookupBackend for NetworkMetadataBackend {
    fn lookup_recording(
        &mut self,
        artists: &[String],
        title: &str,
    ) -> Option<(Option<String>, Vec<String>, Option<u64>)> {
        let primary = artists.first()?;
        let res = lookup_recording_with_mbid(primary, title, &mut self.mb_limiter)?;
        Some((res.recording_mbid, res.artists, res.duration_ms))
    }

    fn fetch_recording_tags(&mut self, mbids: &[String]) -> HashMap<String, ResolvedTrackTags> {
        let mut out = HashMap::new();
        if let Ok(map) = fetch_recording_metadata_batch(mbids, &mut self.lb_limiter) {
            for (mbid, meta) in map {
                out.insert(
                    mbid.clone(),
                    ResolvedTrackTags {
                        recording_mbid: Some(mbid),
                        artists: meta.artists,
                        duration_ms: meta.duration_ms,
                        tags: meta.tags,
                    },
                );
            }
        }
        out
    }

    fn resolve_artist_tags(
        &mut self,
        artist: &str,
        sample_title: Option<&str>,
    ) -> Option<TagProfile> {
        let before = self.artist_cache.len();
        let prof = resolve_artist_profile(
            artist,
            sample_title,
            &mut self.artist_cache,
            &mut self.mb_limiter,
        )
        .ok()?;
        if self.artist_cache.len() != before || prof.fetched_at_unix > 0 {
            self.artist_cache_dirty = true;
        }
        (!prof.tags.is_empty()).then(|| TagProfile::from_weighted_pairs(&prof.tags))
    }

    fn finish(&mut self) {
        if self.artist_cache_dirty {
            let _ = save_artist_profile_cache(&self.artist_cache_path, &self.artist_cache);
            self.artist_cache_dirty = false;
        }
    }
}

pub fn scan_cached_playlist_profiles(
    songs: &IndexMap<String, String>,
    track_cache_path: &Path,
) -> (TagProfile, Vec<TrackMetadataUpdate>) {
    let cache = load_track_metadata_cache(track_cache_path);
    let mut playlist_profile = TagProfile::default();
    let mut updates = Vec::new();

    for (song_key, path_str) in songs {
        let path = PathBuf::from(path_str);
        let (parsed_artists, parsed_title) = super::library::parse_song_name(song_key);
        let canonical = canonical_track_key(&parsed_artists, &parsed_title);

        let by_path_hit = cache.get_by_path(&path);
        let facts = by_path_hit
            .and_then(|(_, f)| f)
            .or_else(|| cache.get_facts_for_track(&canonical));
        let Some(facts) = facts else {
            continue;
        };
        if facts.tag_pairs.is_empty() {
            continue;
        }
        let profile = TagProfile::from_weighted_pairs(&facts.tag_pairs);
        playlist_profile.merge_profile(&profile, 1.0);
        updates.push(TrackMetadataUpdate {
            song_key: song_key.clone(),
            path,
            recording_mbid: facts.recording_mbid.clone(),
            artists: if facts.artists.is_empty() {
                parsed_artists
            } else {
                facts.artists.clone()
            },
            profile,
        });
    }

    (playlist_profile, updates)
}

struct PendingItem {
    target: BackfillTarget,
    path_key: String,
    track_key: String,
    mtime: u64,
    artists: Vec<String>,
    title: String,
    mbid: Option<String>,
}

struct StagedWrite {
    path_key: String,
    track_key: String,
    mtime: u64,
    status: MetadataLookupStatus,
    tags_embedded: bool,
    facts: Option<TrackFacts>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn flush_staged_writes(track_cache_path: &Path, writes: &mut Vec<StagedWrite>) {
    if writes.is_empty() {
        return;
    }
    let batch = std::mem::take(writes);
    let ts = now_unix_secs();
    let _ = update_cache_locked(track_cache_path, |cache| {
        for item in batch {
            cache.upsert_track(
                item.path_key,
                item.track_key,
                item.mtime,
                ts,
                item.status,
                item.tags_embedded,
                item.facts,
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub fn run_metadata_backfill_with_backend<B, F>(
    targets: &[BackfillTarget],
    mode: MetadataBackfillMode,
    embed_in_audio: bool,
    cooldown_hours: u64,
    track_cache_path: &Path,
    generation: &Arc<AtomicU64>,
    expected_gen: u64,
    backend: &mut B,
    mut on_update: F,
) -> MetadataBackfillSummary
where
    B: MetadataLookupBackend,
    F: FnMut(TrackMetadataUpdate),
{
    let mut summary = MetadataBackfillSummary::default();
    let wants_embed = mode == MetadataBackfillMode::IndexAndEmbed && embed_in_audio;
    let cache_snapshot = load_track_metadata_cache(track_cache_path);

    let mut staged_writes: Vec<StagedWrite> = Vec::new();
    let mut known_mbid_queue: Vec<PendingItem> = Vec::new();
    let mut unknown_queue: Vec<PendingItem> = Vec::new();

    for target in targets {
        if generation.load(Ordering::SeqCst) != expected_gen {
            flush_staged_writes(track_cache_path, &mut staged_writes);
            backend.finish();
            return summary;
        }

        let path_key = normalize_cache_key(&target.path);
        let mtime = file_mtime_secs(&target.path);
        let ts = now_unix_secs();
        if cache_snapshot.should_skip_lookup(&path_key, mtime, cooldown_hours, ts, wants_embed) {
            summary.skipped += 1;
            continue;
        }

        let meta = read_track_metadata(&target.path);
        let embedded_tags = read_track_genre_and_mood(&target.path);
        let embedded_mbid = read_track_recording_mbid(&target.path);
        let track_key = canonical_track_key(&meta.artists, &meta.title);

        if !embedded_tags.is_empty() {
            summary.checked += 1;
            let profile = TagProfile::from_raw_names(&embedded_tags, 1.0);
            let (genre, mood) = split_genre_and_mood(&profile);
            let mbid = embedded_mbid.or_else(|| {
                cache_snapshot
                    .get_facts_for_track(&track_key)
                    .and_then(|f| f.recording_mbid.clone())
            });
            staged_writes.push(StagedWrite {
                path_key,
                track_key,
                mtime,
                status: MetadataLookupStatus::EmbeddedTags,
                tags_embedded: true,
                facts: Some(TrackFacts {
                    recording_mbid: mbid.clone(),
                    artists: meta.artists.clone(),
                    genre,
                    mood,
                    tag_pairs: profile.to_sorted_pairs(),
                    release_year: None,
                    duration_ms: None,
                    updated_at: ts,
                }),
            });
            summary.updated += 1;
            on_update(TrackMetadataUpdate {
                song_key: target.song_key.clone(),
                path: target.path.clone(),
                recording_mbid: mbid,
                artists: meta.artists,
                profile,
            });
            if staged_writes.len() >= CHECKPOINT_INTERVAL {
                flush_staged_writes(track_cache_path, &mut staged_writes);
            }
            continue;
        }

        if let Some(facts) = cache_snapshot
            .get_by_path(&target.path)
            .and_then(|(_, f)| f)
            .or_else(|| cache_snapshot.get_facts_for_track(&track_key))
            .filter(|f| !f.tag_pairs.is_empty())
        {
            summary.checked += 1;
            let profile = TagProfile::from_weighted_pairs(&facts.tag_pairs);
            let (genre, mood) = split_genre_and_mood(&profile);
            let mut tags_embedded = false;
            if wants_embed {
                let payload = TrackTagWritePayload {
                    genre: facts.genre.clone().or(genre),
                    mood: facts.mood.clone().or(mood),
                    recording_mbid: facts.recording_mbid.clone(),
                };
                match embed_tags_only(&target.path, &payload) {
                    Ok(true) => {
                        tags_embedded = true;
                        summary.embedded += 1;
                    }
                    Ok(false) => {
                        tags_embedded = true;
                    }
                    Err(err) => {
                        log::warn!("Tag embed failed for {:?}: {}", target.path, err);
                        summary.failed += 1;
                    }
                }
            }
            let status = if tags_embedded {
                MetadataLookupStatus::EmbeddedTags
            } else {
                MetadataLookupStatus::Resolved
            };
            let new_mtime = file_mtime_secs(&target.path);
            staged_writes.push(StagedWrite {
                path_key,
                track_key,
                mtime: new_mtime,
                status,
                tags_embedded,
                facts: Some(facts.clone()),
            });
            summary.updated += 1;
            on_update(TrackMetadataUpdate {
                song_key: target.song_key.clone(),
                path: target.path.clone(),
                recording_mbid: facts.recording_mbid.clone(),
                artists: meta.artists,
                profile,
            });
            if staged_writes.len() >= CHECKPOINT_INTERVAL {
                flush_staged_writes(track_cache_path, &mut staged_writes);
            }
            continue;
        }

        let cached_mbid = cache_snapshot
            .get_by_path(&target.path)
            .and_then(|(_, f)| f)
            .and_then(|f| f.recording_mbid.clone());
        let known_mbid = embedded_mbid.or(cached_mbid);

        if known_mbid.is_some() {
            known_mbid_queue.push(PendingItem {
                target: target.clone(),
                path_key,
                track_key,
                mtime,
                artists: meta.artists,
                title: meta.title,
                mbid: known_mbid,
            });
        } else if !meta.artists.is_empty() && !meta.title.trim().is_empty() {
            unknown_queue.push(PendingItem {
                target: target.clone(),
                path_key,
                track_key,
                mtime,
                artists: meta.artists,
                title: meta.title,
                mbid: None,
            });
        } else {
            summary.skipped += 1;
        }
    }

    let finalize_resolved = |item: PendingItem,
                             mbid: Option<String>,
                             duration_ms: Option<u64>,
                             mut tag_pairs: Vec<(String, f32)>,
                             backend: &mut B,
                             summary: &mut MetadataBackfillSummary,
                             staged_writes: &mut Vec<StagedWrite>,
                             on_update: &mut F| {
        if tag_pairs.is_empty() {
            let mut merged = TagProfile::default();
            for artist in &item.artists {
                if let Some(ap) = backend.resolve_artist_tags(artist, Some(&item.title)) {
                    merged.merge_profile(&ap, 1.0);
                }
            }
            if !merged.is_empty() {
                tag_pairs = merged.into_sorted_pairs();
            }
        }
        summary.checked += 1;
        let ts = now_unix_secs();
        if tag_pairs.is_empty() {
            staged_writes.push(StagedWrite {
                path_key: item.path_key,
                track_key: item.track_key,
                mtime: item.mtime,
                status: MetadataLookupStatus::NotFound,
                tags_embedded: false,
                facts: None,
            });
            if staged_writes.len() >= CHECKPOINT_INTERVAL {
                flush_staged_writes(track_cache_path, staged_writes);
            }
            return;
        }
        let profile = TagProfile::from_weighted_pairs(&tag_pairs);
        let (genre, mood) = split_genre_and_mood(&profile);
        let mut tags_embedded = false;
        if wants_embed {
            let payload = TrackTagWritePayload {
                genre: genre.clone(),
                mood: mood.clone(),
                recording_mbid: mbid.clone(),
            };
            match embed_tags_only(&item.target.path, &payload) {
                Ok(true) => {
                    tags_embedded = true;
                    summary.embedded += 1;
                }
                Ok(false) => {
                    tags_embedded = true;
                }
                Err(err) => {
                    log::warn!("Tag embed failed for {:?}: {}", item.target.path, err);
                    summary.failed += 1;
                }
            }
        }
        let status = if tags_embedded {
            MetadataLookupStatus::EmbeddedTags
        } else {
            MetadataLookupStatus::Resolved
        };
        let updated_mtime = file_mtime_secs(&item.target.path);
        staged_writes.push(StagedWrite {
            path_key: item.path_key,
            track_key: item.track_key,
            mtime: updated_mtime,
            status,
            tags_embedded,
            facts: Some(TrackFacts {
                recording_mbid: mbid.clone(),
                artists: item.artists.clone(),
                genre,
                mood,
                tag_pairs: tag_pairs.clone(),
                release_year: None,
                duration_ms,
                updated_at: ts,
            }),
        });
        summary.updated += 1;
        on_update(TrackMetadataUpdate {
            song_key: item.target.song_key,
            path: item.target.path,
            recording_mbid: mbid,
            artists: item.artists,
            profile,
        });
        if staged_writes.len() >= CHECKPOINT_INTERVAL {
            flush_staged_writes(track_cache_path, staged_writes);
        }
    };

    while !known_mbid_queue.is_empty() {
        if generation.load(Ordering::SeqCst) != expected_gen {
            flush_staged_writes(track_cache_path, &mut staged_writes);
            backend.finish();
            return summary;
        }
        let chunk_len = known_mbid_queue.len().min(MBID_BATCH_SIZE);
        let drained: Vec<PendingItem> = known_mbid_queue.drain(..chunk_len).collect();
        let mbids: Vec<String> = drained.iter().filter_map(|i| i.mbid.clone()).collect();
        let mut results = backend.fetch_recording_tags(&mbids);
        for item in drained {
            let mbid = item.mbid.clone();
            let entry = mbid.as_deref().and_then(|id| results.remove(id));
            let (resolved_mbid, resolved_artists, dur, tags) = match entry {
                Some(e) => (e.recording_mbid.or(mbid), e.artists, e.duration_ms, e.tags),
                None => (mbid, Vec::new(), None, Vec::new()),
            };
            let updated_item = if resolved_artists.is_empty() || !item.artists.is_empty() {
                item
            } else {
                PendingItem {
                    artists: resolved_artists,
                    ..item
                }
            };
            finalize_resolved(
                updated_item,
                resolved_mbid,
                dur,
                tags,
                backend,
                &mut summary,
                &mut staged_writes,
                &mut on_update,
            );
        }
    }

    for item in unknown_queue {
        if generation.load(Ordering::SeqCst) != expected_gen {
            flush_staged_writes(track_cache_path, &mut staged_writes);
            backend.finish();
            return summary;
        }
        if let Some((mbid_opt, resolved_artists, dur)) =
            backend.lookup_recording(&item.artists, &item.title)
        {
            let mut tags = Vec::new();
            let mut dur_out = dur;
            if let Some(ref mbid) = mbid_opt {
                let mut map = backend.fetch_recording_tags(std::slice::from_ref(mbid));
                if let Some(res) = map.remove(mbid) {
                    tags = res.tags;
                    if dur_out.is_none() {
                        dur_out = res.duration_ms;
                    }
                }
            }
            let updated_item = PendingItem {
                artists: if resolved_artists.is_empty() {
                    item.artists
                } else {
                    resolved_artists
                },
                ..item
            };
            finalize_resolved(
                updated_item,
                mbid_opt,
                dur_out,
                tags,
                backend,
                &mut summary,
                &mut staged_writes,
                &mut on_update,
            );
        } else {
            finalize_resolved(
                item,
                None,
                None,
                Vec::new(),
                backend,
                &mut summary,
                &mut staged_writes,
                &mut on_update,
            );
        }
    }

    flush_staged_writes(track_cache_path, &mut staged_writes);
    backend.finish();
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockBackend {
        lookups: usize,
        batch_calls: usize,
        panic_on_network: bool,
    }

    impl MetadataLookupBackend for MockBackend {
        fn lookup_recording(
            &mut self,
            artists: &[String],
            title: &str,
        ) -> Option<(Option<String>, Vec<String>, Option<u64>)> {
            assert!(
                !self.panic_on_network,
                "unexpected network call in cached pass"
            );
            self.lookups += 1;
            Some((
                Some(format!("mbid-{}", title.to_ascii_lowercase())),
                artists.to_vec(),
                Some(200_000),
            ))
        }

        fn fetch_recording_tags(&mut self, mbids: &[String]) -> HashMap<String, ResolvedTrackTags> {
            assert!(
                !self.panic_on_network,
                "unexpected network call in cached pass"
            );
            self.batch_calls += 1;
            let mut out = HashMap::new();
            for mbid in mbids {
                out.insert(
                    mbid.clone(),
                    ResolvedTrackTags {
                        recording_mbid: Some(mbid.clone()),
                        artists: vec!["Kavinsky".to_string()],
                        duration_ms: Some(200_000),
                        tags: vec![("synthwave".to_string(), 1.0), ("dreamy".to_string(), 0.9)],
                    },
                );
            }
            out
        }

        fn resolve_artist_tags(
            &mut self,
            _artist: &str,
            _sample_title: Option<&str>,
        ) -> Option<TagProfile> {
            assert!(
                !self.panic_on_network,
                "unexpected network call in cached pass"
            );
            None
        }
    }

    fn write_test_mp3(path: &Path) {
        let mut frame = vec![0u8; 417 * 2];
        for off in [0usize, 417usize] {
            frame[off] = 0xFF;
            frame[off + 1] = 0xFB;
            frame[off + 2] = 0x90;
            frame[off + 3] = 0x00;
        }
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, frame).unwrap();
    }

    #[test]
    fn test_backfill_index_only_never_modifies_files_and_embed_reuses_cache() {
        let root = std::env::temp_dir().join(format!("retro_test_bf_optc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_path = root.join("track_metadata_cache.json");
        let mp3 = root.join("playlist").join("Kavinsky - Nightcall.mp3");
        write_test_mp3(&mp3);

        let generation = Arc::new(AtomicU64::new(1));
        let mut updates = Vec::new();
        let mut backend = MockBackend {
            lookups: 0,
            batch_calls: 0,
            panic_on_network: false,
        };
        let targets = vec![BackfillTarget {
            song_key: "Kavinsky - Nightcall".to_string(),
            path: mp3.clone(),
        }];

        let summary_idx = run_metadata_backfill_with_backend(
            &targets,
            MetadataBackfillMode::IndexOnly,
            true,
            24,
            &cache_path,
            &generation,
            1,
            &mut backend,
            |u| updates.push(u),
        );
        assert_eq!(summary_idx.updated, 1);
        assert_eq!(summary_idx.embedded, 0);
        assert_eq!(updates.len(), 1);
        assert!(
            updates[0]
                .profile
                .to_sorted_pairs()
                .iter()
                .any(|(t, _)| t == "synthwave")
        );
        assert!(read_track_genre_and_mood(&mp3).is_empty());

        let mut embed_updates = Vec::new();
        let mut offline_backend = MockBackend {
            lookups: 0,
            batch_calls: 0,
            panic_on_network: true,
        };
        let summary_embed = run_metadata_backfill_with_backend(
            &targets,
            MetadataBackfillMode::IndexAndEmbed,
            true,
            24,
            &cache_path,
            &generation,
            1,
            &mut offline_backend,
            |u| embed_updates.push(u),
        );
        assert_eq!(summary_embed.embedded, 1);
        let disk_tags = read_track_genre_and_mood(&mp3);
        assert!(disk_tags.contains(&"synthwave".to_string()));
        assert!(disk_tags.contains(&"dreamy".to_string()));

        let summary_repeat = run_metadata_backfill_with_backend(
            &targets,
            MetadataBackfillMode::IndexAndEmbed,
            true,
            24,
            &cache_path,
            &generation,
            1,
            &mut offline_backend,
            |_| {},
        );
        assert_eq!(summary_repeat.skipped, 1);
        assert_eq!(summary_repeat.embedded, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_backfill_batches_known_mbids_and_honors_cancellation() {
        let root = std::env::temp_dir().join(format!("retro_test_bf_batch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_path = root.join("track_metadata_cache.json");

        let mut targets = Vec::new();
        for i in 1..=3 {
            let mp3 = root.join(format!("Kavinsky - Song {}.mp3", i));
            write_test_mp3(&mp3);
            super::super::ytdlp::tag_file_with_metadata(
                &mp3,
                &["Kavinsky".to_string()],
                &format!("Song {}", i),
                None,
                "https://music.youtube.com/watch?v=x",
                None,
                &TrackTagWritePayload {
                    genre: None,
                    mood: None,
                    recording_mbid: Some(format!("mbid-{}", i)),
                },
            )
            .unwrap();
            targets.push(BackfillTarget {
                song_key: format!("Kavinsky - Song {}", i),
                path: mp3,
            });
        }

        let generation = Arc::new(AtomicU64::new(5));
        let mut backend = MockBackend {
            lookups: 0,
            batch_calls: 0,
            panic_on_network: false,
        };
        let count = AtomicUsize::new(0);
        let summary = run_metadata_backfill_with_backend(
            &targets,
            MetadataBackfillMode::IndexOnly,
            true,
            24,
            &cache_path,
            &generation,
            5,
            &mut backend,
            |_| {
                count.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(backend.lookups, 0);
        assert_eq!(backend.batch_calls, 1);
        assert_eq!(summary.updated, 3);
        assert_eq!(count.load(Ordering::Relaxed), 3);

        generation.store(6, Ordering::SeqCst);
        let p4 = root.join("Other - Song.mp3");
        write_test_mp3(&p4);
        let cancelled = run_metadata_backfill_with_backend(
            &[BackfillTarget {
                song_key: "Other - Song".to_string(),
                path: p4,
            }],
            MetadataBackfillMode::IndexOnly,
            true,
            24,
            &cache_path,
            &generation,
            5,
            &mut backend,
            |_| panic!("cancelled worker should not emit updates"),
        );
        assert_eq!(cancelled.updated, 0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
