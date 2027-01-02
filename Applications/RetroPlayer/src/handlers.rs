use std::path::PathBuf;

use crate::PROJECT_DIRECTORY;
use crate::builders::{
    AudioControlButton, HeaderButton, set_recommendations_loading, update_song_list,
};
use crate::components::{PlaylistDropdown, SearchBox};
use crate::logger::{Entry, EntryId};
use crate::streaming::{LibraryIndex, StreamingConfigSnapshot, StreamingSession};
use crate::{PlayerSession, logger};
use crate::{configuration, configuration::*};
use kira::Tween;
use kira::sound::PlaybackState;
use crate::playback::PlaybackHandle;
use log::warn;
use retro_engine::components::*;

pub fn handle_header_controls(header: &mut Grid, control_panel: &mut Text, running: &mut bool) {
    if header.get_state().unwrap_or(State::Disabled) == State::Hovered {
        control_panel
            .text
            .default("Header Controls - Views, Settings, Exit");
        control_panel.offset = 0;
    }

    if header.get_state().unwrap_or(State::Disabled) == State::Active {
        if header.data[HeaderButton::CONTROL]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            control_panel
                .text
                .default("Switch to Control View - ENTER key   ");
            control_panel.offset = 0;
        }
        if header.data[HeaderButton::STREAMING]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            control_panel
                .text
                .default("Switch to Streaming View - ENTER key   ");
            control_panel.offset = 0;
        }
        if header.data[HeaderButton::LOG]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            control_panel
                .text
                .default("Switch to Log View - ENTER key   ");
            control_panel.offset = 0;
        }
        if header.data[HeaderButton::SETTINGS]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            control_panel.text.default(format!(
                "Settings - Edit the configuration file at {}   ",
                get_configuration_path()
                    .unwrap_or(PathBuf::new())
                    .to_str()
                    .unwrap()
            ));
            control_panel.offset = 0;
        }
        if header.data[HeaderButton::EXIT]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            control_panel
                .text
                .default("Exit Application - ENTER key   ");
            control_panel.offset = 0;
        }
        if header.data[HeaderButton::EXIT]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Active
        {
            *running = false;
        }
    }
}

pub fn handle_audio_controls(
    audio_controls: &Grid,
    player: &mut PlayerSession,
    sound: &mut Option<PlaybackHandle>,
    song_list: &mut Grid,
    control_panel: &mut Text,
    stop_reason: &mut crate::streaming::StopReason,
) {
    if audio_controls.get_state().unwrap_or(State::Disabled) == State::Hovered {
        control_panel
            .text
            .default("Audio Controls - Shuffle, Previous, Pause, Next, Restart   ");
        control_panel.offset = 0;
    }
    if audio_controls.get_state().unwrap_or(State::Disabled) != State::Active {
        return;
    }

    if audio_controls.data[AudioControlButton::SHUFFLE]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Hovered
    {
        control_panel.text.default(" Shuffle Songs - ENTER key   ");
        control_panel.offset = 0;
    }
    if audio_controls.data[AudioControlButton::SHUFFLE]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Active
        && sound.is_some()
    {
        player.shuffle();
        update_song_list(song_list, player);
    }

    if audio_controls.data[AudioControlButton::PREVIOUS]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Hovered
    {
        control_panel.text.default("Previous Song - ENTER key   ");
        control_panel.offset = 0;
    }
    if audio_controls.data[AudioControlButton::PREVIOUS]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Active
        && sound.is_some()
    {
        player.previous();
        *stop_reason = crate::streaming::StopReason::Previous;
        sound.as_mut().unwrap().stop(Tween::default());
    }

    if audio_controls.data[AudioControlButton::PLAY_PAUSE]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Hovered
    {
        control_panel.text.default("Pause/Resume - ENTER key   ");
        control_panel.offset = 0;
    }
    if audio_controls.data[AudioControlButton::PLAY_PAUSE]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Active
        && sound.is_some()
    {
        match sound.as_mut().unwrap().state() {
            PlaybackState::Paused => {
                sound.as_mut().unwrap().resume(Tween::default());
            }
            PlaybackState::Playing => {
                sound.as_mut().unwrap().pause(Tween::default());
            }
            _ => {}
        }
    }

    if audio_controls.data[AudioControlButton::NEXT]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Hovered
    {
        control_panel.text.default("Next Song - ENTER key   ");
        control_panel.offset = 0;
    }
    if audio_controls.data[AudioControlButton::NEXT]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Active
        && sound.is_some()
    {
        let pos_ms = (sound.as_ref().unwrap().position().max(0.0) * 1000.0) as u64;
        *stop_reason = crate::streaming::StopReason::Skipped {
            position_ms: pos_ms,
        };
        sound.as_mut().unwrap().stop(Tween::default());
    }

    if audio_controls.data[AudioControlButton::RESTART]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Hovered
    {
        control_panel.text.default("Restart Song - ENTER key   ");
        control_panel.offset = 0;
    }
    if audio_controls.data[AudioControlButton::RESTART]
        .get_state()
        .unwrap_or(State::Disabled)
        == State::Active
        && sound.is_some()
    {
        sound.as_mut().unwrap().seek_to(0.0);
    }
}

