use serde::{Deserialize, Serialize};
use std::path::Path;

use super::tags::normalize_tag_list;

pub const GUIDELINES_FILE_NAME: &str = "guidelines.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuidelineStrictness {
    #[default]
    StrictRestrictions,
    Prefer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct PopularityRange {
    #[serde(default)]
    pub min: u8,
    #[serde(default = "default_popularity_max")]
    pub max: u8,
}

fn default_popularity_max() -> u8 {
    100
}

fn default_true() -> bool {
    true
}

impl PopularityRange {
    pub fn normalized(self) -> Self {
        let min = self.min.min(100);
        let max = self.max.min(100).max(min);
        Self { min, max }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct PlaylistGuidelines {
    pub seed_artists: Vec<String>,
    pub allow_artists: Vec<String>,
    pub block_artists: Vec<String>,
    pub only_library_artists: bool,
    pub prefer_genres: Vec<String>,
    pub prefer_moods: Vec<String>,
    pub allow_genres: Vec<String>,
    pub block_genres: Vec<String>,
    pub strictness: GuidelineStrictness,
    pub discovery_mode: Option<String>,
    pub popularity: Option<PopularityRange>,
    #[serde(default = "default_true")]
    pub allow_seed_artists_in_recs: bool,
}

impl Default for PlaylistGuidelines {
    fn default() -> Self {
        Self {
            seed_artists: Vec::new(),
            allow_artists: Vec::new(),
            block_artists: Vec::new(),
            only_library_artists: false,
            prefer_genres: Vec::new(),
            prefer_moods: Vec::new(),
            allow_genres: Vec::new(),
            block_genres: Vec::new(),
            strictness: GuidelineStrictness::StrictRestrictions,
            discovery_mode: None,
            popularity: None,
            allow_seed_artists_in_recs: true,
        }
    }
}

impl PlaylistGuidelines {
    pub fn validated_discovery_mode(&self) -> Option<&'static str> {
        let raw = self.discovery_mode.as_deref()?.trim();
        if raw.eq_ignore_ascii_case("easy") {
            Some("easy")
        } else if raw.eq_ignore_ascii_case("medium") {
            Some("medium")
        } else if raw.eq_ignore_ascii_case("hard") {
            Some("hard")
        } else {
            if !raw.is_empty() {
                log::warn!(
                    "Invalid discovery_mode '{}' in guidelines.json; using global default",
                    raw
                );
            }
            None
        }
    }

    pub fn popularity_bounds(&self) -> (u8, u8) {
        match self.popularity {
            Some(range) => {
                let norm = range.normalized();
                (norm.min, norm.max)
            }
            None => (0, 100),
        }
    }

    pub fn normalized_allow_genres(&self) -> Vec<String> {
        normalize_tag_list(&self.allow_genres)
    }

    pub fn normalized_block_genres(&self) -> Vec<String> {
        normalize_tag_list(&self.block_genres)
    }

    pub fn normalized_prefer_tags(&self) -> Vec<String> {
        let mut raw = Vec::with_capacity(self.prefer_genres.len() + self.prefer_moods.len());
        raw.extend(self.prefer_genres.iter().cloned());
        raw.extend(self.prefer_moods.iter().cloned());
        normalize_tag_list(&raw)
    }

    /// Raw lowercase tag strings (prioritizing `allow_genres`, then `prefer_genres`/`prefer_moods`)
    /// used when querying ListenBrainz's literal tag-radio endpoint.
    pub fn raw_seed_tags(&self) -> Vec<String> {
        let mut out = Vec::new();
        for s in self
            .allow_genres
            .iter()
            .chain(self.prefer_genres.iter())
            .chain(self.prefer_moods.iter())
        {
            let cleaned = s.trim().to_ascii_lowercase();
            if !cleaned.is_empty() && !out.iter().any(|existing| existing == &cleaned) {
                out.push(cleaned);
            }
        }
        out
    }

    pub fn is_artist_restricted(&self) -> bool {
        !self.allow_artists.is_empty() || self.only_library_artists
    }

    pub fn has_seeds(&self) -> bool {
        !self.seed_artists.is_empty()
            || !self.allow_artists.is_empty()
            || !self.allow_genres.is_empty()
            || !self.prefer_genres.is_empty()
            || !self.prefer_moods.is_empty()
    }

    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.allow_artists.is_empty() {
            parts.push(format!("allow_artists={}", self.allow_artists.join("/")));
        } else if self.only_library_artists {
            parts.push("only_library_artists=true".to_string());
        }
        if !self.allow_genres.is_empty() {
            parts.push(format!("allow_genres={}", self.allow_genres.join("/")));
        }
        if !self.prefer_genres.is_empty() || !self.prefer_moods.is_empty() {
            parts.push(format!(
                "prefer={}",
                self.prefer_genres
                    .iter()
                    .chain(self.prefer_moods.iter())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("/")
            ));
        }
        if !self.block_artists.is_empty() {
            parts.push(format!("blocked_artists={}", self.block_artists.len()));
        }
        if !self.block_genres.is_empty() {
            parts.push(format!("blocked_genres={}", self.block_genres.len()));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(", "))
        }
    }
}

