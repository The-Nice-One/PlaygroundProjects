use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const CACHE_FILE_NAME: &str = ".download_cache.json";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DownloadCacheEntry {
    pub filename: String,
    pub downloaded_at: u64,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct DownloadCache {
    pub entries: Vec<DownloadCacheEntry>,
}

impl DownloadCache {
    pub fn load(recommendations_dir: &Path) -> Self {
        let cache_path = recommendations_dir.join(CACHE_FILE_NAME);
        if let Ok(data) = fs::read_to_string(&cache_path) {
            if let Ok(cache) = serde_json::from_str::<DownloadCache>(&data) {
                return cache;
            }
        }
        Self::default()
    }

    pub fn save(&self, recommendations_dir: &Path) -> anyhow::Result<()> {
        let cache_path = recommendations_dir.join(CACHE_FILE_NAME);
        let json = serde_json::to_string_pretty(self)?;
        fs::write(cache_path, json)?;
        Ok(())
    }

    pub fn reconcile(&mut self, recommendations_dir: &Path) {
        let mut on_disk_files: Vec<String> = Vec::new();
        if let Ok(read_dir) = fs::read_dir(recommendations_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.is_file()
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && !name.starts_with('.')
                    && crate::player::is_allowed_audio_file(name)
                {
                    on_disk_files.push(name.to_string());
                }
            }
        }

        let on_disk_set: HashSet<_> = on_disk_files.iter().cloned().collect();
        self.entries.retain(|e| on_disk_set.contains(&e.filename));

        let tracked_set: HashSet<_> = self.entries.iter().map(|e| e.filename.clone()).collect();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        for filename in on_disk_files {
            if !tracked_set.contains(&filename) {
                self.entries.push(DownloadCacheEntry {
                    filename,
                    downloaded_at: now,
                });
            }
        }
    }
}

pub fn record_download(recommendations_dir: &Path, filename: &str) -> anyhow::Result<()> {
    if !recommendations_dir.exists() {
        let _ = fs::create_dir_all(recommendations_dir);
    }
    let mut cache = DownloadCache::load(recommendations_dir);
    cache.reconcile(recommendations_dir);
    cache.entries.retain(|e| e.filename != filename);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    cache.entries.push(DownloadCacheEntry {
        filename: filename.to_string(),
        downloaded_at: now,
    });
    cache.save(recommendations_dir)?;
    Ok(())
}