pub fn artist_profile_cache_path() -> PathBuf {
    PROJECT_DIRECTORY
        .data_dir()
        .join(crate::streaming::recommend::ARTIST_PROFILE_CACHE_FILE)
}

pub fn track_metadata_cache_path() -> PathBuf {
    PROJECT_DIRECTORY
        .data_dir()
        .join(crate::streaming::TRACK_METADATA_CACHE_FILE)
}

pub fn hydrate_playlist_metadata(
    player: &PlayerSession,
    streaming: &mut StreamingSession,
    coordinator: &mut crate::streaming::StreamingCoordinator,
    track_cache_path: &std::path::Path,
) {
    let (profile, updates) =
        crate::streaming::scan_cached_playlist_profiles(&player.songs, track_cache_path);
    if !profile.is_empty() {
        coordinator.add_local_track_profile(&profile, 0.75);
    }
    for u in updates {
        streaming.register_track_context(
            u.song_key,
            crate::streaming::session::TrackContext {
                recording_mbid: u.recording_mbid,
                artists: u.artists,
                tag_profile: u.profile,
            },
        );
    }
}

pub fn trigger_metadata_backfill(
    streaming: &mut StreamingSession,
    player: &PlayerSession,
    playlist_dir: Option<&str>,
    force_index_only: bool,
) {
    let cfg = configuration!().streaming.clone();
    if !cfg.enabled {
        return;
    }
    let meta = &cfg.metadata;
    let mode = if meta.backfill_missing {
        Some(crate::streaming::MetadataBackfillMode::IndexAndEmbed)
    } else if (cfg.streaming_mode || force_index_only) && meta.index_on_streaming {
        Some(crate::streaming::MetadataBackfillMode::IndexOnly)
    } else {
        None
    };
    let Some(mode) = mode else {
        return;
    };

    let mut targets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (song_key, path_str) in &player.songs {
        let p = PathBuf::from(path_str);
        if seen.insert(p.clone()) {
            targets.push(crate::streaming::BackfillTarget {
                song_key: song_key.clone(),
                path: p,
            });
        }
    }
    if meta.backfill_missing
        && meta.backfill_recommendations
        && let Some(dir) = playlist_dir.filter(|d| !d.is_empty())
    {
        let rec_dir = PathBuf::from(dir).join("recommendations");
        if let Ok(entries) = std::fs::read_dir(&rec_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| !n.starts_with('.') && crate::player::is_allowed_audio_file(n))
                        .unwrap_or(false)
                    && seen.insert(p.clone())
                {
                    let song_key = p
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    targets.push(crate::streaming::BackfillTarget { song_key, path: p });
                }
            }
        }
    }

    streaming.start_metadata_backfill(
        targets,
        mode,
        meta.embed_in_audio,
        meta.backfill_cooldown_hours,
        track_metadata_cache_path(),
        artist_profile_cache_path(),
    );
}

pub fn apply_playlist_guidelines(
    playlist_dir: &std::path::Path,
    streaming: &mut StreamingSession,
    coordinator: &mut crate::streaming::StreamingCoordinator,
) {
    let res = crate::streaming::load_playlist_guidelines(playlist_dir);
    if let Some(err) = res.error {
        warn!("Playlist guidelines error in {:?}: {}", playlist_dir, err);
        logger!().add_entry(EntryId::Streaming, Entry::new(err));
    } else if res.exists
        && let Some(summary) = res.guidelines.summary()
    {
        logger!().add_entry(
            EntryId::Streaming,
            Entry::new_complete(format!("Guidelines active: {}", summary)),
        );
    }
    streaming.set_guidelines(res.guidelines.clone());
    coordinator.set_guidelines(res.guidelines);
}

