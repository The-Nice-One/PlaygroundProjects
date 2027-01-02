use std::collections::{HashSet, VecDeque};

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
    pub guidelines: PlaylistGuidelines,
    pub playlist_profile: TagProfile,
    pub seed_artists: Vec<String>,
    pub played_mbids: HashSet<String>,
    pub played_keys: HashSet<String>,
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
        self.seed_artists = seed_artists;
    }

    pub fn recent_artists_slice(&self) -> Vec<String> {
        self.recent_artists.iter().cloned().collect()
    }

    pub fn is_played(&self, track: &RecommendedTrack) -> bool {
        is_track_played_in(&self.played_mbids, &self.played_keys, track)
    }

    /// Merges newly fetched recommendations into `candidate_pool`, enforcing guidelines
    /// and canonical MBID + normalized key deduplication.
    pub fn add_candidates(
        &mut self,
        tracks: Vec<RecommendedTrack>,
        library_artists: &[String],
    ) {
        for track in tracks {
            if self.is_played(&track) || !is_track_allowed(&track, &self.guidelines, library_artists)
            {
                continue;
            }
            let cand_key = canonical_track_key(&track.artists, &track.title);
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
            !is_in_playlist(&track.song_name())
                && !is_track_played_in(played_mbids, played_keys, track)
                && is_track_allowed(track, guidelines, library_artists)
        });

        if self.candidate_pool.is_empty() {
            return None;
        }

        let scored: Vec<(usize, f32)> = self
            .candidate_pool
            .iter()
            .enumerate()
            .map(|(i, track)| (i, score_candidate(track, ctx)))
            .collect();

        let top_score = scored
            .iter()
            .map(|(_, s)| *s)
            .fold(0.0f32, f32::max);

        let chosen_idx = select_weighted_top_k(&scored, 8)?;
        let picked = self.candidate_pool.swap_remove(chosen_idx);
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
        self.played_keys.insert(canonical);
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
        self.played_mbids.clear();
        self.played_keys.clear();
        self.recent_artists.clear();
        self.playlist_profile = TagProfile::default();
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
}
