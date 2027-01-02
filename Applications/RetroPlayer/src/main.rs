use directories::ProjectDirs;
use discord_presence::Client;
use kira::{AudioManager, AudioManagerSettings, DefaultBackend, Tween};
use retro_engine::Stylize;
use retro_engine::components::trait_def::Component;
use retro_engine::components::*;
use retro_engine::core::Terminal;
use retro_engine::feeders::trait_def::Feeder;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use std::sync::{Arc, LazyLock, Mutex};

mod alignment;
mod builders;
mod components;
mod configuration;
mod handlers;
mod logger;
mod overlay;
mod playback;
mod player;
mod presence;
mod streaming;
mod theme;
mod views;

use builders::*;
use components::*;
use configuration::*;
use logger::*;
use playback::{PlaybackHandle, play_track};
use player::*;
use presence::*;
use views::*;

use crate::{
    handlers::{
        apply_playlist_guidelines, artist_profile_cache_path, build_scoring_context,
        collect_lookahead_artists, hydrate_playlist_metadata, track_metadata_cache_path,
        trigger_lyrics_backfill, trigger_metadata_backfill, trigger_recommendation_refresh,
    },
    streaming::{session::StreamingEvent, ytdlp},
    views::{control::ControlView, log::LogView, streaming::StreamingView},
};

pub static PROJECT_DIRECTORY: LazyLock<ProjectDirs> = LazyLock::new(|| {
    let project_directory = ProjectDirs::from("is-a.dev", "The-Nice-One", "RetroPlayer");
    project_directory.expect("Application directory not found")
});