pub fn collect_lookahead_artists(player: &PlayerSession) -> Vec<String> {
    let start = (player.current_index + 1).min(player.songs.len());
    let end = (player.current_index + 5).min(player.songs.len());
    let mut out = Vec::new();
    for i in start..end {
        if let Some((key, _)) = player.songs.get_index(i) {
            let (artists, _) = crate::streaming::library::parse_song_name(key);
            out.extend(artists);
        }
    }
    out
}

pub fn build_scoring_context(
    player: &PlayerSession,
    streaming: &StreamingSession,
    coordinator: &crate::streaming::StreamingCoordinator,
    profile_cache_path: &std::path::Path,
) -> crate::streaming::scoring::ScoringContext {
    let (cur_key, cur_path) = match player.current() {
        Some((k, p)) => (Some(k.as_str()), Some(p.as_str())),
        None => (None, None),
    };
    let current_artists = cur_key
        .map(|k| crate::streaming::library::parse_song_name(k).0)
        .unwrap_or_default();
    let current_track_profile =
        streaming.active_track_profile(cur_key, cur_path, profile_cache_path);

    let mut ctx = crate::streaming::scoring::ScoringContext {
        playlist_profile: coordinator.playlist_profile.clone(),
        current_track_profile,
        current_artists,
        lookahead_artists: collect_lookahead_artists(player),
        recent_artists: coordinator.recent_artists_slice(),
        seed_artists: coordinator.seed_artists.clone(),
        guidelines: coordinator.guidelines.clone(),
        ..Default::default()
    };
    coordinator.populate_scoring_feedback(&mut ctx);
    ctx
}

pub fn trigger_recommendation_refresh(
    streaming: &mut StreamingSession,
    player: &PlayerSession,
    mode: crate::streaming::RefreshMode,
) {
    if mode == crate::streaming::RefreshMode::UiAndPool {
        streaming.ui_refresh_pending = true;
    }
    if streaming.refreshing {
        return;
    }

    let library = LibraryIndex::from_song_keys(&player.songs);
    let artist_count = library.artist_count();

    if artist_count == 0 && !streaming.guidelines.has_seeds() {
        streaming.send_event(crate::streaming::StreamingEvent::RecommendationsReady {
            generation: streaming.refresh_generation,
            tracks: Vec::new(),
            playlist_profile: crate::streaming::TagProfile::default(),
            seed_artists: Vec::new(),
            ui_tracks: Vec::new(),
            update_ui: false,
        });
        return;
    }

    logger!().add_entry(
        EntryId::Streaming,
        Entry::new(format!(
            "Refreshing recommendations (found {} artists in library)...",
            artist_count
        )),
    );

    let (active_artist, active_song_title) = player
        .current()
        .map(|(k, _)| {
            let (artists, title) = crate::streaming::library::parse_song_name(k);
            (
                artists.into_iter().next(),
                if title.is_empty() { None } else { Some(title) },
            )
        })
        .unwrap_or((None, None));

    let per_fetch = configuration!().streaming.recommendations_per_fetch;
    let config = StreamingConfigSnapshot {
        recommendations_per_fetch: per_fetch,
        pool_size: per_fetch.max(40),
        listenbrainz_mode: configuration!().streaming.listenbrainz_mode.clone(),
        guidelines: streaming.guidelines.clone(),
        active_artist,
        active_song_title,
    };
    streaming.refresh_recommendations(library, config, artist_profile_cache_path(), mode);
}

