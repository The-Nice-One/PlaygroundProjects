use rand::Rng;
use std::collections::{HashMap, HashSet};

use super::guidelines::{GuidelineStrictness, PlaylistGuidelines};
use super::recommend::{RecommendedTrack, artists_match, deaccent_char, normalize_artist_name};
use super::tags::TagProfile;

pub fn canonical_track_key(artists: &[String], title: &str) -> String {
    let norm_artists: Vec<String> = artists
        .iter()
        .map(|a| normalize_artist_name(a))
        .filter(|a| !a.is_empty())
        .collect();
    let norm_title: String = title
        .chars()
        .map(|c| deaccent_char(c).to_ascii_lowercase())
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{}|{}", norm_artists.join(","), norm_title)
}

#[derive(Clone, Debug, Default)]
pub struct ScoringContext {
    pub playlist_profile: TagProfile,
    pub current_track_profile: Option<TagProfile>,
    pub current_artists: Vec<String>,
    pub lookahead_artists: Vec<String>,
    pub recent_artists: Vec<String>,
    pub seed_artists: Vec<String>,
    pub guidelines: PlaylistGuidelines,
    pub artist_feedback_bias: HashMap<String, f32>,
    pub tag_feedback_bias: HashMap<String, f32>,
    pub skipped_track_keys: HashSet<String>,
}

pub fn is_track_allowed(
    track: &RecommendedTrack,
    guidelines: &PlaylistGuidelines,
    library_artists: &[String],
) -> bool {
    if track
        .artists
        .iter()
        .any(|a| guidelines.block_artists.iter().any(|b| artists_match(a, b)))
    {
        return false;
    }

    if !guidelines.allow_artists.is_empty() {
        if !track
            .artists
            .iter()
            .any(|a| guidelines.allow_artists.iter().any(|al| artists_match(a, al)))
        {
            return false;
        }
    } else if guidelines.only_library_artists {
        let allowed_pool = library_artists.iter().chain(guidelines.seed_artists.iter());
        let matches_lib = track
            .artists
            .iter()
            .any(|a| allowed_pool.clone().any(|known| artists_match(a, known)));
        if !matches_lib {
            return false;
        }
    } else if !guidelines.allow_seed_artists_in_recs {
        let seed_pool = library_artists.iter().chain(guidelines.seed_artists.iter());
        let matches_seed = track
            .artists
            .iter()
            .any(|a| seed_pool.clone().any(|known| artists_match(a, known)));
        if matches_seed {
            return false;
        }
    }

    let profile = TagProfile::from_weighted_pairs(&track.tags);
    let block_genres = guidelines.normalized_block_genres();
    if !block_genres.is_empty() && profile.matches_any(&block_genres) {
        return false;
    }

    let allow_genres = guidelines.normalized_allow_genres();
    if !allow_genres.is_empty()
        && guidelines.strictness == GuidelineStrictness::StrictRestrictions
        && !profile.matches_any(&allow_genres)
    {
        return false;
    }

    true
}