fn main() {
    if std::env::args().any(|arg| arg == "--lyrics-overlay") {
        crate::overlay::run_overlay_process();
        return;
    }

    let (mut playlist_paths, restore_last_playlist) = {
        let config = configuration!();
        let mut paths = Vec::<String>::new();
        if !config.songs_directory.is_empty() {
            paths.push(config.songs_directory.clone());
        }
        for dir in &config.song_directories {
            if !dir.is_empty() && !paths.contains(dir) {
                paths.push(dir.clone());
            }
        }
        (paths, config.restore_last_playlist)
    };
    if playlist_paths.is_empty() {
        playlist_paths.push(String::new());
    }

    let mut selected_playlist = 0;
    if restore_last_playlist
        && let Some(previous_path) = load_last_playlist()
        && let Some(previous_index) = playlist_paths.iter().position(|p| *p == previous_path)
    {
        selected_playlist = previous_index;
    }
    let mut player = PlayerSession::default();
    player.set_preferred_extension(Some(
        configuration!().streaming.download_format.extension(),
    ));
    if let Some(path) = playlist_paths.get(selected_playlist) {
        player.load_playlist(path);
        if configuration!().preshuffle {
            player.shuffle();
        }
    }

    let mut discord_rpc_handles = vec![];
    let discord_rpc = if configuration!().discord_presence {
        LOGGER.lock().unwrap().add_entry(
            EntryId::DiscordPresence,
            Entry::new(String::from("Starting discord presence")),
        );
        Arc::new(Mutex::new(Some(Client::new(1421950568858910758))))
    } else {
        Arc::new(Mutex::new(None))
    };
    start_discord_rpc(&discord_rpc, &mut discord_rpc_handles);
    ytdlp::is_available(&configuration!().streaming.ytdlp_path);
    if configuration!().streaming.enabled
        && configuration!().streaming.download_format == DownloadFormat::Mp4
    {
        let ffmpeg_path = configuration!().streaming.ffmpeg_path.clone();
        if !ytdlp::is_ffmpeg_available(&ffmpeg_path) {
            let msg = format!(
                "MP4 downloads enabled, but ffmpeg was not found at '{}'",
                ffmpeg_path
            );
            ::log::warn!("{}", msg);
            logger!().add_entry(EntryId::Streaming, Entry::new(msg.clone()));
            if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                entry.fail(msg);
            }
        }
    }

    let (media_tx, media_rx) = std::sync::mpsc::channel();
    let mut media_controls = {
        let config = PlatformConfig {
            dbus_name: "retro_player",
            display_name: "Retro Player",
            #[cfg(target_os = "windows")]
            hwnd: unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                // Create a hidden window to host SMTC
                let hwnd = CreateWindowExA(
                    0,
                    "STATIC\0".as_ptr(),
                    "RetroPlayerMediaHost\0".as_ptr() as *const u8, // Explicit cast for clarity
                    0,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(), // No parent (top-level)
                    std::ptr::null_mut(), // No menu
                    std::ptr::null_mut(), // No instance
                    std::ptr::null(),
                );
                if hwnd == std::ptr::null_mut() {
                    None
                } else {
                    Some(hwnd as _)
                }
            },
            #[cfg(not(target_os = "windows"))]
            hwnd: None,
        };
        let mut controls = MediaControls::new(config).expect("Failed to init media controls");
        controls
            .attach(move |event| {
                let _ = media_tx.send(event);
            })
            .ok();
        controls
    };

    let mut terminal = Terminal::init();
    terminal.hide_cursor();
    terminal.configuration.overwrite_lines = true;

    let mut manager = AudioManager::<DefaultBackend>::new(AudioManagerSettings::default()).unwrap();
    let mut sound: Option<PlaybackHandle> = None;

    let mut side_bar = VerticalLine::default();
    side_bar
        .start("┌".with(theme!().accent))
        .middle("|".with(theme!().accent))
        .end("└".with(theme!().accent))
        .height(3);

    let mut song_list = Grid::new((1, 3));
    let mut audio_controls = new_audio_controls();
    let mut volume_bar = VolumeBar::new();
    let mut player_bar = new_player_bar();

    let (view_group, control_radio, log_radio, streaming_radio) = new_view_group();
    let mut header = new_header(
        view_group,
        control_radio.clone(),
        log_radio.clone(),
        streaming_radio.clone(),
    );
    header.set_state(State::Hovered);
    let mut control_panel = Text::new(
        "ARROW keys to navigate between items, ENTER key to select, and ESC key to go back   ",
        None,
        None,
        0,
        true,
    );

    let log = LogDisplay::from_logger(&LOGGER);

    let mut search = SearchBox::new();
    let mut recommendations =
        new_recommendations_grid(configuration!().streaming.recommendations_per_fetch);
    let active_playlist_dir = playlist_paths.get(selected_playlist).cloned();
    let mut playlist_dropdown = PlaylistDropdown::new(playlist_paths, selected_playlist);
    let mut streaming_session = streaming::StreamingSession::with_batch_size(
        configuration!().streaming.recommendations_per_fetch,
    )
    .with_models_dir(PROJECT_DIRECTORY.data_dir().join("alignment_models"));
    let mut streaming_coordinator = streaming::StreamingCoordinator::new();
    if let Some(dir) = active_playlist_dir.as_deref().filter(|d| !d.is_empty()) {
        let history_limit = configuration!().streaming.metadata.played_history_limit;
        streaming_coordinator.load_playlist_state(std::path::Path::new(dir), history_limit);
        hydrate_playlist_metadata(
            &player,
            &mut streaming_session,
            &mut streaming_coordinator,
            &track_metadata_cache_path(),
        );
        apply_playlist_guidelines(
            std::path::Path::new(dir),
            &mut streaming_session,
            &mut streaming_coordinator,
        );
    }
    streaming_session.update_scoring_context(build_scoring_context(
        &player,
        &streaming_session,
        &streaming_coordinator,
        &artist_profile_cache_path(),
    ));
    if configuration!().streaming.enabled {
        trigger_recommendation_refresh(
            &mut streaming_session,
            &player,
            streaming::RefreshMode::UiAndPool,
        );
    }
    trigger_lyrics_backfill(&streaming_session, &player, active_playlist_dir.as_deref());
    trigger_metadata_backfill(
        &mut streaming_session,
        &player,
        active_playlist_dir.as_deref(),
        false,
    );

    let mut null_component = retro_engine::components::Null::disabled();
    let mut null_component_2 = retro_engine::components::Null::disabled();
    let mut view_registry = ViewRegistry::<AppView>::new();

    view_registry.register(Box::new(ControlView::new()));
    view_registry.register(Box::new(StreamingView::new()));
    view_registry.register(Box::new(LogView::new()));

    let mut running = true;
    let mut stop_reason = streaming::StopReason::None;
    let mut last_topup_refresh_attempt: Option<std::time::Instant> =
        Some(std::time::Instant::now());
    let mut last_refresh_generation = streaming_session.refresh_generation;
    let mut overlay_bridge = {
        let cfg = configuration!();
        let colors = crate::theme::OverlayThemeColors::from_theme(&cfg.theme);
        crate::overlay::bridge::OverlayBridge::new(cfg.lyrics_layer.clone(), colors)
    };
    let mut next_track_id: u64 = 1;
    let mut active_track_id: Option<u64> = None;
    let mut active_track_duration_ms: u64 = 0;
    let mut playback_failures_in_row: usize = 0;

    while running {
        terminal.poll(100);
        terminal.top();

        if streaming_session.refresh_generation != last_refresh_generation {
            last_refresh_generation = streaming_session.refresh_generation;
            last_topup_refresh_attempt = Some(std::time::Instant::now());
        }

        if manager.main_track().num_sounds() == 0
            && !player.songs.is_empty()
            && playback_failures_in_row < player.songs.len()
        {
            let reason = std::mem::take(&mut stop_reason);
            match reason {
                streaming::StopReason::Previous => {}
                streaming::StopReason::PlaylistSwitch => {
                    active_track_id = None;
                    active_track_duration_ms = 0;
                }
                streaming::StopReason::None | streaming::StopReason::Skipped { .. } => {
                    if active_track_id.is_some()
                        && active_track_duration_ms > 0
                        && let Some(outcome) = streaming::classify_playback_outcome(
                            reason,
                            active_track_duration_ms,
                        )
                        && let Some((finished_key, finished_path)) =
                            player.current().map(|(k, p)| (k.clone(), p.clone()))
                    {
                        let is_auto_stream_track = finished_path.contains("recommendations");
                        let ctx_entry = streaming_session.track_contexts.get(&finished_key).cloned();
                        let artists = ctx_entry
                            .as_ref()
                            .map(|c| c.artists.clone())
                            .filter(|a| !a.is_empty())
                            .unwrap_or_else(|| {
                                streaming::library::parse_song_name(&finished_key).0
                            });
                        let tags = ctx_entry
                            .as_ref()
                            .filter(|c| !c.tag_profile.is_empty())
                            .map(|c| c.tag_profile.to_sorted_pairs())
                            .or_else(|| {
                                streaming_session
                                    .active_track_profile(
                                        Some(&finished_key),
                                        Some(&finished_path),
                                        &artist_profile_cache_path(),
                                    )
                                    .map(|p| p.to_sorted_pairs())
                            })
                            .unwrap_or_default();
                        streaming_coordinator.record_playback_outcome(
                            outcome,
                            &finished_key,
                            &artists,
                            &tags,
                            is_auto_stream_track,
                        );
                        streaming_session.update_scoring_context(build_scoring_context(
                            &player,
                            &streaming_session,
                            &streaming_coordinator,
                            &artist_profile_cache_path(),
                        ));
                    }
                    active_track_id = None;
                    active_track_duration_ms = 0;

                    let is_auto_stream = player
                        .current()
                        .map(|(_, path)| path.contains("recommendations"))
                        .unwrap_or(false);

                    if is_auto_stream {
                        if let Some((removed_name, _)) = player.advance_and_remove_current() {
                            let ctx = streaming_session.track_contexts.get(&removed_name).cloned();
                            streaming_coordinator.mark_played(
                                &removed_name,
                                ctx.as_ref().and_then(|c| c.recording_mbid.as_deref()),
                                ctx.as_ref().map(|c| c.artists.as_slice()).unwrap_or(&[]),
                            );
                        }
                    } else {
                        player.next();
                    }

                    if configuration!().streaming.streaming_mode {
                        if streaming_coordinator.on_song_played() {
                            trigger_recommendation_refresh(
                                &mut streaming_session,
                                &player,
                                streaming::RefreshMode::PoolOnly,
                            );
                        }
                    }
                }
            }

            if let Some((song_name, path)) = player.current().map(|(n, p)| (n.clone(), p.clone())) {
                match play_track(
                    &mut manager,
                    std::path::Path::new(&path),
                    kira::Decibels(volume_bar.db),
                ) {
                    Ok((handle, duration)) => {
                        playback_failures_in_row = 0;
                        player_bar.maximum = duration.as_secs() as u32;
                        sound = Some(handle);

                        let track_id = next_track_id;
                        next_track_id = next_track_id.wrapping_add(1).max(1);
                        active_track_id = Some(track_id);
                        let duration_ms = duration.as_millis() as u64;
                        active_track_duration_ms = duration_ms;
                        if let Some(lyrics) = crate::streaming::load_lyrics_for_track(
                            std::path::Path::new(&path),
                            Some(duration_ms),
                        ) {
                            overlay_bridge.set_track(
                                track_id,
                                lyrics.granularity,
                                lyrics.lines,
                                duration_ms,
                            );
                        } else {
                            overlay_bridge.clear_track();
                        }

                        media_controls
                            .set_metadata(MediaMetadata {
                                title: Some(&song_name),
                                artist: Some("Retro Player"),
                                album: None,
                                duration: Some(std::time::Duration::from_secs(
                                    player_bar.maximum as u64,
                                )),
                                cover_url: None,
                            })
                            .ok();

                        update_song_list(&mut song_list, &player);
                        streaming_session.update_scoring_context(build_scoring_context(
                            &player,
                            &streaming_session,
                            &streaming_coordinator,
                            &artist_profile_cache_path(),
                        ));
                        let activity = build_activity(&player);
                        update_discord_rpc(&discord_rpc, &mut discord_rpc_handles, activity);
                    }
                    Err(err) => {
                        playback_failures_in_row += 1;
                        sound = None;
                        overlay_bridge.clear_track();
                        active_track_id = None;
                        logger!().add_entry(
                            EntryId::Player,
                            Entry::new(format!("Failed to play {}: {}", song_name, err)),
                        );
                        if let Some(entry) = logger!().get_entry(EntryId::Player) {
                            entry.fail(format!("Failed to play {}: {}", song_name, err));
                        }
                        update_song_list(&mut song_list, &player);
                    }
                }
            }
        }

        if let Some(s) = &sound {
            let playback = match s.state() {
                kira::sound::PlaybackState::Playing => MediaPlayback::Playing {
                    progress: Some(MediaPosition(std::time::Duration::from_secs_f64(
                        s.position(),
                    ))),
                },
                kira::sound::PlaybackState::Paused => MediaPlayback::Paused {
                    progress: Some(MediaPosition(std::time::Duration::from_secs_f64(
                        s.position(),
                    ))),
                },
                _ => MediaPlayback::Stopped,
            };
            media_controls.set_playback(playback).ok();

            if let GridItem::Toggle(toggle) = &mut audio_controls.data[2] {
                toggle.is_on = s.state() == kira::sound::PlaybackState::Playing;
            }
        }

        while let Ok(event) = media_rx.try_recv() {
            match event {
                MediaControlEvent::Play | MediaControlEvent::Pause | MediaControlEvent::Toggle => {
                    if let Some(s) = sound.as_mut() {
                        match s.state() {
                            kira::sound::PlaybackState::Playing => {
                                s.pause(Tween::default());
                            }
                            kira::sound::PlaybackState::Paused => {
                                s.resume(Tween::default());
                            }
                            _ => {}
                        }
                    }
                }
                MediaControlEvent::Next => {
                    playback_failures_in_row = 0;
                    if let Some(s) = sound.as_mut() {
                        let pos_ms = (s.position().max(0.0) * 1000.0) as u64;
                        stop_reason = streaming::StopReason::Skipped {
                            position_ms: pos_ms,
                        };
                        s.stop(Tween::default());
                    }
                }
                MediaControlEvent::Previous => {
                    playback_failures_in_row = 0;
                    player.previous();
                    stop_reason = streaming::StopReason::Previous;
                    if let Some(s) = sound.as_mut() {
                        s.stop(Tween::default());
                    }
                }
                _ => {}
            }
        }

        if let Some(radio) = header.get_active_radio(view_group) {
            if let Some(id) = radio.id {
                view_registry.switch_to(id);
            }
        }

        // Handle streaming events
        for event in streaming_session.poll() {
            match event {
                StreamingEvent::RecommendationsReady {
                    tracks,
                    playlist_profile,
                    seed_artists,
                    ui_tracks,
                    update_ui,
                    ..
                } => {
                    let library = crate::streaming::LibraryIndex::from_song_keys(&player.songs);
                    streaming_coordinator.set_playlist_profile(playlist_profile, seed_artists);
                    streaming_coordinator.add_candidates(tracks.clone(), &library.artist_names());
                    streaming_session.update_scoring_context(build_scoring_context(
                        &player,
                        &streaming_session,
                        &streaming_coordinator,
                        &artist_profile_cache_path(),
                    ));

                    if update_ui {
                        update_recommendation_labels(&mut recommendations, &ui_tracks);
                    }
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        if tracks.is_empty() {
                            if streaming_coordinator.guidelines.is_artist_restricted()
                                || !streaming_coordinator.guidelines.allow_genres.is_empty()
                            {
                                entry.fail("Found 0 recommendations matching guidelines.json restrictions.");
                            } else {
                                entry.fail("Found 0 recommendations. Try adding more songs with 'Artist - Title' filenames.");
                            }
                        } else {
                            entry.complete(format!(
                                "Found {} tracks based on your library",
                                tracks.len()
                            ));
                        }
                    }
                }
                StreamingEvent::RecommendationsFailed {
                    error,
                    ui_tracks,
                    update_ui,
                    ..
                } => {
                    if update_ui {
                        update_recommendation_labels(&mut recommendations, &ui_tracks);
                    }
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        entry.fail(format!("Streaming error: {}", error));
                    }
                }
                StreamingEvent::SearchResultsReady(query, tracks) => {
                    update_recommendation_labels(&mut recommendations, &tracks);
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        if tracks.is_empty() {
                            entry.fail(format!("Found 0 results for '{}'", query));
                        } else {
                            entry.complete(format!(
                                "Found {} results for '{}'",
                                tracks.len(),
                                query
                            ));
                        }
                    }
                }
                StreamingEvent::SearchResultsFailed(query, err) => {
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        entry.fail(format!("Search failed for '{}': {}", query, err));
                    }
                }
                StreamingEvent::DownloadStarted(key) => {
                    logger!().add_entry(
                        EntryId::Streaming,
                        Entry::new(format!("Downloading: {}", key)),
                    );
                }
                StreamingEvent::DownloadStatus(_key, status) => {
                    logger!().add_entry(EntryId::Streaming, Entry::new(status));
                }
                StreamingEvent::DownloadComplete {
                    song_key,
                    path,
                    origin,
                    recording_mbid,
                    artists,
                    tags,
                    ..
                } => {
                    let cached_filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("{}.mp3", song_key));
                    let current_playlist = playlist_dropdown
                        .current_path()
                        .map(std::path::PathBuf::from);
                    let target_playlist = match &origin {
                        crate::streaming::session::DownloadOrigin::Manual {
                            playlist_dir, ..
                        } => playlist_dir,
                        crate::streaming::session::DownloadOrigin::Streaming { playlist_dir } => {
                            playlist_dir
                        }
                    };

                    let limit = configuration!().streaming.recommendations_cache_limit;

                    if current_playlist.as_ref() != Some(target_playlist) {
                        // User switched playlists while this download was in flight.
                        // Keep file on disk in target_playlist cache, but drop from current queue.
                        let rec_dir = target_playlist.join("recommendations");
                        let _ = crate::streaming::record_download(&rec_dir, &cached_filename);
                        let _ = crate::streaming::prune_cache(target_playlist, limit, &[]);
                        if matches!(
                            origin,
                            crate::streaming::session::DownloadOrigin::Streaming { .. }
                        ) {
                            streaming_coordinator.is_downloading = false;
                        }
                    } else {
                        match origin {
                            crate::streaming::session::DownloadOrigin::Manual {
                                insert_after_key,
                                playlist_dir,
                            } => {
                                player.insert_after(
                                    insert_after_key.as_deref(),
                                    song_key.clone(),
                                    path.to_string_lossy().to_string(),
                                );
                                let active: Vec<&str> =
                                    player.songs.values().map(|s| s.as_str()).collect();
                                let rec_dir = playlist_dir.join("recommendations");
                                let _ =
                                    crate::streaming::record_download(&rec_dir, &cached_filename);
                                let _ =
                                    crate::streaming::prune_cache(&playlist_dir, limit, &active);
                            }
                            crate::streaming::session::DownloadOrigin::Streaming {
                                playlist_dir,
                            } => {
                                player.insert_streaming_jitter(
                                    song_key.clone(),
                                    path.to_string_lossy().to_string(),
                                );
                                streaming_coordinator.is_downloading = false;
                                let active: Vec<&str> =
                                    player.songs.values().map(|s| s.as_str()).collect();
                                let rec_dir = playlist_dir.join("recommendations");
                                let _ =
                                    crate::streaming::record_download(&rec_dir, &cached_filename);
                                let _ =
                                    crate::streaming::prune_cache(&playlist_dir, limit, &active);
                            }
                        }
                        playback_failures_in_row = 0;
                        streaming_session.register_track_context(
                            song_key.clone(),
                            crate::streaming::session::TrackContext {
                                recording_mbid,
                                artists,
                                tag_profile: crate::streaming::TagProfile::from_weighted_pairs(&tags),
                            },
                        );
                        update_song_list(&mut song_list, &player);
                        streaming_session.update_scoring_context(build_scoring_context(
                            &player,
                            &streaming_session,
                            &streaming_coordinator,
                            &artist_profile_cache_path(),
                        ));
                    }
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        entry.complete(format!("Download finished: {}", song_key));
                    }
                }
                StreamingEvent::DownloadFailed(key, err) => {
                    streaming_coordinator.is_downloading = false;
                    if let Some(entry) = logger!().get_entry(EntryId::Streaming) {
                        entry.fail(format!("Failed to download {}: {}", key, err));
                    }
                }
                StreamingEvent::LyricsBackfillStarted { total, .. } => {
                    logger!().add_entry(
                        EntryId::LyricsBackfill,
                        Entry::new(format!("Checking lyrics for {} tracks...", total)),
                    );
                }
                StreamingEvent::LyricsBackfillUpdated { path, .. } => {
                    if let (Some((_, current_path)), Some(tid)) =
                        (player.current(), active_track_id)
                        && std::path::Path::new(current_path) == path.as_path()
                        && let Some(lyrics) = crate::streaming::load_lyrics_for_track(
                            &path,
                            Some(active_track_duration_ms),
                        )
                    {
                        overlay_bridge.set_track(
                            tid,
                            lyrics.granularity,
                            lyrics.lines,
                            active_track_duration_ms,
                        );
                    }
                }
                StreamingEvent::LyricsBackfillFinished {
                    checked,
                    updated,
                    skipped,
                    failed,
                    ..
                } => {
                    if let Some(entry) = logger!().get_entry(EntryId::LyricsBackfill) {
                        let summary = format!(
                            "Lyrics backfill finished: {} checked, {} updated, {} skipped, {} failed",
                            checked, updated, skipped, failed
                        );
                        if failed > 0 && updated == 0 {
                            entry.fail(summary);
                        } else {
                            entry.complete(summary);
                        }
                    }
                }
                StreamingEvent::MetadataBackfillStarted { total, .. } => {
                    logger!().add_entry(
                        EntryId::MetadataBackfill,
                        Entry::new(format!("Indexing tags for {} tracks...", total)),
                    );
                }
                StreamingEvent::TrackMetadataUpdated { generation, update } => {
                    if generation == streaming_session.metadata_generation() {
                        streaming_coordinator.add_local_track_profile(&update.profile, 0.75);
                        streaming_session.register_track_context(
                            update.song_key,
                            crate::streaming::session::TrackContext {
                                recording_mbid: update.recording_mbid,
                                artists: update.artists,
                                tag_profile: update.profile,
                            },
                        );
                        streaming_session.update_scoring_context(build_scoring_context(
                            &player,
                            &streaming_session,
                            &streaming_coordinator,
                            &artist_profile_cache_path(),
                        ));
                    }
                }
                StreamingEvent::MetadataBackfillFinished {
                    checked,
                    updated,
                    embedded,
                    skipped,
                    failed,
                    ..
                } => {
                    if let Some(entry) = logger!().get_entry(EntryId::MetadataBackfill) {
                        entry.complete(format!(
                            "Metadata index complete: {} checked, {} updated, {} embedded, {} skipped, {} failed",
                            checked, updated, embedded, skipped, failed
                        ));
                    }
                }
            }
        }

        // Streaming mode queue buffer maintenance
        if configuration!().streaming.enabled && configuration!().streaming.streaming_mode {
            if !streaming_coordinator.is_downloading && !streaming_session.refreshing {
                let lookahead_end = (player.current_index + 5).min(player.songs.len());
                let start = (player.current_index + 1).min(player.songs.len());
                let mut auto_stream_count = 0;
                for i in start..lookahead_end {
                    if let Some((_, path)) = player.songs.get_index(i) {
                        if path.contains("recommendations") {
                            auto_stream_count += 1;
                        }
                    }
                }

                if auto_stream_count < 2 {
                    let library = crate::streaming::LibraryIndex::from_song_keys(&player.songs);
                    let lib_artists = library.artist_names();
                    let mut live_ctx = streaming_session.scoring_context.clone();
                    live_ctx.lookahead_artists = collect_lookahead_artists(&player);
                    live_ctx.recent_artists = streaming_coordinator.recent_artists_slice();
                    streaming_coordinator.populate_scoring_feedback(&mut live_ctx);

                    if let Some((candidate, top_score)) = streaming_coordinator.pick_candidate(
                        |name| player.songs.contains_key(name),
                        &live_ctx,
                        &lib_artists,
                    ) {
                        if top_score < 0.15 && !streaming_session.refreshing {
                            let can_refresh = last_topup_refresh_attempt.map_or(true, |t| {
                                t.elapsed() >= std::time::Duration::from_secs(60)
                            });
                            if can_refresh
                                && (library.artist_count() > 0
                                    || streaming_session.guidelines.has_seeds())
                            {
                                last_topup_refresh_attempt = Some(std::time::Instant::now());
                                trigger_recommendation_refresh(
                                    &mut streaming_session,
                                    &player,
                                    streaming::RefreshMode::PoolOnly,
                                );
                            }
                        }

                        streaming_coordinator.is_downloading = true;
                        let config = configuration!();
                        let base_dir =
                            if let Some(current_playlist_path) = playlist_dropdown.current_path() {
                                std::path::PathBuf::from(current_playlist_path)
                            } else if !config.songs_directory.is_empty() {
                                std::path::PathBuf::from(&config.songs_directory)
                            } else {
                                std::path::PathBuf::from(".")
                            };
                        let download_dir = base_dir.join("recommendations");
                        let download_options =
                            crate::streaming::DownloadOptions::from_streaming(&config.streaming)
                                .with_cache_paths(
                                    track_metadata_cache_path(),
                                    artist_profile_cache_path(),
                                );
                        let lyrics_config = config.lyrics.clone();
                        drop(config);

                        let playlist_dir = base_dir.clone();
                        streaming_session.start_download(
                            candidate,
                            download_dir,
                            download_options,
                            lyrics_config,
                            crate::streaming::session::DownloadOrigin::Streaming { playlist_dir },
                        );
                    } else if streaming_coordinator.candidate_pool.len() < 3
                        && !streaming_session.refreshing
                    {
                        let can_refresh = last_topup_refresh_attempt
                            .map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(60));
                        let has_seeds = library.artist_count() > 0
                            || streaming_session.guidelines.has_seeds();
                        if can_refresh && has_seeds {
                            last_topup_refresh_attempt = Some(std::time::Instant::now());
                            trigger_recommendation_refresh(
                                &mut streaming_session,
                                &player,
                                streaming::RefreshMode::PoolOnly,
                            );
                        }
                    }
                }
            }
        }

        if let Some(view) = view_registry.current_view() {
            let mut view_state = ViewState {
                header: &mut header,
                control_panel: &mut control_panel,
                side_bar: &side_bar,
                song_list: &mut song_list,
                terminal: &terminal,
                running: &mut running,
                null_component: &mut null_component,
                null_component_2: &mut null_component_2,
                player_bar: &mut player_bar,
                audio_controls: &mut audio_controls,
                volume_bar: &mut volume_bar,
                sound: &mut sound,
                player: &mut player,
                stop_reason: &mut stop_reason,
                log: &log,
                search: &mut search,
                recommendations: &mut recommendations,
                playlist_dropdown: &mut playlist_dropdown,
                streaming: &mut streaming_session,
                streaming_coordinator: &mut streaming_coordinator,
            };

            if terminal.event.is_some() {
                let event = terminal.event.as_ref().unwrap().to_owned();

                let components = view.components(&mut view_state);
                view.controller().feed(&event, components);

                let is_release = matches!(
                    &event,
                    retro_engine::Event::Key(key_event)
                        if key_event.kind == retro_engine::KeyEventKind::Release
                );
                if !is_release {
                    playback_failures_in_row = 0;
                    view.handle_event(&event, &mut view_state);
                }
            }

            let rendered = view.render(&mut view_state);
            terminal.print(&rendered);
        }

        if player.songs.is_empty() && active_track_id.is_some() {
            overlay_bridge.clear_track();
            active_track_id = None;
            stop_reason = streaming::StopReason::None;
        } else if player.songs.is_empty() {
            stop_reason = streaming::StopReason::None;
        }
        if let (Some(s), Some(tid)) = (&sound, active_track_id) {
            let pos_ms = (s.position().max(0.0) * 1000.0) as u64;
            let playing = s.state() == kira::sound::PlaybackState::Playing;
            overlay_bridge.sync(tid, pos_ms, playing);
        }
        overlay_bridge.poll();
    }

    overlay_bridge.shutdown();
    terminal.deinit();
    if let Some(mut s) = sound {
        s.stop(Tween::default());
    }

    for handle in discord_rpc_handles {
        handle.join().unwrap();
    }

    if let Ok(client) = Arc::try_unwrap(discord_rpc) {
        let mut client = client.into_inner().unwrap();
        if let Some(client) = client.take() {
            client.shutdown().unwrap();
        }
    }
}