pub fn trigger_lyrics_backfill(
    streaming: &StreamingSession,
    player: &PlayerSession,
    playlist_dir: Option<&str>,
) {
    let config = configuration!();
    let lyrics_cfg = config.lyrics.clone();
    let ytdlp_path = config.streaming.ytdlp_path.clone();
    drop(config);

    if !lyrics_cfg.enabled || (!lyrics_cfg.backfill_missing && !lyrics_cfg.backfill_recommendations)
    {
        return;
    }

    let mut targets: Vec<PathBuf> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            targets.push(p);
        }
    };

    if lyrics_cfg.backfill_missing {
        if let Some((_, cur)) = player.current() {
            push_unique(PathBuf::from(cur));
        }
        for path in player.songs.values() {
            push_unique(PathBuf::from(path));
        }
    }

    if lyrics_cfg.backfill_recommendations
        && let Some(dir) = playlist_dir.filter(|d| !d.is_empty())
    {
        let rec_dir = PathBuf::from(dir).join("recommendations");
        if let Ok(entries) = std::fs::read_dir(&rec_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| !n.starts_with('.') && crate::player::is_allowed_audio_file(n))
                        .unwrap_or(false)
                {
                    push_unique(p);
                }
            }
        }
    }

    let cache_path = PROJECT_DIRECTORY
        .data_dir()
        .join("lyrics_backfill_cache.json");
    streaming.start_lyrics_backfill(targets, ytdlp_path, lyrics_cfg, cache_path);
}

pub fn handle_search_controls(
    search: &mut SearchBox,
    recommendations: &mut Grid,
    streaming: &mut StreamingSession,
    control_panel: &mut Text,
) {
    if let Some(query) = search.take_submitted_query() {
        let config = configuration!();
        let ytdlp_path = config.streaming.ytdlp_path.clone();
        let max_results = config.streaming.recommendations_per_fetch;
        drop(config);

        set_recommendations_loading(recommendations);
        streaming.recommendations.clear();
        streaming.search(query.clone(), ytdlp_path, max_results);

        logger!().add_entry(
            EntryId::Streaming,
            Entry::new(format!("Searching for '{}'...", query)),
        );
        control_panel
            .text
            .default(format!("Searching for '{}'...   ", query));
        control_panel.offset = 0;
    }
}

pub fn handle_streaming_controls(
    recommendations: &mut Grid,
    streaming: &mut StreamingSession,
    player: &PlayerSession,
    playlist_dropdown: &mut PlaylistDropdown,
    control_panel: &mut Text,
) {
    if !configuration!().streaming.enabled {
        return;
    }

    if recommendations.get_state().unwrap_or(State::Disabled) == State::Hovered {
        control_panel
            .text
            .default("Recommendations - Download, Refresh   ");
        control_panel.offset = 0;
    }
    if recommendations.get_state().unwrap_or(State::Disabled) != State::Active {
        return;
    }

    let last_index = recommendations.data.len() - 1;

    for i in 0..=last_index {
        let is_refresh_row = i == last_index;

        if recommendations.data[i]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Hovered
        {
            if is_refresh_row {
                control_panel
                    .text
                    .default("Refresh Recommendations - ENTER key   ");
            } else if let Some(track) = streaming.recommendations.get(i) {
                if track.recording_mbid.is_some() || track.video_id.is_some() {
                    control_panel
                        .text
                        .default(format!("Download This Track - ENTER key   ",));
                } else {
                    control_panel.text.default("N/A   ");
                }
            } else {
                control_panel
                    .text
                    .default("Download This Track - ENTER key   ");
            }
            control_panel.offset = 0;
        }

        if recommendations.data[i]
            .get_state()
            .unwrap_or(State::Disabled)
            == State::Active
        {
            if is_refresh_row {
                let was_searching = matches!(
                    streaming.display_mode,
                    crate::streaming::session::StreamingDisplayMode::Search { .. }
                );
                streaming.display_mode =
                    crate::streaming::session::StreamingDisplayMode::Recommendations;
                let limit = configuration!().streaming.recommendations_per_fetch;

                if let Some(batch) = streaming.take_next_ui_batch(limit) {
                    crate::builders::update_recommendation_labels(recommendations, &batch);
                    if streaming.unshown_pool.is_empty() {
                        trigger_recommendation_refresh(
                            streaming,
                            player,
                            crate::streaming::RefreshMode::PoolOnly,
                        );
                    }
                } else {
                    if was_searching {
                        if let Some(restored) = streaming.restore_pool_batch_if_available(limit) {
                            crate::builders::update_recommendation_labels(
                                recommendations,
                                &restored,
                            );
                        } else {
                            crate::builders::set_recommendations_loading(recommendations);
                            streaming.recommendations.clear();
                        }
                    } else if streaming.recommendations.is_empty() {
                        crate::builders::set_recommendations_loading(recommendations);
                    }
                    trigger_recommendation_refresh(
                        streaming,
                        player,
                        crate::streaming::RefreshMode::UiAndPool,
                    );
                    trigger_metadata_backfill(
                        streaming,
                        player,
                        playlist_dropdown.current_path(),
                        true,
                    );
                }
            } else if let Some(track) = streaming.recommendations.get(i).cloned() {
                let config = configuration!();
                let download_dir = if config.streaming.download_directory.is_empty() {
                    if let Some(current_playlist_path) = playlist_dropdown.current_path() {
                        PathBuf::from(current_playlist_path)
                    } else {
                        PathBuf::from(&config.songs_directory)
                    }
                } else {
                    PathBuf::from(&config.streaming.download_directory)
                };
                let download_options =
                    crate::streaming::DownloadOptions::from_streaming(&config.streaming)
                        .with_cache_paths(
                            track_metadata_cache_path(),
                            artist_profile_cache_path(),
                        );
                let lyrics_config = config.lyrics.clone();
                drop(config);

                let insert_after_key = if let Some(last_anchor) = &streaming.last_manual_anchor {
                    Some(last_anchor.clone())
                } else {
                    player.current().map(|(k, _)| k.clone())
                };
                let song_key = crate::streaming::recommend::sanitize_filename(&track.song_name());
                streaming.last_manual_anchor = Some(song_key);

                let playlist_dir = if let Some(current_playlist_path) = playlist_dropdown.current_path() {
                    PathBuf::from(current_playlist_path)
                } else {
                    download_dir.clone()
                };

                streaming.start_download(
                    track,
                    download_dir,
                    download_options,
                    lyrics_config,
                    crate::streaming::session::DownloadOrigin::Manual {
                        playlist_dir,
                        insert_after_key,
                    },
                );
            }
        }
    }
}