#[derive(Clone, Debug)]
pub struct GuidelinesLoadResult {
    pub guidelines: PlaylistGuidelines,
    pub exists: bool,
    pub error: Option<String>,
}

pub fn load_playlist_guidelines(playlist_dir: &Path) -> GuidelinesLoadResult {
    let path = playlist_dir.join(GUIDELINES_FILE_NAME);
    if !path.exists() {
        return GuidelinesLoadResult {
            guidelines: PlaylistGuidelines::default(),
            exists: false,
            error: None,
        };
    }

    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            return GuidelinesLoadResult {
                guidelines: PlaylistGuidelines::default(),
                exists: true,
                error: Some(format!("Failed reading {}: {}", GUIDELINES_FILE_NAME, e)),
            };
        }
    };

    match serde_json::from_str::<PlaylistGuidelines>(&raw) {
        Ok(mut guidelines) => {
            let _ = guidelines.validated_discovery_mode();
            if let Some(pop) = guidelines.popularity {
                guidelines.popularity = Some(pop.normalized());
            }
            GuidelinesLoadResult {
                guidelines,
                exists: true,
                error: None,
            }
        }
        Err(e) => GuidelinesLoadResult {
            guidelines: PlaylistGuidelines::default(),
            exists: true,
            error: Some(format!("Invalid {}: {}", GUIDELINES_FILE_NAME, e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_missing_and_malformed_guidelines_fallback_gracefully() {
        let root = std::env::temp_dir().join(format!("retro_test_guide_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let missing = load_playlist_guidelines(&root);
        assert!(!missing.exists);
        assert!(missing.error.is_none());
        assert_eq!(missing.guidelines, PlaylistGuidelines::default());
        assert!(missing.guidelines.allow_seed_artists_in_recs);

        std::fs::write(root.join(GUIDELINES_FILE_NAME), "{ not valid json").unwrap();
        let bad = load_playlist_guidelines(&root);
        assert!(bad.exists);
        assert!(bad.error.is_some());
        assert_eq!(bad.guidelines, PlaylistGuidelines::default());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_guidelines_parsing_validation_and_helpers() {
        let root = std::env::temp_dir().join(format!("retro_test_guide_valid_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let json = r#"{
            "allow_artists": ["Jamie Duffy"],
            "prefer_genres": ["Neo-Classical", "Lo-Fi"],
            "prefer_moods": ["melancholic"],
            "allow_genres": ["Piano"],
            "block_genres": ["Metal"],
            "strictness": "prefer",
            "discovery_mode": "HARD",
            "popularity": { "min": 90, "max": 120 },
            "allow_seed_artists_in_recs": false
        }"#;
        std::fs::write(root.join(GUIDELINES_FILE_NAME), json).unwrap();

        let loaded = load_playlist_guidelines(&root);
        assert!(loaded.exists);
        assert!(loaded.error.is_none());
        let g = loaded.guidelines;
        assert!(g.is_artist_restricted());
        assert!(g.has_seeds());
        assert_eq!(g.strictness, GuidelineStrictness::Prefer);
        assert_eq!(g.validated_discovery_mode(), Some("hard"));
        assert_eq!(g.popularity_bounds(), (90, 100));
        assert_eq!(g.normalized_allow_genres(), vec!["piano".to_string()]);
        assert_eq!(g.normalized_block_genres(), vec!["metal".to_string()]);
        assert!(g.normalized_prefer_tags().contains(&"lofi".to_string()));
        assert!(!g.allow_seed_artists_in_recs);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_invalid_discovery_mode_ignored_and_cold_start_seeds() {
        let g = PlaylistGuidelines {
            discovery_mode: Some("extreme".to_string()),
            prefer_genres: vec!["synthwave".to_string()],
            ..Default::default()
        };
        assert_eq!(g.validated_discovery_mode(), None);
        assert!(g.has_seeds());
        assert!(!PlaylistGuidelines::default().has_seeds());
    }
}
