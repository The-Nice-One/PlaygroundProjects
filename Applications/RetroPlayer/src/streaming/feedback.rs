use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::recommend::normalize_artist_name;
use super::tags::normalize_tag;

pub const PLAYED_HISTORY_FILE: &str = ".played_history.json";
pub const PLAYLIST_FEEDBACK_FILE: &str = ".feedback.json";
pub const HALF_LIFE_SECS: f32 = 7.0 * 86_400.0;
pub const SKIP_COOLDOWN_SECS: u64 = 14 * 86_400;
const PRUNE_EPSILON: f32 = 0.02;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopReason {
    #[default]
    None,
    Skipped {
        position_ms: u64,
    },
    Previous,
    PlaylistSwitch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackOutcome {
    EarlySkip,
    Neutral,
    Completed,
}

pub fn classify_playback_outcome(
    stop_reason: StopReason,
    duration_ms: u64,
) -> Option<PlaybackOutcome> {
    match stop_reason {
        StopReason::Previous | StopReason::PlaylistSwitch => None,
        StopReason::None => (duration_ms > 0).then_some(PlaybackOutcome::Completed),
        StopReason::Skipped { position_ms } => {
            if duration_ms == 0 {
                return None;
            }
            let ratio = position_ms as f32 / duration_ms as f32;
            if duration_ms < 15_000 {
                return Some(if ratio >= 0.70 {
                    PlaybackOutcome::Completed
                } else {
                    PlaybackOutcome::Neutral
                });
            }
            if ratio < 0.30 {
                Some(PlaybackOutcome::EarlySkip)
            } else if ratio >= 0.70 {
                Some(PlaybackOutcome::Completed)
            } else {
                Some(PlaybackOutcome::Neutral)
            }
        }
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn atomic_write_json<T: Serialize>(path: &Path, val: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(val)?;
    fs::write(&tmp, json)?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).or_else(|_| {
            let res = fs::copy(&tmp, path);
            let _ = fs::remove_file(&tmp);
            res.map(|_| ()).map_err(|_| err)
        })?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PlayedHistoryEntry {
    pub canonical_key: String,
    #[serde(default)]
    pub recording_mbid: Option<String>,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub played_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PlayedHistory {
    #[serde(default)]
    pub entries: Vec<PlayedHistoryEntry>,
}

impl PlayedHistory {
    pub fn load(path: &Path) -> Self {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(parsed) = serde_json::from_str::<Self>(&raw)
        {
            return parsed;
        }
        Self::default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        atomic_write_json(path, self)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn record(&mut self, entry: PlayedHistoryEntry, limit: usize) {
        if limit == 0 {
            return;
        }
        self.entries.retain(|e| {
            let same_mbid =
                entry.recording_mbid.is_some() && e.recording_mbid == entry.recording_mbid;
            let same_key = !entry.canonical_key.is_empty() && e.canonical_key == entry.canonical_key;
            !(same_mbid || same_key)
        });
        self.entries.push(entry);
        if self.entries.len() > limit {
            let excess = self.entries.len() - limit;
            self.entries.drain(0..excess);
        }
    }

    pub fn recent_keys(&self, recent_count: usize) -> HashSet<String> {
        let start = self.entries.len().saturating_sub(recent_count);
        let mut out = HashSet::new();
        for entry in &self.entries[start..] {
            if !entry.canonical_key.is_empty() {
                out.insert(entry.canonical_key.clone());
            }
            if let Some(mbid) = &entry.recording_mbid {
                out.insert(mbid.clone());
            }
        }
        out
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct DecayingSignal {
    pub score: f32,
    pub updated_at: u64,
}

impl DecayingSignal {
    pub fn decayed(&self, now_secs: u64) -> f32 {
        let elapsed = now_secs.saturating_sub(self.updated_at) as f32;
        if elapsed <= 0.0 {
            return self.score;
        }
        self.score * 0.5_f32.powf(elapsed / HALF_LIFE_SECS)
    }

    fn apply_delta(&mut self, delta: f32, now_secs: u64, min: f32, max: f32) {
        let current = self.decayed(now_secs);
        self.score = (current + delta).clamp(min, max);
        self.updated_at = now_secs;
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PlaylistFeedback {
    #[serde(default)]
    pub artists: HashMap<String, DecayingSignal>,
    #[serde(default)]
    pub tags: HashMap<String, DecayingSignal>,
    #[serde(default)]
    pub skipped_tracks: HashMap<String, u64>,
}

impl PlaylistFeedback {
    pub fn load_decayed(path: &Path) -> Self {
        let now = now_unix_secs();
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(mut parsed) = serde_json::from_str::<Self>(&raw)
        {
            parsed.prune(now);
            return parsed;
        }
        Self::default()
    }

    pub fn save(&mut self, path: &Path) -> anyhow::Result<()> {
        self.prune(now_unix_secs());
        atomic_write_json(path, self)
    }

    pub fn prune(&mut self, now_secs: u64) {
        self.artists
            .retain(|_, s| s.decayed(now_secs).abs() >= PRUNE_EPSILON);
        self.tags
            .retain(|_, s| s.decayed(now_secs).abs() >= PRUNE_EPSILON);
        self.skipped_tracks.retain(|_, until| *until > now_secs);
    }

    pub fn apply_streamed_outcome(
        &mut self,
        outcome: PlaybackOutcome,
        canonical_key: &str,
        artists: &[String],
        tags: &[(String, f32)],
        now_secs: u64,
    ) {
        let (artist_delta, tag_delta) = match outcome {
            PlaybackOutcome::EarlySkip => {
                if !canonical_key.is_empty() {
                    self.skipped_tracks.insert(
                        canonical_key.to_string(),
                        now_secs.saturating_add(SKIP_COOLDOWN_SECS),
                    );
                }
                (-0.35, -0.18)
            }
            PlaybackOutcome::Completed => (0.15, 0.12),
            PlaybackOutcome::Neutral => return,
        };

        for artist in artists {
            let key = normalize_artist_name(artist);
            if !key.is_empty() {
                self.artists
                    .entry(key)
                    .or_default()
                    .apply_delta(artist_delta, now_secs, -1.5, 1.0);
            }
        }
        for (raw_tag, _) in tags.iter().take(4) {
            if let Some(norm) = normalize_tag(raw_tag) {
                self.tags
                    .entry(norm)
                    .or_default()
                    .apply_delta(tag_delta, now_secs, -1.5, 1.0);
            }
        }
    }

    pub fn add_artist_biases(&self, out: &mut HashMap<String, f32>, now_secs: u64) {
        for (k, sig) in &self.artists {
            let val = sig.decayed(now_secs);
            if val.abs() >= PRUNE_EPSILON {
                *out.entry(k.clone()).or_insert(0.0) += val;
            }
        }
    }

    pub fn add_tag_biases(&self, out: &mut HashMap<String, f32>, now_secs: u64) {
        for (k, sig) in &self.tags {
            let val = sig.decayed(now_secs);
            if val.abs() >= PRUNE_EPSILON {
                *out.entry(k.clone()).or_insert(0.0) += val;
            }
        }
    }

    pub fn active_skipped_keys(&self, now_secs: u64) -> HashSet<String> {
        self.skipped_tracks
            .iter()
            .filter_map(|(k, &until)| (until > now_secs).then(|| k.clone()))
            .collect()
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionFeedback {
    pub artists: HashMap<String, f32>,
    pub tags: HashMap<String, f32>,
}

impl SessionFeedback {
    pub fn apply_outcome(
        &mut self,
        outcome: PlaybackOutcome,
        artists: &[String],
        tags: &[(String, f32)],
        is_auto_stream: bool,
    ) {
        let (artist_delta, tag_delta) = match outcome {
            PlaybackOutcome::EarlySkip => (if is_auto_stream { -0.25 } else { -0.15 }, -0.22),
            PlaybackOutcome::Completed => (0.08, 0.12),
            PlaybackOutcome::Neutral => return,
        };
        for artist in artists {
            let key = normalize_artist_name(artist);
            if !key.is_empty() {
                let cur = self.artists.get(&key).copied().unwrap_or(0.0);
                self.artists.insert(key, (cur + artist_delta).clamp(-1.0, 0.8));
            }
        }
        for (raw_tag, _) in tags.iter().take(4) {
            if let Some(norm) = normalize_tag(raw_tag) {
                let cur = self.tags.get(&norm).copied().unwrap_or(0.0);
                self.tags.insert(norm, (cur + tag_delta).clamp(-1.0, 0.8));
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PlaylistFeedbackState {
    pub persisted: PlaylistFeedback,
    pub session: SessionFeedback,
    playlist_dir: Option<PathBuf>,
    history_limit: usize,
}

impl PlaylistFeedbackState {
    pub fn load_for_playlist(playlist_dir: &Path, history_limit: usize) -> Self {
        let feedback_path = playlist_dir
            .join("recommendations")
            .join(PLAYLIST_FEEDBACK_FILE);
        Self {
            persisted: PlaylistFeedback::load_decayed(&feedback_path),
            session: SessionFeedback::default(),
            playlist_dir: Some(playlist_dir.to_path_buf()),
            history_limit,
        }
    }

    pub fn history_path(&self) -> Option<PathBuf> {
        self.playlist_dir
            .as_ref()
            .filter(|_| self.history_limit > 0)
            .map(|dir| dir.join("recommendations").join(PLAYED_HISTORY_FILE))
    }

    pub fn history_limit(&self) -> usize {
        self.history_limit
    }

    pub fn apply_outcome(
        &mut self,
        outcome: PlaybackOutcome,
        canonical_key: &str,
        artists: &[String],
        tags: &[(String, f32)],
        is_auto_stream: bool,
    ) {
        self.session
            .apply_outcome(outcome, artists, tags, is_auto_stream);
        if is_auto_stream {
            let now = now_unix_secs();
            self.persisted
                .apply_streamed_outcome(outcome, canonical_key, artists, tags, now);
            if let Some(dir) = &self.playlist_dir {
                let path = dir.join("recommendations").join(PLAYLIST_FEEDBACK_FILE);
                if let Err(err) = self.persisted.save(&path) {
                    log::warn!("Failed to save playlist feedback {:?}: {}", path, err);
                }
            }
        }
    }

    pub fn populate_biases(
        &self,
        artist_bias: &mut HashMap<String, f32>,
        tag_bias: &mut HashMap<String, f32>,
        skipped_keys: &mut HashSet<String>,
    ) {
        let now = now_unix_secs();
        self.persisted.add_artist_biases(artist_bias, now);
        self.persisted.add_tag_biases(tag_bias, now);
        for (k, v) in &self.session.artists {
            *artist_bias.entry(k.clone()).or_insert(0.0) += *v;
        }
        for (k, v) in &self.session.tags {
            *tag_bias.entry(k.clone()).or_insert(0.0) += *v;
        }
        skipped_keys.extend(self.persisted.active_skipped_keys(now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_playback_outcome_thresholds() {
        assert_eq!(classify_playback_outcome(StopReason::Previous, 200_000), None);
        assert_eq!(
            classify_playback_outcome(StopReason::PlaylistSwitch, 200_000),
            None
        );
        assert_eq!(classify_playback_outcome(StopReason::None, 0), None);
        assert_eq!(
            classify_playback_outcome(StopReason::None, 180_000),
            Some(PlaybackOutcome::Completed)
        );
        assert_eq!(
            classify_playback_outcome(StopReason::Skipped { position_ms: 20_000 }, 200_000),
            Some(PlaybackOutcome::EarlySkip)
        );
        assert_eq!(
            classify_playback_outcome(StopReason::Skipped { position_ms: 2_000 }, 10_000),
            Some(PlaybackOutcome::Neutral)
        );
        assert_eq!(
            classify_playback_outcome(
                StopReason::Skipped {
                    position_ms: 100_000
                },
                200_000
            ),
            Some(PlaybackOutcome::Neutral)
        );
        assert_eq!(
            classify_playback_outcome(
                StopReason::Skipped {
                    position_ms: 150_000
                },
                200_000
            ),
            Some(PlaybackOutcome::Completed)
        );
    }

    #[test]
    fn test_played_history_persists_fifo_cap_and_per_playlist_isolation() {
        let root = std::env::temp_dir().join(format!("retro_test_phist_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pl_a = root.join("playlist_a");
        let pl_b = root.join("playlist_b");

        let mut hist_a = PlayedHistory::default();
        for i in 1..=4 {
            hist_a.record(
                PlayedHistoryEntry {
                    canonical_key: format!("artist|song {}", i),
                    recording_mbid: Some(format!("mbid-{}", i)),
                    artist: "Artist".to_string(),
                    played_at: 100 + i as u64,
                },
                3,
            );
        }
        hist_a
            .save(&pl_a.join("recommendations").join(PLAYED_HISTORY_FILE))
            .unwrap();

        let reloaded_a =
            PlayedHistory::load(&pl_a.join("recommendations").join(PLAYED_HISTORY_FILE));
        let keys_a: Vec<&str> = reloaded_a
            .entries
            .iter()
            .map(|e| e.canonical_key.as_str())
            .collect();
        assert_eq!(
            keys_a,
            vec!["artist|song 2", "artist|song 3", "artist|song 4"]
        );

        let reloaded_b =
            PlayedHistory::load(&pl_b.join("recommendations").join(PLAYED_HISTORY_FILE));
        assert!(reloaded_b.entries.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_playlist_feedback_seven_day_decay_and_fourteen_day_skip_cooldown() {
        let mut fb = PlaylistFeedback::default();
        let t0 = 1_000_000u64;
        fb.apply_streamed_outcome(
            PlaybackOutcome::EarlySkip,
            "artist|bad track",
            &["Some Artist".to_string()],
            &[("pop".to_string(), 1.0), ("dance".to_string(), 0.8)],
            t0,
        );

        let mut a_map = HashMap::new();
        fb.add_artist_biases(&mut a_map, t0);
        assert!((a_map["some artist"] - (-0.35)).abs() < 1e-4);

        let t_half = t0 + 7 * 86_400;
        let mut a_half = HashMap::new();
        fb.add_artist_biases(&mut a_half, t_half);
        assert!((a_half["some artist"] - (-0.175)).abs() < 1e-3);
        assert!(fb.active_skipped_keys(t_half).contains("artist|bad track"));

        let t_expired = t0 + 15 * 86_400;
        assert!(!fb.active_skipped_keys(t_expired).contains("artist|bad track"));

        fb.prune(t0 + 60 * 86_400);
        assert!(fb.artists.is_empty());
        assert!(fb.tags.is_empty());
    }

    #[test]
    fn test_session_feedback_local_skips_stay_ephemeral_while_streamed_skips_persist() {
        let root = std::env::temp_dir().join(format!("retro_test_fb_scope_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pl = root.join("study");

        let mut state = PlaylistFeedbackState::load_for_playlist(&pl, 500);
        state.apply_outcome(
            PlaybackOutcome::EarlySkip,
            "local|calm song",
            &["Calm Artist".to_string()],
            &[("acoustic".to_string(), 1.0)],
            false,
        );
        let mut artist_bias = HashMap::new();
        let mut tag_bias = HashMap::new();
        let mut skipped = HashSet::new();
        state.populate_biases(&mut artist_bias, &mut tag_bias, &mut skipped);
        assert!(artist_bias.get("calm artist").copied().unwrap_or(0.0) < 0.0);
        assert!(tag_bias.get("acoustic").copied().unwrap_or(0.0) < 0.0);
        assert!(!skipped.contains("local|calm song"));

        let reloaded = PlaylistFeedbackState::load_for_playlist(&pl, 500);
        let mut r_artist = HashMap::new();
        let mut r_tag = HashMap::new();
        let mut r_skip = HashSet::new();
        reloaded.populate_biases(&mut r_artist, &mut r_tag, &mut r_skip);
        assert!(r_artist.is_empty());
        assert!(r_tag.is_empty());

        state.apply_outcome(
            PlaybackOutcome::EarlySkip,
            "rec|pop song",
            &["Pop Star".to_string()],
            &[("pop".to_string(), 1.0)],
            true,
        );
        let reloaded2 = PlaylistFeedbackState::load_for_playlist(&pl, 500);
        let mut r2_artist = HashMap::new();
        let mut r2_tag = HashMap::new();
        let mut r2_skip = HashSet::new();
        reloaded2.populate_biases(&mut r2_artist, &mut r2_tag, &mut r2_skip);
        assert!(r2_artist.get("pop star").copied().unwrap_or(0.0) < 0.0);
        assert!(r2_tag.get("pop").copied().unwrap_or(0.0) < 0.0);
        assert!(r2_skip.contains("rec|pop song"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