pub fn score_candidate(track: &RecommendedTrack, ctx: &ScoringContext) -> f32 {
    let cand_profile = TagProfile::from_weighted_pairs(&track.tags);
    let prefer_tags = ctx.guidelines.normalized_prefer_tags();
    let allow_genres = ctx.guidelines.normalized_allow_genres();

    let mut playlist_fit = cand_profile.cosine_similarity(&ctx.playlist_profile);
    if !prefer_tags.is_empty() {
        playlist_fit = (playlist_fit + 0.15 * cand_profile.matched_fraction(&prefer_tags)).min(1.0);
    }

    let popularity_conf =
        ((track.listen_count.unwrap_or(0) as f32 + 1.0).log10() / 6.0).clamp(0.0, 1.0);
    let seed_rank = ctx
        .seed_artists
        .iter()
        .position(|s| artists_match(s, &track.source_artist));
    let seed_affinity = match seed_rank {
        Some(0) => 1.0,
        Some(1) => 0.85,
        Some(2) => 0.70,
        Some(_) => 0.60,
        None => 0.50,
    };

    let mut score = if let Some(cur) = ctx.current_track_profile.as_ref().filter(|p| !p.is_empty())
    {
        let mut transition_fit = cand_profile.cosine_similarity(cur);
        if track
            .artists
            .iter()
            .any(|a| ctx.current_artists.iter().any(|c| artists_match(a, c)))
            || ctx
                .current_artists
                .iter()
                .any(|c| artists_match(c, &track.source_artist))
        {
            transition_fit = (transition_fit + 0.10).min(1.0);
        }
        0.45 * transition_fit + 0.35 * playlist_fit + 0.10 * popularity_conf + 0.10 * seed_affinity
    } else {
        0.65 * playlist_fit + 0.15 * popularity_conf + 0.20 * seed_affinity
    };

    if !allow_genres.is_empty()
        && ctx.guidelines.strictness == GuidelineStrictness::Prefer
        && !cand_profile.matches_any(&allow_genres)
    {
        score *= 0.10;
    }

    let single_or_duo_artist =
        (!ctx.guidelines.allow_artists.is_empty() && ctx.guidelines.allow_artists.len() <= 2)
            || ctx.guidelines.only_library_artists;
    if !single_or_duo_artist {
        let in_lookahead = track.artists.iter().any(|a| {
            ctx.lookahead_artists
                .iter()
                .any(|la| artists_match(a, la))
        });
        let in_recent = track
            .artists
            .iter()
            .any(|a| ctx.recent_artists.iter().any(|ra| artists_match(a, ra)));
        if in_lookahead {
            score *= 0.15;
        } else if in_recent {
            score *= 0.35;
        }
    }

    let artist_bias = if ctx.artist_feedback_bias.is_empty() {
        0.0
    } else {
        let mut min_neg: Option<f32> = None;
        let mut max_pos: Option<f32> = None;
        for a in &track.artists {
            let norm = normalize_artist_name(a);
            if let Some(&b) = ctx.artist_feedback_bias.get(&norm) {
                if b < 0.0 {
                    min_neg = Some(min_neg.map_or(b, |m| m.min(b)));
                } else {
                    max_pos = Some(max_pos.map_or(b, |m| m.max(b)));
                }
            }
        }
        min_neg.or(max_pos).unwrap_or(0.0)
    };
    let artist_mult = (1.0 + artist_bias).clamp(0.25, 1.35);

    let tag_bias = if ctx.tag_feedback_bias.is_empty() {
        0.0
    } else {
        let mut weighted_sum = 0.0f32;
        let mut weight_total = 0.0f32;
        for (tag, w) in cand_profile.to_sorted_pairs() {
            if let Some(&b) = ctx.tag_feedback_bias.get(&tag) {
                weighted_sum += b * w;
                weight_total += w;
            }
        }
        if weight_total > 0.0 {
            weighted_sum / weight_total
        } else {
            0.0
        }
    };
    let tag_mult = (1.0 + tag_bias).clamp(0.35, 1.35);
    score *= artist_mult * tag_mult;

    score.max(0.0001)
}

pub fn select_weighted_top_k(candidates: &[(usize, f32)], k: usize) -> Option<usize> {
    if candidates.is_empty() || k == 0 {
        return None;
    }
    let mut ranked = candidates.to_vec();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(k);

    let max_score = ranked[0].1.max(0.0001);
    let weights: Vec<f64> = ranked
        .iter()
        .map(|(_, s)| ((*s / max_score) as f64).powi(2).max(0.0001))
        .collect();
    let total: f64 = weights.iter().sum();
    let mut pick = rand::rng().random_range(0.0..total);
    for ((idx, _), w) in ranked.iter().zip(weights.iter()) {
        if pick < *w {
            return Some(*idx);
        }
        pick -= *w;
    }
    Some(ranked[0].0)
}

