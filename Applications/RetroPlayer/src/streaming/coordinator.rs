use std::collections::{HashSet, VecDeque};

use super::feedback::{
    PLAYED_HISTORY_FILE, PlaybackOutcome, PlayedHistory, PlayedHistoryEntry,
    PlaylistFeedbackState, now_unix_secs,
};
use super::guidelines::PlaylistGuidelines;
use super::library::parse_song_name;
use super::recommend::RecommendedTrack;
use super::scoring::{
    ScoringContext, canonical_track_key, is_track_allowed, score_candidate, select_weighted_top_k,
};
use super::tags::TagProfile;

const RECENT_ARTISTS_LIMIT: usize = 5;

#[derive(Default)]
pub struct StreamingCoordinator {
    pub candidate_pool: Vec<RecommendedTrack>,
    pub replay_pool: Vec<RecommendedTrack>,
    pub guidelines: PlaylistGuidelines,
    pub playlist_profile: TagProfile,
    pub local_track_profile: TagProfile,
    pub seed_artists: Vec<String>,
    pub played_mbids: HashSet<String>,
    pub played_keys: HashSet<String>,
    pub played_history: PlayedHistory,
    pub feedback: PlaylistFeedbackState,
    pub recent_artists: VecDeque<String>,
    pub songs_played_since_refresh: usize,
    pub is_downloading: bool,
}

fn is_track_played_in(
    played_mbids: &HashSet<String>,
    played_keys: &HashSet<String>,
    track: &RecommendedTrack,
) -> bool {
    if let Some(mbid) = &track.recording_mbid
        && played_mbids.contains(mbid)
    {
        return true;
    }
    let key = canonical_track_key(&track.artists, &track.title);
    played_keys.contains(&key) || played_keys.contains(&track.song_name())
}

