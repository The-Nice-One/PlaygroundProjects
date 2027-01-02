use std::collections::{HashMap, HashSet};

use super::recommend::deaccent_char;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagSourceLayer {
    Recording,
    ReleaseGroup,
    Artist,
}

impl TagSourceLayer {
    fn weight(self) -> f32 {
        match self {
            Self::Recording => 1.0,
            Self::ReleaseGroup => 0.50,
            Self::Artist => 0.35,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawTagEntry {
    pub tag: String,
    pub count: u32,
    pub is_genre: bool,
}

const NOISE_TAGS: &[&str] = &[
    "seen live",
    "favorite",
    "favorites",
    "favourite",
    "favourites",
    "my favorite",
    "my favorites",
    "loved",
    "awesome",
    "check out",
    "spotify",
    "youtube",
    "under 2000 listeners",
    "all",
    "music",
    "fixme",
    "todo",
];

fn canonical_alias(collapsed: &str, spaced: &str) -> Option<&'static str> {
    match collapsed {
        "lofi" => Some("lofi"),
        "synthpop" => Some("synthpop"),
        "electropop" => Some("electropop"),
        "dreampop" => Some("dreampop"),
        "hiphop" => Some("hiphop"),
        "triphop" => Some("triphop"),
        "postrock" => Some("postrock"),
        "postpunk" => Some("postpunk"),
        "numetal" => Some("numetal"),
        "rnb" | "rb" | "randb" => Some("rnb"),
        "dnb" | "drumandbass" | "drumnbass" => Some("dnb"),
        "kpop" => Some("kpop"),
        "jpop" => Some("jpop"),
        "jrock" => Some("jrock"),
        "altrock" | "alternativerock" => Some("alternative rock"),
        "indierock" => Some("indie rock"),
        "indiepop" => Some("indie pop"),
        "chillhop" => Some("chillhop"),
        "synthwave" => Some("synthwave"),
        "retrowave" => Some("retrowave"),
        "vaporwave" => Some("vaporwave"),
        _ => {
            if spaced == "drum and bass" || spaced == "drum & bass" {
                Some("dnb")
            } else {
                None
            }
        }
    }
}

pub fn normalize_tag(raw: &str) -> Option<String> {
    let folded: String = raw
        .trim()
        .chars()
        .map(|c| deaccent_char(c).to_ascii_lowercase())
        .collect();

    let mut spaced = String::with_capacity(folded.len());
    let mut prev_space = true;
    for ch in folded.chars() {
        if ch.is_ascii_alphanumeric() || ch == '&' {
            spaced.push(ch);
            prev_space = false;
        } else if (ch == '-' || ch == '_' || ch == '/' || ch.is_whitespace()) && !prev_space {
            spaced.push(' ');
            prev_space = true;
        }
    }
    let spaced = spaced.trim().to_string();
    if spaced.len() < 2 || NOISE_TAGS.contains(&spaced.as_str()) {
        return None;
    }

    let collapsed: String = spaced
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if collapsed.len() < 2 {
        return None;
    }

    if let Some(alias) = canonical_alias(&collapsed, &spaced) {
        return Some(alias.to_string());
    }

    Some(spaced)
}

pub fn normalize_tag_list(raw_tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_tags {
        if let Some(norm) = normalize_tag(raw)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

pub fn expand_tag_query_variants(raw: &str) -> Vec<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push_unique = |val: &str| {
        if !val.is_empty() && !out.iter().any(|existing| existing == val) {
            out.push(val.to_string());
        }
    };
    push_unique(&trimmed);

    if let Some(norm) = normalize_tag(&trimmed) {
        match norm.as_str() {
            "lofi" => {
                push_unique("lo-fi");
                push_unique("lofi");
            }
            "synthpop" => {
                push_unique("synth-pop");
                push_unique("synthpop");
            }
            "hiphop" => {
                push_unique("hip hop");
                push_unique("hip-hop");
            }
            "triphop" => {
                push_unique("trip hop");
                push_unique("trip-hop");
            }
            "dnb" => {
                push_unique("drum and bass");
                push_unique("drum & bass");
            }
            "rnb" => {
                push_unique("r&b");
                push_unique("rnb");
            }
            _ => push_unique(&norm),
        }
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TagProfile {
    weights: HashMap<String, f32>,
}

impl TagProfile {
    pub fn is_empty(&self) -> bool {
        self.weights.is_empty()
    }

    pub fn merge_layer(&mut self, entries: &[RawTagEntry], layer: TagSourceLayer) {
        let mut normalized: Vec<(String, f32)> = Vec::new();
        let mut max_raw = 0.0f32;
        for entry in entries {
            if entry.count == 0 {
                continue;
            }
            if let Some(tag) = normalize_tag(&entry.tag) {
                let genre_boost = if entry.is_genre { 1.15 } else { 1.0 };
                let raw_score = (entry.count as f32) * genre_boost;
                if raw_score > max_raw {
                    max_raw = raw_score;
                }
                normalized.push((tag, raw_score));
            }
        }
        if max_raw <= 0.0 {
            return;
        }
        let layer_weight = layer.weight();
        for (tag, raw_score) in normalized {
            let scaled = (raw_score / max_raw) * layer_weight;
            *self.weights.entry(tag).or_insert(0.0) += scaled;
        }
    }

    pub fn merge_profile(&mut self, other: &TagProfile, scale: f32) {
        if scale <= 0.0 {
            return;
        }
        for (tag, w) in &other.weights {
            *self.weights.entry(tag.clone()).or_insert(0.0) += w * scale;
        }
    }

    pub fn from_weighted_pairs(pairs: &[(String, f32)]) -> Self {
        let mut weights = HashMap::new();
        for (raw, w) in pairs {
            if *w <= 0.0 {
                continue;
            }
            if let Some(norm) = normalize_tag(raw) {
                *weights.entry(norm).or_insert(0.0) += *w;
            }
        }
        Self { weights }
    }

    pub fn from_raw_names(names: &[String], weight: f32) -> Self {
        let mut weights = HashMap::new();
        if weight <= 0.0 {
            return Self { weights };
        }
        for raw in names {
            if let Some(norm) = normalize_tag(raw) {
                weights.entry(norm).or_insert(weight);
            }
        }
        Self { weights }
    }

    pub fn to_sorted_pairs(&self) -> Vec<(String, f32)> {
        let mut pairs: Vec<(String, f32)> = self
            .weights
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        pairs.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        pairs
    }

    pub fn into_sorted_pairs(self) -> Vec<(String, f32)> {
        self.to_sorted_pairs()
    }

    pub fn cosine_similarity(&self, other: &TagProfile) -> f32 {
        if self.weights.is_empty() || other.weights.is_empty() {
            return 0.0;
        }
        let mut dot = 0.0f32;
        let mut norm_a = 0.0f32;
        let mut norm_b = 0.0f32;
        for (tag, wa) in &self.weights {
            norm_a += wa * wa;
            if let Some(wb) = other.weights.get(tag) {
                dot += wa * wb;
            }
        }
        for wb in other.weights.values() {
            norm_b += wb * wb;
        }
        let denom = norm_a.sqrt() * norm_b.sqrt();
        if denom <= 0.0 {
            0.0
        } else {
            (dot / denom).clamp(0.0, 1.0)
        }
    }

    pub fn matches_any(&self, normalized_targets: &[String]) -> bool {
        normalized_targets
            .iter()
            .any(|target| self.weights.contains_key(target))
    }

    pub fn matched_fraction(&self, normalized_targets: &[String]) -> f32 {
        if normalized_targets.is_empty() || self.weights.is_empty() {
            return 0.0;
        }
        let hits = normalized_targets
            .iter()
            .filter(|target| self.weights.contains_key(*target))
            .count();
        hits as f32 / normalized_targets.len() as f32
    }

    #[allow(dead_code)]
    pub fn top_tags(&self, n: usize) -> Vec<String> {
        self.to_sorted_pairs()
            .into_iter()
            .take(n)
            .map(|(tag, _)| tag)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_tag_canonicalizes_aliases_and_filters_noise() {
        assert_eq!(normalize_tag("Lo-Fi"), Some("lofi".to_string()));
        assert_eq!(normalize_tag("  lo fi  "), Some("lofi".to_string()));
        assert_eq!(normalize_tag("Synth-Pop"), Some("synthpop".to_string()));
        assert_eq!(normalize_tag("Hip Hop"), Some("hiphop".to_string()));
        assert_eq!(normalize_tag("trip-hop"), Some("triphop".to_string()));
        assert_eq!(normalize_tag("Drum & Bass"), Some("dnb".to_string()));
        assert_eq!(normalize_tag("R&B"), Some("rnb".to_string()));
        assert_eq!(normalize_tag("French House"), Some("french house".to_string()));
        assert_eq!(normalize_tag("Électronique"), Some("electronique".to_string()));

        assert_eq!(normalize_tag("seen live"), None);
        assert_eq!(normalize_tag("My Favorite"), None);
        assert_eq!(normalize_tag("under 2000 listeners"), None);
        assert_eq!(normalize_tag("a"), None);
        assert_eq!(normalize_tag("   "), None);
    }

    #[test]
    fn test_tag_profile_layer_normalization_and_similarity() {
        let mut rec_profile = TagProfile::default();
        rec_profile.merge_layer(
            &[RawTagEntry {
                tag: "Synthwave".to_string(),
                count: 4,
                is_genre: true,
            }],
            TagSourceLayer::Recording,
        );
        rec_profile.merge_layer(
            &[RawTagEntry {
                tag: "Electronic".to_string(),
                count: 200,
                is_genre: true,
            }],
            TagSourceLayer::Artist,
        );

        let top = rec_profile.top_tags(2);
        // Normalized recording tag (1.0 * 1.15 = 1.15) outweighs 200-vote artist tag (0.35 * 1.15)
        assert_eq!(top, vec!["synthwave".to_string(), "electronic".to_string()]);

        let target = TagProfile::from_raw_names(&["synthwave".to_string(), "retrowave".to_string()], 1.0);
        let unrelated = TagProfile::from_raw_names(&["death metal".to_string()], 1.0);
        assert!(rec_profile.cosine_similarity(&target) > 0.5);
        assert_eq!(rec_profile.cosine_similarity(&unrelated), 0.0);
    }

    #[test]
    fn test_expand_tag_query_variants() {
        let lofi_vars = expand_tag_query_variants("lo-fi");
        assert!(lofi_vars.contains(&"lo-fi".to_string()));
        assert!(lofi_vars.contains(&"lofi".to_string()));

        let house_vars = expand_tag_query_variants("French House");
        assert_eq!(house_vars, vec!["french house".to_string()]);
    }
}