pub fn prune_cache(
    playlist_dir: &Path,
    limit: usize,
    active_paths: &[&str],
) -> anyhow::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let recommendations_dir = playlist_dir.join("recommendations");
    let lyrics_dir = playlist_dir.join("lyrics");

    if !recommendations_dir.exists() {
        return Ok(Vec::new());
    }

    let mut cache = DownloadCache::load(&recommendations_dir);
    cache.reconcile(&recommendations_dir);

    let mut pruned = Vec::new();
    let mut i = 0;
    while cache.entries.len() > limit && i < cache.entries.len() {
        let entry = &cache.entries[i];
        let audio_path = recommendations_dir.join(&entry.filename);
        let audio_path_str = audio_path.to_string_lossy();

        if active_paths.iter().any(|p| *p == audio_path_str) {
            i += 1;
            continue;
        }

        let filename = entry.filename.clone();
        if audio_path.exists() {
            let _ = fs::remove_file(&audio_path);
        }

        let stem = Path::new(&filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&filename);
        let lrc_path = lyrics_dir.join(format!("{}.lrc", stem));
        if lrc_path.exists() {
            let _ = fs::remove_file(&lrc_path);
        }

        pruned.push(filename);
        cache.entries.remove(i);
    }

    let _ = cache.save(&recommendations_dir);
    Ok(pruned)
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackfillStatus {
    NotFound,
    Plain,
    Sentence,
    AiFromPlain,
    AiFromSentence,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct BackfillCacheEntry {
    pub last_checked_at: u64,
    pub status: BackfillStatus,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct LyricsBackfillCache {
    #[serde(default)]
    pub entries: HashMap<String, BackfillCacheEntry>,
}

pub fn normalize_cache_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

impl LyricsBackfillCache {
    pub fn load(cache_path: &Path) -> Self {
        if let Ok(data) = fs::read_to_string(cache_path) {
            if let Ok(cache) = serde_json::from_str::<LyricsBackfillCache>(&data) {
                return cache;
            }
            log::warn!("Corrupt lyrics backfill cache at {:?}; resetting", cache_path);
        }
        Self::default()
    }

    pub fn save(&self, cache_path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(cache_path, json)?;
        Ok(())
    }

    pub fn should_skip(&self, path_key: &str, cooldown_hours: u64, now_secs: u64) -> bool {
        if cooldown_hours == 0 {
            return false;
        }
        let Some(entry) = self.entries.get(path_key) else {
            return false;
        };
        let cooldown_secs = cooldown_hours.saturating_mul(3600);
        now_secs.saturating_sub(entry.last_checked_at) < cooldown_secs
    }

    pub fn record(&mut self, path_key: String, status: BackfillStatus, now_secs: u64) {
        self.entries.insert(
            path_key,
            BackfillCacheEntry {
                last_checked_at: now_secs,
                status,
            },
        );
    }

    pub fn clear(&mut self, path_key: &str) {
        self.entries.remove(path_key);
    }

    pub fn prune_missing(&mut self) {
        self.entries.retain(|path_str, _| Path::new(path_str).exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reconcile_and_record() {
        let temp_root = std::env::temp_dir().join(format!("retro_test_reconcile_{}", std::process::id()));
        let rec_dir = temp_root.join("recommendations");
        let _ = fs::create_dir_all(&rec_dir);

        // Pre-create untracked file
        fs::write(rec_dir.join("existing.mp3"), b"mp3").unwrap();

        // Record a new download
        record_download(&rec_dir, "new_song.mp3").unwrap();
        fs::write(rec_dir.join("new_song.mp3"), b"mp3").unwrap();

        let cache = DownloadCache::load(&rec_dir);
        let filenames: Vec<_> = cache.entries.iter().map(|e| e.filename.as_str()).collect();
        assert!(filenames.contains(&"existing.mp3"));
        assert!(filenames.contains(&"new_song.mp3"));

        // If existing.mp3 is deleted externally, reconcile removes it
        fs::remove_file(rec_dir.join("existing.mp3")).unwrap();
        let mut cache2 = DownloadCache::load(&rec_dir);
        cache2.reconcile(&rec_dir);
        let filenames2: Vec<_> = cache2.entries.iter().map(|e| e.filename.as_str()).collect();
        assert!(!filenames2.contains(&"existing.mp3"));
        assert!(filenames2.contains(&"new_song.mp3"));

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_prune_fifo_and_lyrics() {
        let temp_root = std::env::temp_dir().join(format!("retro_test_prune_fifo_{}", std::process::id()));
        let rec_dir = temp_root.join("recommendations");
        let lyrics_dir = temp_root.join("lyrics");
        let _ = fs::create_dir_all(&rec_dir);
        let _ = fs::create_dir_all(&lyrics_dir);

        for i in 1..=4 {
            let song_name = format!("track_{}.mp3", i);
            let lyrics_name = format!("track_{}.lrc", i);
            fs::write(rec_dir.join(&song_name), b"audio").unwrap();
            fs::write(lyrics_dir.join(&lyrics_name), b"lyrics").unwrap();
            record_download(&rec_dir, &song_name).unwrap();
        }

        // Limit is 2. Tracks 1 and 2 should be pruned along with their lyrics
        let pruned = prune_cache(&temp_root, 2, &[]).unwrap();
        assert_eq!(pruned, vec!["track_1.mp3", "track_2.mp3"]);

        assert!(!rec_dir.join("track_1.mp3").exists());
        assert!(!lyrics_dir.join("track_1.lrc").exists());
        assert!(!rec_dir.join("track_2.mp3").exists());
        assert!(!lyrics_dir.join("track_2.lrc").exists());
        assert!(rec_dir.join("track_3.mp3").exists());
        assert!(lyrics_dir.join("track_3.lrc").exists());
        assert!(rec_dir.join("track_4.mp3").exists());
        assert!(lyrics_dir.join("track_4.lrc").exists());

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_prune_skips_active_songs() {
        let temp_root = std::env::temp_dir().join(format!("retro_test_prune_active_{}", std::process::id()));
        let rec_dir = temp_root.join("recommendations");
        let _ = fs::create_dir_all(&rec_dir);

        for i in 1..=3 {
            let song_name = format!("song_{}.mp3", i);
            fs::write(rec_dir.join(&song_name), b"audio").unwrap();
            record_download(&rec_dir, &song_name).unwrap();
        }

        // song_1 is active in player.songs! Limit is 2.
        let active_path = rec_dir.join("song_1.mp3").to_string_lossy().to_string();
        let pruned = prune_cache(&temp_root, 2, &[&active_path]).unwrap();

        // song_1 was skipped; song_2 was pruned instead!
        assert_eq!(pruned, vec!["song_2.mp3"]);
        assert!(rec_dir.join("song_1.mp3").exists());
        assert!(!rec_dir.join("song_2.mp3").exists());
        assert!(rec_dir.join("song_3.mp3").exists());

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_prune_limit_zero_disabled() {
        let temp_root = std::env::temp_dir().join(format!("retro_test_prune_zero_{}", std::process::id()));
        let rec_dir = temp_root.join("recommendations");
        let _ = fs::create_dir_all(&rec_dir);

        for i in 1..=5 {
            let song_name = format!("song_{}.mp3", i);
            fs::write(rec_dir.join(&song_name), b"audio").unwrap();
            record_download(&rec_dir, &song_name).unwrap();
        }

        let pruned = prune_cache(&temp_root, 0, &[]).unwrap();
        assert!(pruned.is_empty());
        assert!(rec_dir.join("song_1.mp3").exists());
        assert!(rec_dir.join("song_5.mp3").exists());

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_lyrics_backfill_cache_cooldown_and_clear() {
        let mut cache = LyricsBackfillCache::default();
        let key = "C:/Music/Test - Song.mp3".to_string();

        assert!(!cache.should_skip(&key, 24, 1_000_000));

        cache.record(key.clone(), BackfillStatus::NotFound, 1_000_000);
        assert!(cache.should_skip(&key, 24, 1_000_000 + 3600));
        assert!(!cache.should_skip(&key, 24, 1_000_000 + 24 * 3600));
        assert!(!cache.should_skip(&key, 0, 1_000_001));

        cache.record(key.clone(), BackfillStatus::Sentence, 1_100_000);
        assert_eq!(cache.entries.get(&key).unwrap().status, BackfillStatus::Sentence);

        cache.clear(&key);
        assert!(!cache.should_skip(&key, 24, 1_100_001));
    }

    #[test]
    fn test_lyrics_backfill_cache_prune_missing_and_corrupt_recovery() {
        let temp_root =
            std::env::temp_dir().join(format!("retro_test_backfill_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_root);
        fs::create_dir_all(&temp_root).unwrap();

        let cache_path = temp_root.join("lyrics_backfill_cache.json");
        fs::write(&cache_path, b"{not valid json").unwrap();
        let recovered = LyricsBackfillCache::load(&cache_path);
        assert!(recovered.entries.is_empty());

        let existing = temp_root.join("exists.mp3");
        let missing = temp_root.join("deleted.mp3");
        fs::write(&existing, b"audio").unwrap();

        let mut cache = LyricsBackfillCache::default();
        let k_existing = normalize_cache_key(&existing);
        let k_missing = normalize_cache_key(&missing);
        cache.record(k_existing.clone(), BackfillStatus::Plain, 500);
        cache.record(k_missing.clone(), BackfillStatus::NotFound, 500);
        cache.prune_missing();
        assert!(cache.entries.contains_key(&k_existing));
        assert!(!cache.entries.contains_key(&k_missing));

        cache.save(&cache_path).unwrap();
        let reloaded = LyricsBackfillCache::load(&cache_path);
        assert_eq!(reloaded.entries.len(), 1);
        assert_eq!(reloaded.entries.get(&k_existing).unwrap().status, BackfillStatus::Plain);

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_backfill_ai_status_serde_roundtrip() {
        let mut cache = LyricsBackfillCache::default();
        cache.record("a.mp3".into(), BackfillStatus::AiFromPlain, 100);
        cache.record("b.mp3".into(), BackfillStatus::AiFromSentence, 200);
        let raw = serde_json::to_string(&cache).unwrap();
        assert!(raw.contains("ai_from_plain"));
        assert!(raw.contains("ai_from_sentence"));
        let decoded: LyricsBackfillCache = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded.entries["a.mp3"].status, BackfillStatus::AiFromPlain);
        assert_eq!(decoded.entries["b.mp3"].status, BackfillStatus::AiFromSentence);
    }

    #[test]
    fn test_reconcile_and_prune_tracks_mp4_and_lrc() {
        let temp_root =
            std::env::temp_dir().join(format!("retro_test_prune_mp4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_root);
        let rec_dir = temp_root.join("recommendations");
        let lyrics_dir = temp_root.join("lyrics");
        fs::create_dir_all(&rec_dir).unwrap();
        fs::create_dir_all(&lyrics_dir).unwrap();

        fs::write(rec_dir.join(".hidden.mp4"), b"hidden").unwrap();
        for i in 1..=3 {
            let media_name = format!("video_{}.mp4", i);
            let lyrics_name = format!("video_{}.lrc", i);
            fs::write(rec_dir.join(&media_name), b"mp4").unwrap();
            fs::write(lyrics_dir.join(&lyrics_name), b"lrc").unwrap();
            record_download(&rec_dir, &media_name).unwrap();
        }

        let cache = DownloadCache::load(&rec_dir);
        assert!(cache.entries.iter().all(|e| !e.filename.starts_with('.')));
        assert!(cache.entries.iter().any(|e| e.filename == "video_1.mp4"));

        let pruned = prune_cache(&temp_root, 1, &[]).unwrap();
        assert_eq!(pruned, vec!["video_1.mp4", "video_2.mp4"]);
        assert!(!rec_dir.join("video_1.mp4").exists());
        assert!(!lyrics_dir.join("video_1.lrc").exists());
        assert!(!rec_dir.join("video_2.mp4").exists());
        assert!(!lyrics_dir.join("video_2.lrc").exists());
        assert!(rec_dir.join("video_3.mp4").exists());
        assert!(lyrics_dir.join("video_3.lrc").exists());

        let _ = fs::remove_dir_all(&temp_root);
    }
}
