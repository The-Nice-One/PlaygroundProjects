use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use super::cache::normalize_cache_key;

pub const TRACK_METADATA_CACHE_FILE: &str = "track_metadata_cache.json";
const MAX_CACHE_ENTRIES: usize = 10_000;
const MAX_TAG_PAIRS_PER_TRACK: usize = 16;

static TRACK_CACHE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MetadataLookupStatus {
    EmbeddedTags,
    Resolved,
    NotFound,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct TrackFacts {
    #[serde(default)]
    pub recording_mbid: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub mood: Option<String>,
    #[serde(default)]
    pub tag_pairs: Vec<(String, f32)>,
    #[serde(default)]
    pub release_year: Option<u32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TrackFileState {
    pub track_key: String,
    #[serde(default)]
    pub file_mtime_secs: u64,
    #[serde(default)]
    pub last_checked_at: u64,
    pub status: MetadataLookupStatus,
    #[serde(default)]
    pub tags_embedded: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TrackMetadataCache {
    #[serde(default)]
    pub by_track_key: HashMap<String, TrackFacts>,
    #[serde(default)]
    pub by_path: HashMap<String, TrackFileState>,
}

pub fn file_mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl TrackMetadataCache {
    pub fn get_by_path(&self, path: &Path) -> Option<(&TrackFileState, Option<&TrackFacts>)> {
        let key = normalize_cache_key(path);
        let state = self.by_path.get(&key)?;
        let facts = self.by_track_key.get(&state.track_key);
        Some((state, facts))
    }

    pub fn get_facts_for_track(&self, track_key: &str) -> Option<&TrackFacts> {
        self.by_track_key.get(track_key)
    }

    pub fn should_skip_lookup(
        &self,
        path_key: &str,
        current_mtime_secs: u64,
        cooldown_hours: u64,
        now_secs: u64,
        wants_embed: bool,
    ) -> bool {
        let Some(state) = self.by_path.get(path_key) else {
            return false;
        };
        if state.file_mtime_secs != 0
            && current_mtime_secs != 0
            && state.file_mtime_secs != current_mtime_secs
        {
            return false;
        }
        if wants_embed
            && !state.tags_embedded
            && matches!(state.status, MetadataLookupStatus::Resolved)
            && self
                .by_track_key
                .get(&state.track_key)
                .map(|f| !f.tag_pairs.is_empty() || f.genre.is_some() || f.mood.is_some())
                .unwrap_or(false)
        {
            return false;
        }
        if state.status == MetadataLookupStatus::EmbeddedTags && (!wants_embed || state.tags_embedded)
        {
            return true;
        }
        if state.status == MetadataLookupStatus::Resolved && (!wants_embed || state.tags_embedded) {
            let has_tags = self
                .by_track_key
                .get(&state.track_key)
                .map(|f| !f.tag_pairs.is_empty())
                .unwrap_or(false);
            if has_tags {
                return true;
            }
        }
        if cooldown_hours == 0 {
            return false;
        }
        let cooldown_secs = cooldown_hours.saturating_mul(3600);
        now_secs.saturating_sub(state.last_checked_at) < cooldown_secs
    }

    pub fn upsert_track(
        &mut self,
        path_key: String,
        track_key: String,
        file_mtime_secs: u64,
        now_secs: u64,
        status: MetadataLookupStatus,
        tags_embedded: bool,
        mut facts: Option<TrackFacts>,
    ) {
        if let Some(ref mut f) = facts {
            f.tag_pairs.truncate(MAX_TAG_PAIRS_PER_TRACK);
            f.updated_at = now_secs;
            if !track_key.is_empty() {
                self.by_track_key.insert(track_key.clone(), f.clone());
            }
        }
        self.by_path.insert(
            path_key,
            TrackFileState {
                track_key,
                file_mtime_secs,
                last_checked_at: now_secs,
                status,
                tags_embedded,
            },
        );
    }

    pub fn prune_to_limit(&mut self, max_entries: usize) {
        if self.by_track_key.len() > max_entries {
            let mut entries: Vec<(String, u64)> = self
                .by_track_key
                .iter()
                .map(|(k, v)| (k.clone(), v.updated_at))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = self.by_track_key.len() - max_entries;
            for (k, _) in entries.into_iter().take(remove_count) {
                self.by_track_key.remove(&k);
            }
        }
        if self.by_path.len() > max_entries {
            let mut entries: Vec<(String, u64)> = self
                .by_path
                .iter()
                .map(|(k, v)| (k.clone(), v.last_checked_at))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = self.by_path.len() - max_entries;
            for (k, _) in entries.into_iter().take(remove_count) {
                self.by_path.remove(&k);
            }
        }
    }
}

pub fn load_track_metadata_cache(path: &Path) -> TrackMetadataCache {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(cache) = serde_json::from_str::<TrackMetadataCache>(&raw) {
            return cache;
        }
        log::warn!("Corrupt track metadata cache at {:?}; starting fresh", path);
    }
    TrackMetadataCache::default()
}

pub fn save_track_metadata_cache(
    path: &Path,
    cache: &mut TrackMetadataCache,
) -> anyhow::Result<()> {
    cache.prune_to_limit(MAX_CACHE_ENTRIES);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(cache)?;
    fs::write(&tmp_path, json)?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(path);
        fs::rename(&tmp_path, path).or_else(|_| {
            let res = fs::copy(&tmp_path, path);
            let _ = fs::remove_file(&tmp_path);
            res.map(|_| ()).map_err(|_| err)
        })?;
    }
    Ok(())
}

pub fn update_cache_locked<F, R>(path: &Path, f: F) -> anyhow::Result<R>
where
    F: FnOnce(&mut TrackMetadataCache) -> R,
{
    let _guard = TRACK_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = load_track_metadata_cache(path);
    let out = f(&mut cache);
    save_track_metadata_cache(path, &mut cache)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_track_cache_atomic_round_trip_and_cross_playlist_track_key_sharing() {
        let root =
            std::env::temp_dir().join(format!("retro_test_tcache_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_path = root.join(TRACK_METADATA_CACHE_FILE);

        let song_a = root.join("playlist_a").join("Kavinsky - Nightcall.mp3");
        let facts = TrackFacts {
            recording_mbid: Some("mbid-nightcall".to_string()),
            artists: vec!["Kavinsky".to_string()],
            genre: Some("Synthwave".to_string()),
            mood: Some("Dreamy".to_string()),
            tag_pairs: vec![("synthwave".to_string(), 1.0), ("dreamy".to_string(), 0.9)],
            release_year: Some(2010),
            duration_ms: Some(258_000),
            updated_at: 1_000,
        };

        update_cache_locked(&cache_path, |cache| {
            cache.upsert_track(
                super::super::cache::normalize_cache_key(&song_a),
                "kavinsky|nightcall".to_string(),
                1234,
                1_000,
                MetadataLookupStatus::Resolved,
                false,
                Some(facts.clone()),
            );
        })
        .unwrap();

        let reloaded = load_track_metadata_cache(&cache_path);
        let loaded_facts = reloaded.get_facts_for_track("kavinsky|nightcall").unwrap();
        assert_eq!(loaded_facts.recording_mbid.as_deref(), Some("mbid-nightcall"));
        assert_eq!(loaded_facts.genre.as_deref(), Some("Synthwave"));

        let (state, by_path_facts) = reloaded.get_by_path(&song_a).unwrap();
        assert_eq!(state.status, MetadataLookupStatus::Resolved);
        assert!(!state.tags_embedded);
        assert_eq!(by_path_facts.unwrap().mood.as_deref(), Some("Dreamy"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_track_cache_mtime_invalidation_and_option_c_plus_cooldown() {
        let mut cache = TrackMetadataCache::default();
        cache.upsert_track(
            "path/song.mp3".to_string(),
            "artist|song".to_string(),
            100,
            1_000,
            MetadataLookupStatus::Resolved,
            false,
            Some(TrackFacts {
                tag_pairs: vec![("rock".to_string(), 1.0)],
                ..Default::default()
            }),
        );

        assert!(cache.should_skip_lookup("path/song.mp3", 100, 24, 1_500, false));
        assert!(!cache.should_skip_lookup("path/song.mp3", 100, 24, 1_500, true));
        assert!(!cache.should_skip_lookup("path/song.mp3", 200, 24, 1_500, false));

        cache.upsert_track(
            "path/song.mp3".to_string(),
            "artist|song".to_string(),
            100,
            1_500,
            MetadataLookupStatus::EmbeddedTags,
            true,
            None,
        );
        assert!(cache.should_skip_lookup("path/song.mp3", 100, 24, 1_600, true));
    }

    #[test]
    fn test_track_cache_prunes_beyond_cap() {
        let mut cache = TrackMetadataCache::default();
        for i in 0..5 {
            cache.upsert_track(
                format!("p/{}", i),
                format!("k|{}", i),
                1,
                100 + i as u64,
                MetadataLookupStatus::NotFound,
                false,
                Some(TrackFacts {
                    updated_at: 100 + i as u64,
                    ..Default::default()
                }),
            );
        }
        cache.prune_to_limit(2);
        assert_eq!(cache.by_track_key.len(), 2);
        assert_eq!(cache.by_path.len(), 2);
        assert!(cache.by_track_key.contains_key("k|3"));
        assert!(cache.by_track_key.contains_key("k|4"));
    }

    #[test]
    fn test_update_cache_locked_serializes_concurrent_updates() {
        let root =
            std::env::temp_dir().join(format!("retro_test_tcache_lock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_path = root.join(TRACK_METADATA_CACHE_FILE);

        let p1 = cache_path.clone();
        let p2 = cache_path.clone();
        let h1 = std::thread::spawn(move || {
            for i in 0..10 {
                update_cache_locked(&p1, |c| {
                    c.upsert_track(
                        format!("t1/{}", i),
                        format!("k1|{}", i),
                        1,
                        10,
                        MetadataLookupStatus::NotFound,
                        false,
                        None,
                    );
                })
                .unwrap();
            }
        });
        let h2 = std::thread::spawn(move || {
            for i in 0..10 {
                update_cache_locked(&p2, |c| {
                    c.upsert_track(
                        format!("t2/{}", i),
                        format!("k2|{}", i),
                        1,
                        10,
                        MetadataLookupStatus::NotFound,
                        false,
                        None,
                    );
                })
                .unwrap();
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();

        let final_cache = load_track_metadata_cache(&cache_path);
        assert_eq!(final_cache.by_path.len(), 20);
        let _ = std::fs::remove_dir_all(&root);
    }
}