pub fn handle_playlist_controls(
    playlist_dropdown: &mut PlaylistDropdown,
    streaming: &mut StreamingSession,
    streaming_coordinator: &mut crate::streaming::StreamingCoordinator,
    recommendations: &mut Grid,
    player: &mut PlayerSession,
    song_list: &mut Grid,
    sound: &mut Option<PlaybackHandle>,
    control_panel: &mut Text,
    stop_reason: &mut crate::streaming::StopReason,
) {
    if playlist_dropdown.get_state().unwrap_or(State::Disabled) == State::Hovered {
        control_panel.text.default("Playlist Controls - Switch   ");
        control_panel.offset = 0;
    }

    if playlist_dropdown.get_state().unwrap_or(State::Disabled) == State::Active {
        control_panel
            .text
            .default("Switch Playlist - UP or DOWN arrow keys, or Enter key   ");
        control_panel.offset = 0;
    }

    if playlist_dropdown.take_changed().is_none() {
        return;
    }

    let Some(path) = playlist_dropdown.current_path().map(|p| p.to_string()) else {
        return;
    };

    *stop_reason = crate::streaming::StopReason::PlaylistSwitch;
    if let Some(current_sound) = sound.as_mut() {
        current_sound.stop(Tween::default());
    }
    *sound = None;

    player.set_preferred_extension(Some(
        configuration!().streaming.download_format.extension(),
    ));
    player.load_playlist(&path);
    streaming.invalidate_and_clear_for_playlist_switch();
    streaming_coordinator.reset();
    let history_limit = configuration!().streaming.metadata.played_history_limit;
    streaming_coordinator.load_playlist_state(std::path::Path::new(&path), history_limit);
    hydrate_playlist_metadata(
        player,
        streaming,
        streaming_coordinator,
        &track_metadata_cache_path(),
    );
    if configuration!().preshuffle {
        player.shuffle();
    }
    update_song_list(song_list, player);
    apply_playlist_guidelines(std::path::Path::new(&path), streaming, streaming_coordinator);
    let ctx = build_scoring_context(
        player,
        streaming,
        streaming_coordinator,
        &artist_profile_cache_path(),
    );
    streaming.update_scoring_context(ctx);

    set_recommendations_loading(recommendations);
    trigger_recommendation_refresh(
        streaming,
        player,
        crate::streaming::RefreshMode::UiAndPool,
    );
    trigger_lyrics_backfill(streaming, player, Some(&path));
    trigger_metadata_backfill(streaming, player, Some(&path), false);

    if configuration!().restore_last_playlist
        && let Err(e) = save_last_playlist(path)
    {
        warn!("Failed to save last playlist: {}", e);
    }
}