impl StreamingCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_guidelines(&mut self, guidelines: PlaylistGuidelines) {
        self.guidelines = guidelines;
    }

    pub fn set_playlist_profile(&mut self, profile: TagProfile, seed_artists: Vec<String>) {
        self.playlist_profile = profile;
        if !self.local_track_profile.is_empty() {
            self.playlist_profile
                .merge_profile(&self.local_track_profile, 0.75);
        }
        self.seed_artists = seed_artists;
    }

    pub fn add_local_track_profile(&mut self, profile: &TagProfile, scale: f32) {
        if profile.is_empty() || scale <= 0.0 {
            return;
        }
        self.local_track_profile.merge_profile(profile, scale);
        self.playlist_profile.merge_profile(profile, scale);
    }

    pub fn load_playlist_state(&mut self, playlist_dir: &std::path::Path, history_limit: usize) {
        self.feedback = PlaylistFeedbackState::load_for_playlist(playlist_dir, history_limit);
        let history_path = playlist_dir
            .join("recommendations")
            .join(PLAYED_HISTORY_FILE);
        self.played_history = if history_limit > 0 {
            PlayedHistory::load(&history_path)
        } else {
            PlayedHistory::default()
        };
        for entry in &self.played_history.entries {
            if !entry.canonical_key.is_empty() {
                self.played_keys.insert(entry.canonical_key.clone());
            }
            if let Some(mbid) = &entry.recording_mbid {
                self.played_mbids.insert(mbid.clone());
            }
        }
    }

    pub fn populate_scoring_feedback(&self, ctx: &mut ScoringContext) {
        self.feedback.populate_biases(
            &mut ctx.artist_feedback_bias,
            &mut ctx.tag_feedback_bias,
            &mut ctx.skipped_track_keys,
        );
    }

    pub fn record_playback_outcome(
        &mut self,
        outcome: PlaybackOutcome,
        song_name: &str,
        artists: &[String],
        tags: &[(String, f32)],
        is_auto_stream: bool,
    ) {
        let (parsed_artists, parsed_title) = parse_song_name(song_name);
        let eff_artists = if artists.is_empty() {
            &parsed_artists
        } else {
            artists
        };
        let canonical = canonical_track_key(eff_artists, &parsed_title);
        self.feedback
            .apply_outcome(outcome, &canonical, eff_artists, tags, is_auto_stream);
    }

    pub fn recent_artists_slice(&self) -> Vec<String> {
        self.recent_artists.iter().cloned().collect()
    }

    pub fn is_played(&self, track: &RecommendedTrack) -> bool {
        is_track_played_in(&self.played_mbids, &self.played_keys, track)
    }

    /// Merges newly fetched recommendations into `candidate_pool`, enforcing guidelines
    /// and canonical MBID + normalized key deduplication. Already-played allowed tracks are
    /// stashed into `replay_pool` for small-catalog exhaustion fallback.
    pub fn add_candidates(
        &mut self,
        tracks: Vec<RecommendedTrack>,
        library_artists: &[String],
    ) {
        for track in tracks {
            if !is_track_allowed(&track, &self.guidelines, library_artists) {
                continue;
            }
            let cand_key = canonical_track_key(&track.artists, &track.title);
            if self.is_played(&track) {
                let in_replay = self.replay_pool.iter().any(|existing| {
                    (track.recording_mbid.is_some()
                        && existing.recording_mbid == track.recording_mbid)
                        || canonical_track_key(&existing.artists, &existing.title) == cand_key
                });
                if !in_replay {
                    self.replay_pool.push(track);
                }
                continue;
            }
            let duplicate = self.candidate_pool.iter().any(|existing| {
                (track.recording_mbid.is_some() && existing.recording_mbid == track.recording_mbid)
                    || canonical_track_key(&existing.artists, &existing.title) == cand_key
            });
            if !duplicate {
                self.candidate_pool.push(track);
            }
        }
    }

    /// Dynamically filters and scores eligible candidates against `ctx`, picking via weighted top-K.
    pub fn pick_candidate<F>(
        &mut self,
        is_in_playlist: F,
        ctx: &ScoringContext,
        library_artists: &[String],
    ) -> Option<(RecommendedTrack, f32)>
    where
        F: Fn(&str) -> bool,
    {
        let guidelines = &ctx.guidelines;
        let played_mbids = &self.played_mbids;
        let played_keys = &self.played_keys;
        self.candidate_pool.retain(|track| {
            let key = canonical_track_key(&track.artists, &track.title);
            !is_in_playlist(&track.song_name())
                && !is_track_played_in(played_mbids, played_keys, track)
                && !ctx.skipped_track_keys.contains(&key)
                && is_track_allowed(track, guidelines, library_artists)
        });

        if !self.candidate_pool.is_empty() {
            let scored: Vec<(usize, f32)> = self
                .candidate_pool
                .iter()
                .enumerate()
                .map(|(i, track)| (i, score_candidate(track, ctx)))
                .collect();

            let top_score = scored.iter().map(|(_, s)| *s).fold(0.0f32, f32::max);
            let chosen_idx = select_weighted_top_k(&scored, 8)?;
            let picked = self.candidate_pool.swap_remove(chosen_idx);
            return Some((picked, top_score));
        }

        // Small-catalog exhaustion fallback: reuse oldest allowed candidates outside skip cooldown.
        self.replay_pool.retain(|track| {
            let key = canonical_track_key(&track.artists, &track.title);
            !is_in_playlist(&track.song_name())
                && !ctx.skipped_track_keys.contains(&key)
                && is_track_allowed(track, guidelines, library_artists)
        });
        if self.replay_pool.is_empty() {
            return None;
        }
        let recent = self.played_history.recent_keys(30);
        let non_recent: Vec<(usize, f32)> = self
            .replay_pool
            .iter()
            .enumerate()
            .filter(|(_, track)| {
                let key = canonical_track_key(&track.artists, &track.title);
                let mbid_recent = track
                    .recording_mbid
                    .as_ref()
                    .map(|m| recent.contains(m))
                    .unwrap_or(false);
                !mbid_recent && !recent.contains(&key)
            })
            .map(|(i, track)| (i, score_candidate(track, ctx)))
            .collect();
        let candidates = if !non_recent.is_empty() {
            non_recent
        } else {
            self.replay_pool
                .iter()
                .enumerate()
                .map(|(i, track)| (i, score_candidate(track, ctx)))
                .collect()
        };
        let top_score = candidates.iter().map(|(_, s)| *s).fold(0.0f32, f32::max);
        let chosen_idx = select_weighted_top_k(&candidates, 8)?;
        let picked = self.replay_pool.swap_remove(chosen_idx);
        Some((picked, top_score))
    }

    pub fn mark_played(
        &mut self,
        song_name: &str,
        recording_mbid: Option<&str>,
        artists: &[String],
    ) {
        self.played_keys.insert(song_name.to_string());
        let (parsed_artists, parsed_title) = parse_song_name(song_name);
        let eff_artists = if artists.is_empty() {
            &parsed_artists
        } else {
            artists
        };
        let canonical = canonical_track_key(eff_artists, &parsed_title);
        self.played_keys.insert(canonical.clone());
        if let Some(mbid) = recording_mbid
            && !mbid.is_empty()
        {
            self.played_mbids.insert(mbid.to_string());
        }
        for artist in eff_artists {
            if !artist.trim().is_empty() {
                if self.recent_artists.len() >= RECENT_ARTISTS_LIMIT {
                    self.recent_artists.pop_front();
                }
                self.recent_artists.push_back(artist.clone());
            }
        }

        let history_limit = self.feedback.history_limit();
        if let Some(history_path) = self.feedback.history_path() {
            self.played_history.record(
                PlayedHistoryEntry {
                    canonical_key: canonical,
                    recording_mbid: recording_mbid
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                    artist: eff_artists.first().cloned().unwrap_or_default(),
                    played_at: now_unix_secs(),
                },
                history_limit,
            );
            if let Err(err) = self.played_history.save(&history_path) {
                log::warn!("Failed to save played history {:?}: {}", history_path, err);
            }
        }
    }

    /// Increments the played counter and returns `true` if it's time to refresh recommendations (every 3 songs).
    pub fn on_song_played(&mut self) -> bool {
        self.songs_played_since_refresh += 1;
        if self.songs_played_since_refresh >= 3 {
            self.songs_played_since_refresh = 0;
            true
        } else {
            false
        }
    }

    /// Resets all coordinator state on playlist switch.
    pub fn reset(&mut self) {
        self.candidate_pool.clear();
        self.replay_pool.clear();
        self.played_mbids.clear();
        self.played_keys.clear();
        self.played_history.clear();
        self.feedback = PlaylistFeedbackState::default();
        self.recent_artists.clear();
        self.playlist_profile = TagProfile::default();
        self.local_track_profile = TagProfile::default();
        self.seed_artists.clear();
        self.songs_played_since_refresh = 0;
        self.is_downloading = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_candidates_dedupes_and_applies_guidelines() {
        let mut coordinator = StreamingCoordinator::default();
        coordinator.set_guidelines(PlaylistGuidelines {
            block_artists: vec!["Blocked".to_string()],
            ..Default::default()
        });

        let tracks = vec![
            RecommendedTrack {
                artists: vec!["Daft Punk".into()],
                title: "One More Time".into(),
                source_artist: "Daft Punk".into(),
                recording_mbid: Some("mbid-1".into()),
                ..Default::default()
            },
            RecommendedTrack {
                artists: vec!["Daft Punk".into()],
                title: "One More Time".into(),
                source_artist: "Daft Punk".into(),
                recording_mbid: Some("mbid-1".into()),
                ..Default::default()
            },
            RecommendedTrack {
                artists: vec!["Blocked".into()],
                title: "Skip Me".into(),
                source_artist: "Blocked".into(),
                ..Default::default()
            },
        ];

        coordinator.add_candidates(tracks, &[]);
        assert_eq!(coordinator.candidate_pool.len(), 1);
        assert_eq!(coordinator.candidate_pool[0].title, "One More Time");
    }

    #[test]
    fn test_pick_candidate_removes_and_respects_mbid_and_key_drift() {
        let mut coordinator = StreamingCoordinator::default();
        let tracks = vec![
            RecommendedTrack {
                artists: vec!["Kavinsky".into()],
                title: "Nightcall".into(),
                source_artist: "Kavinsky".into(),
                recording_mbid: Some("mbid-nightcall".into()),
                tags: vec![("synthwave".into(), 1.0)],
                ..Default::default()
            },
        ];
        coordinator.add_candidates(tracks, &[]);
        assert_eq!(coordinator.candidate_pool.len(), 1);

        let ctx = ScoringContext {
            current_track_profile: Some(TagProfile::from_raw_names(&["synthwave".into()], 1.0)),
            ..Default::default()
        };
        let (picked, score) = coordinator
            .pick_candidate(|_| false, &ctx, &[])
            .unwrap();
        assert_eq!(picked.title, "Nightcall");
        assert!(score > 0.0);
        assert!(coordinator.candidate_pool.is_empty());

        // Mark played with a slightly differently formatted filename -> MBID + canonical key must block re-add
        coordinator.mark_played("Kavinsky - Nightcall (Remastered)", Some("mbid-nightcall"), &["Kavinsky".into()]);
        coordinator.add_candidates(vec![picked], &[]);
        assert!(coordinator.candidate_pool.is_empty());
    }

    #[test]
    fn test_on_song_played_trigger() {
        let mut coordinator = StreamingCoordinator::default();
        assert!(!coordinator.on_song_played());
        assert!(!coordinator.on_song_played());
        assert!(coordinator.on_song_played());
        assert!(!coordinator.on_song_played());
    }

    #[test]
    fn test_reset_clears_all_state() {
        let mut coordinator = StreamingCoordinator::default();
        coordinator.add_candidates(
            vec![RecommendedTrack {
                artists: vec!["Daft Punk".into()],
                title: "One More Time".into(),
                source_artist: "Daft Punk".into(),
                ..Default::default()
            }],
            &[],
        );
        coordinator.mark_played("Played Track", Some("m1"), &["Daft Punk".into()]);
        coordinator.on_song_played();
        coordinator.is_downloading = true;

        coordinator.reset();
        assert!(coordinator.candidate_pool.is_empty());
        assert!(coordinator.played_mbids.is_empty());
        assert!(coordinator.played_keys.is_empty());
        assert!(coordinator.recent_artists.is_empty());
        assert_eq!(coordinator.songs_played_since_refresh, 0);
        assert!(!coordinator.is_downloading);
    }

    #[test]
    fn test_coordinator_persists_played_history_and_uses_small_catalog_fallback() {
        let root =
            std::env::temp_dir().join(format!("retro_test_coord_phist_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let mut coord = StreamingCoordinator::new();
        coord.load_playlist_state(&root, 100);
        coord.mark_played("Alpha - Track One", Some("mbid-1"), &["Alpha".into()]);

        let mut coord2 = StreamingCoordinator::new();
        coord2.load_playlist_state(&root, 100);
        let t1 = RecommendedTrack {
            artists: vec!["Alpha".into()],
            title: "Track One".into(),
            recording_mbid: Some("mbid-1".into()),
            source_artist: "Alpha".into(),
            tags: vec![("synthwave".into(), 1.0)],
            ..Default::default()
        };
        assert!(coord2.is_played(&t1));

        // Simulate adding already-played catalog items into pool -> replay fallback works once
        // outside recent-30 window while preserving strict unplayed behavior for candidate_pool.
        coord2.add_candidates(vec![t1.clone()], &[]);
        assert!(coord2.candidate_pool.is_empty());
        coord2.played_history.clear();
        let ctx = ScoringContext::default();
        let picked = coord2.pick_candidate(|_| false, &ctx, &[]);
        assert!(picked.is_some());
        assert_eq!(picked.unwrap().0.title, "Track One");

        let _ = std::fs::remove_dir_all(&root);
    }
}