pub fn rank_candidates_for_ui(
    pool: &[RecommendedTrack],
    ctx: &ScoringContext,
    library_artists: &[String],
    limit: usize,
) -> Vec<RecommendedTrack> {
    let mut eligible: Vec<(usize, f32)> = pool
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            is_track_allowed(t, &ctx.guidelines, library_artists)
                && !ctx
                    .skipped_track_keys
                    .contains(&canonical_track_key(&t.artists, &t.title))
        })
        .map(|(i, t)| (i, score_candidate(t, ctx)))
        .collect();

    let mut out = Vec::with_capacity(limit.min(eligible.len()));
    while out.len() < limit && !eligible.is_empty() {
        let Some(chosen_orig_idx) = select_weighted_top_k(&eligible, 8) else {
            break;
        };
        if let Some(pos) = eligible
            .iter()
            .position(|(idx, _)| *idx == chosen_orig_idx)
        {
            eligible.swap_remove(pos);
            out.push(pool[chosen_orig_idx].clone());
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track_with_tags(artist: &str, title: &str, tags: &[(&str, f32)], mbid: Option<&str>) -> RecommendedTrack {
        RecommendedTrack {
            artists: vec![artist.to_string()],
            title: title.to_string(),
            source_artist: artist.to_string(),
            recording_mbid: mbid.map(ToString::to_string),
            tags: tags.iter().map(|(t, w)| ((*t).to_string(), *w)).collect(),
            listen_count: Some(5_000),
            ..Default::default()
        }
    }

    #[test]
    fn test_hard_filters_allow_block_and_strict_vs_prefer() {
        let synth = track_with_tags("Kavinsky", "Nightcall", &[("synthwave", 1.0)], Some("m1"));
        let metal = track_with_tags("Metallica", "One", &[("metal", 1.0)], Some("m2"));
        let lib = vec!["Daft Punk".to_string()];

        let strict_guide = PlaylistGuidelines {
            allow_genres: vec!["synthwave".to_string()],
            block_artists: vec!["Metallica".to_string()],
            strictness: GuidelineStrictness::StrictRestrictions,
            ..Default::default()
        };
        assert!(is_track_allowed(&synth, &strict_guide, &lib));
        assert!(!is_track_allowed(&metal, &strict_guide, &lib));

        let single_artist = PlaylistGuidelines {
            allow_artists: vec!["Kavinsky".to_string()],
            ..Default::default()
        };
        assert!(is_track_allowed(&synth, &single_artist, &lib));
        assert!(!is_track_allowed(&metal, &single_artist, &lib));

        let only_lib = PlaylistGuidelines {
            only_library_artists: true,
            ..Default::default()
        };
        let daft = track_with_tags("Daft Punk", "Veridis Quo", &[("electronic", 1.0)], None);
        assert!(is_track_allowed(&daft, &only_lib, &lib));
        assert!(!is_track_allowed(&synth, &only_lib, &lib));
    }

    #[test]
    fn test_context_scoring_favors_active_track_tags_and_applies_diversity_penalty() {
        let ambient = track_with_tags("Nils Frahm", "Says", &[("ambient", 1.0), ("piano", 0.8)], Some("m1"));
        let edm = track_with_tags("Skrillex", "Bangarang", &[("dubstep", 1.0)], Some("m2"));
        let recent_ambient = track_with_tags("Jamie Duffy", "Solas", &[("ambient", 1.0), ("piano", 0.8)], Some("m3"));

        let ctx = ScoringContext {
            playlist_profile: TagProfile::from_raw_names(&["ambient".into(), "piano".into(), "dubstep".into()], 1.0),
            current_track_profile: Some(TagProfile::from_raw_names(&["ambient".into(), "piano".into()], 1.0)),
            lookahead_artists: vec!["Jamie Duffy".to_string()],
            ..Default::default()
        };

        let s_ambient = score_candidate(&ambient, &ctx);
        let s_edm = score_candidate(&edm, &ctx);
        let s_recent = score_candidate(&recent_ambient, &ctx);
        assert!(s_ambient > s_edm);
        assert!(s_ambient > s_recent * 3.0);
    }

    #[test]
    fn test_score_candidate_applies_feedback_multipliers_without_overriding_strict_rules() {
        let track_good =
            track_with_tags("Liked Artist", "Song A", &[("synthwave", 1.0)], Some("m1"));
        let track_bad = track_with_tags(
            "Disliked Artist",
            "Song B",
            &[("synthwave", 1.0), ("pop", 0.9)],
            Some("m2"),
        );

        let mut ctx = ScoringContext {
            playlist_profile: TagProfile::from_raw_names(&["synthwave".into()], 1.0),
            guidelines: PlaylistGuidelines {
                allow_genres: vec!["synthwave".to_string()],
                strictness: GuidelineStrictness::StrictRestrictions,
                ..Default::default()
            },
            ..Default::default()
        };
        ctx.artist_feedback_bias
            .insert("liked artist".to_string(), 0.25);
        ctx.artist_feedback_bias
            .insert("disliked artist".to_string(), -0.60);
        ctx.tag_feedback_bias.insert("pop".to_string(), -0.50);
        ctx.skipped_track_keys
            .insert(canonical_track_key(&["Blocked".to_string()], "Skip Me"));

        let s_good = score_candidate(&track_good, &ctx);
        let s_bad = score_candidate(&track_bad, &ctx);
        assert!(s_good > s_bad * 1.5);

        let skipped = track_with_tags("Blocked", "Skip Me", &[("synthwave", 1.0)], Some("m3"));
        let ranked = rank_candidates_for_ui(&[skipped, track_good.clone()], &ctx, &[], 5);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].title, "Song A");
    }
}
