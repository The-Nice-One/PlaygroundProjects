use log::{debug, warn};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use super::http::{USER_AGENT, call_with_retry, call_with_retry_result};
use super::library::LibraryIndex;
use super::tags::{RawTagEntry, TagProfile, TagSourceLayer, expand_tag_query_variants};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecommendationSource {
    #[default]
    SimilarArtist,
    DirectArtist,
    TagRadio,
    Search,
    Url,
}

/// A candidate recommendation, always backed by a real MusicBrainz/ListenBrainz/
/// Last.fm entity or YouTube search/URL by the time it reaches this stage
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecommendedTrack {
    pub artists: Vec<String>,
    pub title: String,
    /// Which library artist this suggestion was derived from, shown to the user as
    /// context ("because you listen to Jamie Duffy"), or "Search" / "URL" for direct queries.
    pub source_artist: String,
    pub recording_mbid: Option<String>,
    pub video_id: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub listen_count: Option<u64>,
    pub tags: Vec<(String, f32)>,
    pub source_kind: RecommendationSource,
}

impl RecommendedTrack {
    /// Formats the song name to "Artist[, Artist2] - Title"
    pub fn song_name(&self) -> String {
        if self.artists.is_empty() {
            self.title.clone()
        } else {
            format!("{} - {}", self.artists.join(", "), self.title)
        }
    }

    pub fn top_tags(&self, n: usize) -> Vec<String> {
        self.tags
            .iter()
            .take(n)
            .map(|(tag, _)| tag.clone())
            .collect()
    }
}

/// Sanitizes a string for safe usage as a file name across platforms (Windows, macOS, Linux).
pub fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Maps common Latin diacritics to their base ASCII equivalents.
pub fn deaccent_char(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' => {
            'a'
        }
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ī' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ī' => 'i',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' => {
            'o'
        }
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ū' => 'u',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
        'ñ' | 'Ñ' => 'n',
        'ç' | 'Ç' => 'c',
        other => other,
    }
}

/// Normalizes an artist name for comparison by folding diacritics to ASCII,
/// lowercasing, and stripping non-alphanumeric punctuation.
pub fn normalize_artist_name(name: &str) -> String {
    name.chars()
        .map(|c| deaccent_char(c).to_ascii_lowercase())
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks whether two artist names are identical under case- and diacritic-insensitive normalization.
pub fn artists_match(a: &str, b: &str) -> bool {
    normalize_artist_name(a) == normalize_artist_name(b)
}

/// Plain-data snapshot of the bits of `Configuration.streaming` that the background
/// thread needs. Built once on the main thread (which can read the `CONFIGURATION`
/// `RwLock` briefly) and then moved into the spawned thread, which must never itself
/// try to acquire that lock across a multi-second network operation.
#[derive(Clone, Default)]
pub struct StreamingConfigSnapshot {
    pub recommendations_per_fetch: usize,
    pub pool_size: usize,
    pub listenbrainz_mode: String,
    pub guidelines: crate::streaming::guidelines::PlaylistGuidelines,
    pub active_artist: Option<String>,
    pub active_song_title: Option<String>,
}

// MusicBrainz: artist name -> MBID, with an on-disk cache (avoids re-resolving
// the same artist on every refresh) and a simple rate limiter (MusicBrainz asks
// for at most 1 request/second from unauthenticated clients).

pub struct MbRateLimiter {
    last: Option<Instant>,
}

impl MbRateLimiter {
    pub fn new() -> Self {
        Self { last: None }
    }

    pub fn wait(&mut self) {
        if let Some(last) = self.last {
            let elapsed = last.elapsed();
            let min_interval = Duration::from_millis(1100);
            if elapsed < min_interval {
                std::thread::sleep(min_interval - elapsed);
            }
        }
        self.last = Some(Instant::now());
    }
}

/// Adaptive ListenBrainz rate limiter respecting `X-RateLimit-Remaining` and
/// `X-RateLimit-Reset-In` headers alongside gentle request pacing.
pub struct LbRateLimiter {
    last: Option<Instant>,
    paused_until: Option<Instant>,
}

impl LbRateLimiter {
    pub fn new() -> Self {
        Self {
            last: None,
            paused_until: None,
        }
    }

    pub fn wait(&mut self) {
        if let Some(until) = self.paused_until.take() {
            let now = Instant::now();
            if until > now {
                std::thread::sleep(until - now);
            }
        }
        if let Some(last) = self.last {
            let elapsed = last.elapsed();
            let min_interval = Duration::from_millis(150);
            if elapsed < min_interval {
                std::thread::sleep(min_interval - elapsed);
            }
        }
        self.last = Some(Instant::now());
    }

    pub fn update_from_response(&mut self, resp: &ureq::Response) {
        let remaining = resp
            .header("X-RateLimit-Remaining")
            .and_then(|v| v.trim().parse::<u32>().ok());
        if let Some(rem) = remaining {
            if rem <= 2 {
                let reset_secs = resp
                    .header("X-RateLimit-Reset-In")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(1)
                    .clamp(1, 5);
                self.paused_until = Some(Instant::now() + Duration::from_secs(reset_secs));
            }
        }
    }
}

pub type MbidCache = HashMap<String, Option<String>>;

pub fn load_mbid_cache(path: &Path) -> MbidCache {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

#[allow(dead_code)]
pub fn save_mbid_cache(path: &Path, cache: &MbidCache) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = serde_json::to_string_pretty(cache)?;
    std::fs::write(path, contents)?;
    Ok(())
}

pub const ARTIST_PROFILE_CACHE_FILE: &str = "artist_profile_cache.json";
const NEGATIVE_MBID_TTL_SECS: u64 = 7 * 86_400;
const PROFILE_TAGS_TTL_SECS: u64 = 30 * 86_400;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedArtistProfile {
    pub mbid: Option<String>,
    #[serde(default)]
    pub tags: Vec<(String, f32)>,
    #[serde(default)]
    pub fetched_at_unix: u64,
}

pub type ArtistProfileCache = HashMap<String, CachedArtistProfile>;

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn load_artist_profile_cache(
    path: &Path,
    legacy_mbid_path: Option<&Path>,
) -> ArtistProfileCache {
    if let Ok(contents) = std::fs::read_to_string(path)
        && let Ok(cache) = serde_json::from_str::<ArtistProfileCache>(&contents)
    {
        return cache;
    }

    let mut migrated = ArtistProfileCache::new();
    if let Some(legacy_path) = legacy_mbid_path {
        let legacy = load_mbid_cache(legacy_path);
        for (artist, mbid) in legacy {
            let key = normalize_artist_name(&artist);
            if !key.is_empty() {
                migrated.entry(key).or_insert(CachedArtistProfile {
                    mbid,
                    tags: Vec::new(),
                    fetched_at_unix: 0,
                });
            }
        }
    }
    migrated
}

pub fn save_artist_profile_cache(path: &Path, cache: &ArtistProfileCache) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = serde_json::to_string_pretty(cache)?;
    std::fs::write(path, contents)?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct MbArtistSearchResponse {
    #[serde(default)]
    artists: Vec<MbArtist>,
}

#[derive(Debug, Deserialize)]
pub struct MbArtist {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub score: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)]
    pub disambiguation: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MbTagItem {
    name: String,
    #[serde(default)]
    count: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MbArtistDetailResponse {
    #[serde(default)]
    genres: Vec<MbTagItem>,
    #[serde(default)]
    tags: Vec<MbTagItem>,
}

pub(crate) fn mb_detail_to_tag_profile(detail: &MbArtistDetailResponse) -> TagProfile {
    let mut entries = Vec::with_capacity(detail.genres.len() + detail.tags.len());
    for g in &detail.genres {
        entries.push(RawTagEntry {
            tag: g.name.clone(),
            count: g.count.max(1),
            is_genre: true,
        });
    }
    for t in &detail.tags {
        entries.push(RawTagEntry {
            tag: t.name.clone(),
            count: t.count.max(1),
            is_genre: false,
        });
    }
    let mut profile = TagProfile::default();
    profile.merge_layer(&entries, TagSourceLayer::Artist);
    profile
}

fn mb_score_as_u32(artist: &MbArtist) -> u32 {
    match &artist.score {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0) as u32,
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Escapes the characters that are meaningful to MusicBrainz's Lucene-based query
/// syntax inside a quoted phrase.
fn lucene_escape(value: &str) -> String {
    value.replace('"', "\\\"")
}

fn needs_homonym_disambiguation(artists: &[MbArtist]) -> bool {
    artists
        .iter()
        .filter(|a| mb_score_as_u32(a) >= 90)
        .count()
        >= 2
}

pub fn pick_best_artist_candidate<'a>(
    artists: &'a [MbArtist],
    target_artist: &str,
    confirmed_artist_ids: &[String],
) -> Option<&'a MbArtist> {
    if !confirmed_artist_ids.is_empty()
        && let Some(confirmed) = artists
            .iter()
            .find(|a| confirmed_artist_ids.iter().any(|id| id == &a.id))
    {
        return Some(confirmed);
    }

    artists.iter().max_by_key(|a| {
        let name_bonus = if a
            .name
            .as_deref()
            .is_some_and(|n| artists_match(n, target_artist))
        {
            1000u32
        } else {
            0
        };
        name_bonus + mb_score_as_u32(a)
    })
}

fn lookup_recording_artist_ids(
    artist: &str,
    title: &str,
    limiter: &mut MbRateLimiter,
) -> Vec<String> {
    if artist.is_empty() || title.is_empty() {
        return Vec::new();
    }
    limiter.wait();
    let query = format!(
        "recording:\"{}\" AND artist:\"{}\"",
        lucene_escape(title),
        lucene_escape(artist)
    );
    let Ok(resp) = call_with_retry(|agent| {
        agent
            .get("https://musicbrainz.org/ws/2/recording")
            .set("User-Agent", USER_AGENT)
            .timeout(std::time::Duration::from_secs(3))
            .query("query", &query)
            .query("fmt", "json")
            .query("limit", "3")
    }) else {
        return Vec::new();
    };
    let Ok(parsed) = resp.into_json::<MbRecordingResponse>() else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for rec in parsed.recordings {
        if mb_recording_score_as_u32(&rec.score) < 75 {
            continue;
        }
        for ac in rec.artist_credit {
            if let Some(a) = ac.artist
                && !ids.iter().any(|existing| existing == &a.id)
            {
                ids.push(a.id);
            }
        }
    }
    ids
}

fn fetch_artist_tags(mbid: &str, limiter: &mut MbRateLimiter) -> anyhow::Result<TagProfile> {
    limiter.wait();
    let url = format!("https://musicbrainz.org/ws/2/artist/{}", mbid);
    let detail: MbArtistDetailResponse = call_with_retry(|agent| {
        agent
            .get(&url)
            .set("User-Agent", USER_AGENT)
            .query("inc", "genres+tags")
            .query("fmt", "json")
    })?
    .into_json()?;
    Ok(mb_detail_to_tag_profile(&detail))
}

pub fn resolve_artist_profile(
    artist_name: &str,
    sample_title: Option<&str>,
    cache: &mut ArtistProfileCache,
    limiter: &mut MbRateLimiter,
) -> anyhow::Result<CachedArtistProfile> {
    let key = normalize_artist_name(artist_name);
    let now = now_unix_secs();

    if let Some(cached) = cache.get(&key).cloned() {
        let age = now.saturating_sub(cached.fetched_at_unix);
        match cached.mbid.as_deref() {
            Some(mbid) => {
                if !cached.tags.is_empty() && age < PROFILE_TAGS_TTL_SECS {
                    return Ok(cached);
                }
                if cached.tags.is_empty() || age >= PROFILE_TAGS_TTL_SECS {
                    if let Ok(profile) = fetch_artist_tags(mbid, limiter) {
                        let updated = CachedArtistProfile {
                            mbid: Some(mbid.to_string()),
                            tags: profile.into_sorted_pairs(),
                            fetched_at_unix: now,
                        };
                        cache.insert(key, updated.clone());
                        return Ok(updated);
                    }
                    return Ok(cached);
                }
            }
            None => {
                if cached.fetched_at_unix > 0 && age < NEGATIVE_MBID_TTL_SECS {
                    return Ok(cached);
                }
            }
        }
    }

    limiter.wait();
    let query = format!("artist:\"{}\"", lucene_escape(artist_name));
    let response: MbArtistSearchResponse = call_with_retry(|agent| {
        agent
            .get("https://musicbrainz.org/ws/2/artist")
            .set("User-Agent", USER_AGENT)
            .query("query", &query)
            .query("fmt", "json")
    })
    .map_err(|e| {
        warn!("MusicBrainz API error for {}: {}", artist_name, e);
        e
    })?
    .into_json()?;

    let confirmed_ids = if needs_homonym_disambiguation(&response.artists)
        && let Some(title) = sample_title
    {
        lookup_recording_artist_ids(artist_name, title, limiter)
    } else {
        Vec::new()
    };

    let best = pick_best_artist_candidate(&response.artists, artist_name, &confirmed_ids);
    let mbid = best.map(|a| a.id.clone());
    let tags = if let Some(ref id) = mbid {
        fetch_artist_tags(id, limiter)
            .map(TagProfile::into_sorted_pairs)
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let entry = CachedArtistProfile {
        mbid,
        tags,
        fetched_at_unix: now,
    };
    cache.insert(key, entry.clone());
    Ok(entry)
}

/// Resolves an artist name to a MusicBrainz artist MBID, using (and updating) the
/// on-disk cache so repeated lookups for the same artist across refreshes don't hit
/// the network.
#[allow(dead_code)]
pub fn resolve_artist_mbid(
    artist_name: &str,
    cache: &mut MbidCache,
    limiter: &mut MbRateLimiter,
) -> anyhow::Result<Option<String>> {
    if let Some(cached) = cache.get(artist_name) {
        return Ok(cached.clone());
    }

    limiter.wait();

    let query = format!("artist:\"{}\"", lucene_escape(artist_name));
    let response: MbArtistSearchResponse = call_with_retry(|agent| {
        agent
            .get("https://musicbrainz.org/ws/2/artist")
            .set("User-Agent", USER_AGENT)
            .query("query", &query)
            .query("fmt", "json")
    })
    .map_err(|e| {
        warn!("MusicBrainz API error for {}: {}", artist_name, e);
        e
    })?
    .into_json()?;

    let best = response
        .artists
        .into_iter()
        .max_by_key(|a| mb_score_as_u32(a));

    let mbid = best.map(|a| a.id);
    cache.insert(artist_name.to_string(), mbid.clone());
    Ok(mbid)
}

#[derive(Debug, Deserialize)]
struct MbRecordingResponse {
    #[serde(default)]
    recordings: Vec<MbRecording>,
}

#[derive(Debug, Deserialize)]
struct MbRecording {
    #[serde(default)]
    id: Option<String>,
    title: String,
    #[serde(default)]
    score: Option<serde_json::Value>,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    releases: Vec<MbRelease>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRecordingLookup {
    pub artists: Vec<String>,
    pub title: String,
    pub album: Option<String>,
    pub recording_mbid: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct MbRecordingCreditArtist {
    id: String,
}

#[derive(Debug, Deserialize)]
struct MbArtistCredit {
    name: String,
    #[serde(default)]
    artist: Option<MbRecordingCreditArtist>,
}

#[derive(Debug, Deserialize)]
struct MbRelease {
    title: String,
}

fn mb_recording_score_as_u32(score: &Option<serde_json::Value>) -> u32 {
    match score {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0) as u32,
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn resolve_mb_recording_entry(best: MbRecording) -> Option<ResolvedRecordingLookup> {
    let score = mb_recording_score_as_u32(&best.score);
    if score < 80 {
        return None;
    }
    let artists: Vec<String> = best
        .artist_credit
        .into_iter()
        .map(|ac| ac.name.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    let album = best
        .releases
        .into_iter()
        .next()
        .map(|r| r.title.trim().to_string());
    let title = best.title.trim().to_string();
    if artists.is_empty() || title.is_empty() {
        return None;
    }
    Some(ResolvedRecordingLookup {
        artists,
        title,
        album,
        recording_mbid: best
            .id
            .map(|id| id.trim().to_string())
            .filter(|s| !s.is_empty()),
        duration_ms: best.length,
    })
}

/// Queries MusicBrainz's recording endpoint to resolve canonical artist(s), track title,
/// album, recording MBID, and duration. Tries exact query first, then flipped
/// (in case the video was "Title - Artist").
pub fn lookup_recording_with_mbid(
    artist: &str,
    title: &str,
    limiter: &mut MbRateLimiter,
) -> Option<ResolvedRecordingLookup> {
    if artist.is_empty() || title.is_empty() {
        return None;
    }

    let search_musicbrainz =
        |a: &str, t: &str, lim: &mut MbRateLimiter| -> Option<ResolvedRecordingLookup> {
            lim.wait();
            let query = format!(
                "recording:\"{}\" AND artist:\"{}\"",
                lucene_escape(t),
                lucene_escape(a)
            );

            let response: MbRecordingResponse = call_with_retry(|agent| {
                agent
                    .get("https://musicbrainz.org/ws/2/recording")
                    .set("User-Agent", USER_AGENT)
                    .timeout(std::time::Duration::from_secs(3))
                    .query("query", &query)
                    .query("fmt", "json")
                    .query("limit", "3")
            })
            .ok()?
            .into_json()
            .ok()?;

            let best = response.recordings.into_iter().next()?;
            resolve_mb_recording_entry(best)
        };

    // 1. Try with (artist, title)
    if let Some(res) = search_musicbrainz(artist, title, limiter) {
        return Some(res);
    }

    // 2. Try flipped (title, artist) in case the video was "Title - Artist"
    if let Some(res) = search_musicbrainz(title, artist, limiter) {
        return Some(res);
    }

    None
}

/// Queries MusicBrainz's recording endpoint to resolve canonical artist(s), track title,
/// and album for a candidate artist and title pair. Tries exact query first, then flipped
/// (in case the video was "Title - Artist").
#[allow(dead_code)]
pub fn lookup_recording_metadata(
    artist: &str,
    title: &str,
    limiter: &mut MbRateLimiter,
) -> Option<(Vec<String>, String, Option<String>)> {
    lookup_recording_with_mbid(artist, title, limiter).map(|r| (r.artists, r.title, r.album))
}

// ListenBrainz: LB Radio (artist & tag), popularity catalog, & metadata lookup.

#[derive(Debug, Deserialize, Clone)]
struct LbRadioEntry {
    recording_mbid: Option<String>,
    #[serde(default)]
    similar_artist_name: Option<String>,
    #[serde(default)]
    total_listen_count: Option<u64>,
}

type LbRadioArtistResponse = HashMap<String, Vec<LbRadioEntry>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LbRadioCandidateSeed {
    pub recording_mbid: String,
    pub similar_artist_name: String,
    pub listen_count: Option<u64>,
}

pub fn parse_lb_radio_artist_response(raw: &str) -> anyhow::Result<Vec<LbRadioCandidateSeed>> {
    let response: LbRadioArtistResponse = serde_json::from_str(raw)?;
    let mut out = Vec::new();
    for entries in response.values() {
        for entry in entries {
            if let Some(recording_mbid) = &entry.recording_mbid {
                let similar_artist_name = entry
                    .similar_artist_name
                    .clone()
                    .unwrap_or_else(|| "Unknown Artist".to_string());
                out.push(LbRadioCandidateSeed {
                    recording_mbid: recording_mbid.clone(),
                    similar_artist_name,
                    listen_count: entry.total_listen_count,
                });
            }
        }
    }
    Ok(out)
}

/// Queries ListenBrainz's "LB Radio" endpoint for recordings from artists similar to
/// the given seed artist.
pub fn fetch_lb_radio_for_artist(
    seed_mbid: &str,
    mode: &str,
    max_similar_artists: u32,
    max_recordings_per_artist: u32,
    pop_begin: u8,
    pop_end: u8,
    lb_limiter: &mut LbRateLimiter,
) -> anyhow::Result<Vec<LbRadioCandidateSeed>> {
    lb_limiter.wait();
    let url = format!(
        "https://api.listenbrainz.org/1/lb-radio/artist/{}",
        seed_mbid
    );
    let max_sim = max_similar_artists.to_string();
    let max_rec = max_recordings_per_artist.to_string();
    let pop_b = pop_begin.to_string();
    let pop_e = pop_end.to_string();
    let resp = call_with_retry(|agent| {
        agent
            .get(&url)
            .set("User-Agent", USER_AGENT)
            .query("mode", mode)
            .query("max_similar_artists", &max_sim)
            .query("max_recordings_per_artist", &max_rec)
            .query("pop_begin", &pop_b)
            .query("pop_end", &pop_e)
    })?;
    lb_limiter.update_from_response(&resp);
    let body = resp.into_string()?;
    parse_lb_radio_artist_response(&body)
}

#[derive(Debug, Deserialize)]
struct LbRadioTagEntry {
    #[serde(default)]
    recording_mbid: Option<String>,
}

pub fn parse_lb_radio_tags_response(raw: &str) -> anyhow::Result<Vec<String>> {
    let entries: Vec<LbRadioTagEntry> = serde_json::from_str(raw)?;
    Ok(entries
        .into_iter()
        .filter_map(|e| e.recording_mbid)
        .collect())
}

pub fn fetch_lb_radio_for_tags(
    raw_tags: &[String],
    pop_begin: u8,
    pop_end: u8,
    count: u32,
    lb_limiter: &mut LbRateLimiter,
) -> anyhow::Result<Vec<String>> {
    let mut expanded = Vec::new();
    for raw in raw_tags {
        for variant in expand_tag_query_variants(raw) {
            if !expanded.iter().any(|existing| existing == &variant) {
                expanded.push(variant);
            }
            if expanded.len() >= 8 {
                break;
            }
        }
        if expanded.len() >= 8 {
            break;
        }
    }
    if expanded.is_empty() {
        return Ok(Vec::new());
    }

    lb_limiter.wait();
    let pop_b = pop_begin.to_string();
    let pop_e = pop_end.to_string();
    let count_str = count.to_string();
    let resp = call_with_retry(|agent| {
        let mut req = agent
            .get("https://api.listenbrainz.org/1/lb-radio/tags")
            .set("User-Agent", USER_AGENT)
            .query("operator", "OR")
            .query("pop_begin", &pop_b)
            .query("pop_end", &pop_e)
            .query("count", &count_str);
        for t in &expanded {
            req = req.query("tag", t);
        }
        req
    })?;
    lb_limiter.update_from_response(&resp);
    let body = resp.into_string()?;
    parse_lb_radio_tags_response(&body)
}

#[derive(Debug, Deserialize)]
struct LbTagEntryJson {
    tag: String,
    #[serde(default)]
    count: u32,
    #[serde(default)]
    genre_mbid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TopRecordingArtistCreditJson {
    #[serde(default)]
    artist_credit_name: String,
}

#[derive(Debug, Deserialize)]
struct TopRecordingEntryJson {
    #[serde(default)]
    recording_mbid: Option<String>,
    #[serde(default)]
    recording_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    artists: Vec<TopRecordingArtistCreditJson>,
    #[serde(default)]
    release_name: Option<String>,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default)]
    total_listen_count: Option<u64>,
    #[serde(default)]
    tags: Vec<LbTagEntryJson>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TopArtistRecording {
    pub recording_mbid: String,
    pub artists: Vec<String>,
    pub title: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub listen_count: Option<u64>,
    pub tags: Vec<(String, f32)>,
}

pub fn parse_top_recordings_response(raw: &str) -> anyhow::Result<Vec<TopArtistRecording>> {
    let entries: Vec<TopRecordingEntryJson> = serde_json::from_str(raw)?;
    let mut out = Vec::new();
    for entry in entries {
        let Some(mbid) = entry.recording_mbid.filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(title) = entry.recording_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut artists: Vec<String> = entry
            .artists
            .into_iter()
            .map(|a| a.artist_credit_name.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();
        if artists.is_empty()
            && let Some(name) = entry.artist_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        {
            artists.push(name);
        }

        let raw_tags: Vec<RawTagEntry> = entry
            .tags
            .into_iter()
            .map(|t| RawTagEntry {
                tag: t.tag,
                count: t.count.max(1),
                is_genre: t.genre_mbid.is_some(),
            })
            .collect();
        let mut profile = TagProfile::default();
        profile.merge_layer(&raw_tags, TagSourceLayer::Recording);

        out.push(TopArtistRecording {
            recording_mbid: mbid,
            artists,
            title,
            album: entry.release_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            duration_ms: entry.length,
            listen_count: entry.total_listen_count,
            tags: profile.into_sorted_pairs(),
        });
    }
    Ok(out)
}

pub fn fetch_top_recordings_for_artist(
    artist_mbid: &str,
    lb_limiter: &mut LbRateLimiter,
) -> anyhow::Result<Vec<TopArtistRecording>> {
    lb_limiter.wait();
    let url = format!(
        "https://api.listenbrainz.org/1/popularity/top-recordings-for-artist/{}",
        artist_mbid
    );
    let resp = call_with_retry(|agent| agent.get(&url).set("User-Agent", USER_AGENT))?;
    lb_limiter.update_from_response(&resp);
    let body = resp.into_string()?;
    parse_top_recordings_response(&body)
}

#[derive(Debug, Deserialize)]
struct MbBrowseRecording {
    id: String,
    title: String,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    genres: Vec<MbTagItem>,
    #[serde(default)]
    tags: Vec<MbTagItem>,
}

#[derive(Debug, Deserialize)]
struct MbBrowseRecordingsResponse {
    #[serde(default)]
    recordings: Vec<MbBrowseRecording>,
}

fn fetch_mb_artist_recordings_fallback(
    artist_mbid: &str,
    mb_limiter: &mut MbRateLimiter,
) -> anyhow::Result<Vec<TopArtistRecording>> {
    mb_limiter.wait();
    let resp: MbBrowseRecordingsResponse = call_with_retry(|agent| {
        agent
            .get("https://musicbrainz.org/ws/2/recording")
            .set("User-Agent", USER_AGENT)
            .query("artist", artist_mbid)
            .query("inc", "artist-credits+tags+genres")
            .query("fmt", "json")
            .query("limit", "50")
    })?
    .into_json()?;

    let mut out = Vec::new();
    for rec in resp.recordings {
        let artists: Vec<String> = rec
            .artist_credit
            .into_iter()
            .map(|ac| ac.name.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        let title = rec.title.trim().to_string();
        if title.is_empty() {
            continue;
        }
        let mut raw_tags = Vec::with_capacity(rec.genres.len() + rec.tags.len());
        for g in rec.genres {
            raw_tags.push(RawTagEntry {
                tag: g.name,
                count: g.count.max(1),
                is_genre: true,
            });
        }
        for t in rec.tags {
            raw_tags.push(RawTagEntry {
                tag: t.name,
                count: t.count.max(1),
                is_genre: false,
            });
        }
        let mut profile = TagProfile::default();
        profile.merge_layer(&raw_tags, TagSourceLayer::Recording);

        out.push(TopArtistRecording {
            recording_mbid: rec.id,
            artists,
            title,
            album: None,
            duration_ms: rec.length,
            listen_count: None,
            tags: profile.into_sorted_pairs(),
        });
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct RecordingMetadataArtistCredit {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct RecordingMetadataArtist {
    #[serde(default)]
    name: String,
    #[serde(default)]
    artists: Vec<RecordingMetadataArtistCredit>,
}

#[derive(Debug, Deserialize)]
struct RecordingMetadataRecording {
    name: String,
    #[serde(default)]
    length: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RecordingMetadataRelease {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RecordingMetadataTagSection {
    #[serde(default)]
    recording: Vec<LbTagEntryJson>,
    #[serde(default)]
    release_group: Vec<LbTagEntryJson>,
    #[serde(default)]
    artist: Vec<LbTagEntryJson>,
}

#[derive(Debug, Deserialize)]
struct RecordingMetadataEntry {
    #[serde(default)]
    artist: Option<RecordingMetadataArtist>,
    #[serde(default)]
    recording: Option<RecordingMetadataRecording>,
    #[serde(default)]
    release: Option<RecordingMetadataRelease>,
    #[serde(default)]
    tag: Option<RecordingMetadataTagSection>,
    #[serde(default, rename = "artist_name")]
    artist_name: Option<String>,
    #[serde(default, rename = "recording_name")]
    recording_name: Option<String>,
    #[serde(default, rename = "track_name")]
    track_name: Option<String>,
}

type RecordingMetadataResponse = HashMap<String, RecordingMetadataEntry>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnrichedRecordingMeta {
    pub artists: Vec<String>,
    pub title: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub tags: Vec<(String, f32)>,
}

fn lb_tags_to_raw(entries: &[LbTagEntryJson]) -> Vec<RawTagEntry> {
    entries
        .iter()
        .map(|t| RawTagEntry {
            tag: t.tag.clone(),
            count: t.count.max(1),
            is_genre: t.genre_mbid.is_some(),
        })
        .collect()
}

pub fn parse_recording_metadata_batch(
    raw: &str,
) -> anyhow::Result<HashMap<String, EnrichedRecordingMeta>> {
    let response: RecordingMetadataResponse = serde_json::from_str(raw)?;
    let mut out = HashMap::new();

    for (mbid, entry) in response {
        let mut artists: Vec<String> = Vec::new();
        if let Some(ref artist_obj) = entry.artist {
            for credit in &artist_obj.artists {
                let n = credit.name.trim();
                if !n.is_empty() && !artists.iter().any(|existing| existing == n) {
                    artists.push(n.to_string());
                }
            }
            if artists.is_empty() && !artist_obj.name.trim().is_empty() {
                artists.push(artist_obj.name.trim().to_string());
            }
        }
        if artists.is_empty()
            && let Some(ref name) = entry.artist_name
            && !name.trim().is_empty()
        {
            artists.push(name.trim().to_string());
        }

        let duration_ms = entry.recording.as_ref().and_then(|r| r.length);
        let title = entry
            .recording
            .map(|r| r.name)
            .or(entry.recording_name)
            .or(entry.track_name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(title) = title else {
            continue;
        };
        if artists.is_empty() {
            continue;
        }

        let album = entry
            .release
            .and_then(|r| r.name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut profile = TagProfile::default();
        if let Some(tag_sec) = entry.tag {
            profile.merge_layer(&lb_tags_to_raw(&tag_sec.recording), TagSourceLayer::Recording);
            profile.merge_layer(
                &lb_tags_to_raw(&tag_sec.release_group),
                TagSourceLayer::ReleaseGroup,
            );
            profile.merge_layer(&lb_tags_to_raw(&tag_sec.artist), TagSourceLayer::Artist);
        }

        out.insert(
            mbid,
            EnrichedRecordingMeta {
                artists,
                title,
                album,
                duration_ms,
                tags: profile.into_sorted_pairs(),
            },
        );
    }

    Ok(out)
}

/// Resolves a batch of recording MBIDs via `POST /1/metadata/recording/` (`inc=artist tag release`),
/// chunked into slices of 50.
pub fn fetch_recording_metadata_batch(
    recording_mbids: &[String],
    lb_limiter: &mut LbRateLimiter,
) -> anyhow::Result<HashMap<String, EnrichedRecordingMeta>> {
    if recording_mbids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut combined = HashMap::new();
    for chunk in recording_mbids.chunks(50) {
        lb_limiter.wait();
        let payload = serde_json::json!({
            "recording_mbids": chunk,
            "inc": "artist tag release",
        });
        let resp = call_with_retry_result(|agent| {
            agent
                .post("https://api.listenbrainz.org/1/metadata/recording/")
                .set("User-Agent", USER_AGENT)
                .send_json(&payload)
        })
        .map_err(|e| {
            warn!("ListenBrainz Metadata error: {}", e);
            e
        })?;
        lb_limiter.update_from_response(&resp);
        let body = resp.into_string()?;
        for (mbid, meta) in parse_recording_metadata_batch(&body)? {
            combined.insert(mbid, meta);
        }
    }
    Ok(combined)
}

#[derive(Clone, Debug, Default)]
pub struct RecommendationBatch {
    pub tracks: Vec<RecommendedTrack>,
    pub playlist_profile: TagProfile,
    pub seed_artists: Vec<String>,
}

const ARTIST_WEIGHT_SLOTS: [usize; 5] = [50, 30, 10, 5, 2];

fn build_seed_artist_list(
    library_seeds: &[String],
    config: &StreamingConfigSnapshot,
) -> Vec<String> {
    let mut seeds: Vec<String> = Vec::new();
    let mut push_unique = |artist: &str| {
        let trimmed = artist.trim();
        if trimmed.is_empty() {
            return;
        }
        if config
            .guidelines
            .block_artists
            .iter()
            .any(|b| artists_match(trimmed, b))
        {
            return;
        }
        if !seeds.iter().any(|existing| artists_match(existing, trimmed)) {
            seeds.push(trimmed.to_string());
        }
    };

    if !config.guidelines.allow_artists.is_empty() {
        for a in &config.guidelines.allow_artists {
            push_unique(a);
        }
        seeds.truncate(10);
        return seeds;
    }

    if let Some(active) = config.active_artist.as_deref() {
        push_unique(active);
    }
    for a in &config.guidelines.seed_artists {
        push_unique(a);
    }
    for a in library_seeds {
        push_unique(a);
    }
    seeds.truncate(10);
    seeds
}

/// Generates a deduplicated, tag-enriched batch of recommended tracks across artist radio,
/// restricted-artist popularity catalog, and ListenBrainz tag radio.
pub fn generate_recommendations(
    library: &LibraryIndex,
    seed_artists: &[String],
    config: &StreamingConfigSnapshot,
    profile_cache_path: &Path,
    legacy_mbid_path: Option<&Path>,
) -> anyhow::Result<RecommendationBatch> {
    let mut profile_cache = load_artist_profile_cache(profile_cache_path, legacy_mbid_path);
    let mut limiter = MbRateLimiter::new();
    let mut lb_limiter = LbRateLimiter::new();
    let mut rng = rand::rng();

    let effective_seeds = build_seed_artist_list(seed_artists, config);
    let raw_seed_tags = config.guidelines.raw_seed_tags();

    if effective_seeds.is_empty() && raw_seed_tags.is_empty() {
        log::warn!("No seed artists or guideline tags found. Check your filenames or guidelines.json!");
        return Ok(RecommendationBatch::default());
    }

    let total_recs = config.pool_size.max(config.recommendations_per_fetch);
    let effective_mode = config
        .guidelines
        .validated_discovery_mode()
        .unwrap_or(config.listenbrainz_mode.as_str());
    let (pop_begin, pop_end) = config.guidelines.popularity_bounds();
    let restricted = config.guidelines.is_artist_restricted();

    let mut playlist_profile = TagProfile::default();
    let pref_tags = config.guidelines.normalized_prefer_tags();
    let allow_tags = config.guidelines.normalized_allow_genres();
    if !pref_tags.is_empty() {
        playlist_profile.merge_profile(&TagProfile::from_raw_names(&pref_tags, 1.2), 1.0);
    }
    if !allow_tags.is_empty() {
        playlist_profile.merge_profile(&TagProfile::from_raw_names(&allow_tags, 1.5), 1.0);
    }

    let mut last_error: Option<anyhow::Error> = None;

    struct PendingCandidate {
        recording_mbid: String,
        source_artist: String,
        source_kind: RecommendationSource,
        listen_count: Option<u64>,
        fallback_artists: Vec<String>,
        fallback_title: String,
        fallback_album: Option<String>,
        fallback_duration_ms: Option<u64>,
        fallback_tags: Vec<(String, f32)>,
    }

    let mut pending: Vec<PendingCandidate> = Vec::new();
    let mut seen_mbids: std::collections::HashSet<String> = std::collections::HashSet::new();

    if !effective_seeds.is_empty() {
        let active_weights: Vec<usize> = (0..effective_seeds.len())
            .map(|i| ARTIST_WEIGHT_SLOTS.get(i).copied().unwrap_or(2))
            .collect();
        let total_weight: usize = active_weights.iter().sum();
        let mut remaining_recs = total_recs;
        let mut deficit = 0usize;

        for (index, seed_artist) in effective_seeds.iter().enumerate() {
            let sample_title = config
                .active_artist
                .as_deref()
                .filter(|a| artists_match(a, seed_artist))
                .and(config.active_song_title.as_deref())
                .or_else(|| library.sample_title_for_artist(seed_artist));

            let profile = match resolve_artist_profile(
                seed_artist,
                sample_title,
                &mut profile_cache,
                &mut limiter,
            ) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Failed to resolve artist profile for '{}': {}", seed_artist, e);
                    last_error = Some(e);
                    if remaining_recs > 0 {
                        let weight = active_weights[index];
                        let target_slot = if index == active_weights.len() - 1 {
                            remaining_recs
                        } else {
                            (total_recs as f64 * (weight as f64 / total_weight as f64)).round()
                                as usize
                        };
                        deficit += (target_slot + deficit).min(remaining_recs);
                    }
                    continue;
                }
            };

            if !profile.tags.is_empty() {
                playlist_profile.merge_profile(&TagProfile::from_weighted_pairs(&profile.tags), 1.0);
            }

            if remaining_recs == 0 {
                continue;
            }
            let Some(seed_mbid) = profile.mbid else {
                let weight = active_weights[index];
                let target_slot = if index == active_weights.len() - 1 {
                    remaining_recs
                } else {
                    (total_recs as f64 * (weight as f64 / total_weight as f64)).round() as usize
                };
                deficit += (target_slot + deficit).min(remaining_recs);
                continue;
            };

            let weight = active_weights[index];
            let mut target_slot = if index == active_weights.len() - 1 {
                remaining_recs
            } else {
                (total_recs as f64 * (weight as f64 / total_weight as f64)).round() as usize
            };
            target_slot = (target_slot + deficit).min(remaining_recs);

            if restricted {
                let mut catalog = match fetch_top_recordings_for_artist(&seed_mbid, &mut lb_limiter)
                {
                    Ok(list) => list,
                    Err(e) => {
                        warn!("ListenBrainz top recordings error for '{}': {}", seed_artist, e);
                        last_error = Some(e);
                        Vec::new()
                    }
                };
                if catalog.is_empty() {
                    match fetch_mb_artist_recordings_fallback(&seed_mbid, &mut limiter) {
                        Ok(mb_list) => catalog = mb_list,
                        Err(e) => {
                            warn!("MusicBrainz recording browse error for '{}': {}", seed_artist, e);
                            last_error = Some(e);
                        }
                    }
                }
                let mut artist_pending: Vec<PendingCandidate> = catalog
                    .into_iter()
                    .filter(|r| {
                        let first_artist = r.artists.first().map(String::as_str).unwrap_or(seed_artist);
                        !library.contains(first_artist, &r.title)
                            && seen_mbids.insert(r.recording_mbid.clone())
                    })
                    .map(|r| PendingCandidate {
                        recording_mbid: r.recording_mbid,
                        source_artist: seed_artist.clone(),
                        source_kind: RecommendationSource::DirectArtist,
                        listen_count: r.listen_count,
                        fallback_artists: r.artists,
                        fallback_title: r.title,
                        fallback_album: r.album,
                        fallback_duration_ms: r.duration_ms,
                        fallback_tags: r.tags,
                    })
                    .collect();

                artist_pending.shuffle(&mut rng);
                let taken = artist_pending.len().min(target_slot);
                artist_pending.truncate(taken);
                pending.extend(artist_pending);
                remaining_recs = remaining_recs.saturating_sub(taken);
                deficit = target_slot.saturating_sub(taken);
            } else {
                let lb_seeds = match fetch_lb_radio_for_artist(
                    &seed_mbid,
                    effective_mode,
                    5,
                    4,
                    pop_begin,
                    pop_end,
                    &mut lb_limiter,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("ListenBrainz radio error for '{}': {}", seed_artist, e);
                        last_error = Some(e);
                        deficit += target_slot;
                        continue;
                    }
                };
                if lb_seeds.is_empty() {
                    deficit += target_slot;
                    continue;
                }
                let mut artist_pending: Vec<PendingCandidate> = lb_seeds
                    .into_iter()
                    .filter(|s| seen_mbids.insert(s.recording_mbid.clone()))
                    .map(|s| PendingCandidate {
                        recording_mbid: s.recording_mbid,
                        source_artist: seed_artist.clone(),
                        source_kind: RecommendationSource::SimilarArtist,
                        listen_count: s.listen_count,
                        fallback_artists: Vec::new(),
                        fallback_title: String::new(),
                        fallback_album: None,
                        fallback_duration_ms: None,
                        fallback_tags: Vec::new(),
                    })
                    .collect();
                artist_pending.shuffle(&mut rng);
                let taken = artist_pending.len().min(target_slot);
                artist_pending.truncate(taken);
                pending.extend(artist_pending);
                remaining_recs = remaining_recs.saturating_sub(taken);
                deficit = target_slot.saturating_sub(taken);
            }
        }
    }

    if !raw_seed_tags.is_empty() {
        let tag_label = format!("Tag: {}", raw_seed_tags[0]);
        match fetch_lb_radio_for_tags(
            &raw_seed_tags,
            pop_begin,
            pop_end,
            (total_recs as u32).max(25),
            &mut lb_limiter,
        ) {
            Ok(tag_mbids) => {
                for mbid in tag_mbids {
                    if seen_mbids.insert(mbid.clone()) {
                        pending.push(PendingCandidate {
                            recording_mbid: mbid,
                            source_artist: tag_label.clone(),
                            source_kind: RecommendationSource::TagRadio,
                            listen_count: None,
                            fallback_artists: Vec::new(),
                            fallback_title: String::new(),
                            fallback_album: None,
                            fallback_duration_ms: None,
                            fallback_tags: Vec::new(),
                        });
                    }
                }
            }
            Err(e) => {
                warn!("ListenBrainz tag radio error: {}", e);
                last_error = Some(e);
            }
        }
    }

    if let Err(e) = save_artist_profile_cache(profile_cache_path, &profile_cache) {
        warn!("Failed to save artist profile cache: {}", e);
    }

    let mbids: Vec<String> = pending.iter().map(|p| p.recording_mbid.clone()).collect();
    let meta_map = match fetch_recording_metadata_batch(&mbids, &mut lb_limiter) {
        Ok(m) => m,
        Err(e) => {
            warn!("ListenBrainz metadata batch error: {}", e);
            last_error = Some(e);
            HashMap::new()
        }
    };

    let mut candidates: Vec<RecommendedTrack> = Vec::new();
    for item in pending {
        if let Some(meta) = meta_map.get(&item.recording_mbid) {
            let duplicate = meta
                .artists
                .iter()
                .any(|a| library.contains(a, &meta.title));
            if duplicate {
                continue;
            }
            let tags = if !meta.tags.is_empty() {
                meta.tags.clone()
            } else {
                item.fallback_tags
            };
            candidates.push(RecommendedTrack {
                artists: meta.artists.clone(),
                title: meta.title.clone(),
                source_artist: item.source_artist,
                recording_mbid: Some(item.recording_mbid),
                video_id: None,
                album: meta.album.clone().or(item.fallback_album),
                duration_ms: meta.duration_ms.or(item.fallback_duration_ms),
                listen_count: item.listen_count,
                tags,
                source_kind: item.source_kind,
            });
        } else if !item.fallback_artists.is_empty() && !item.fallback_title.is_empty() {
            let duplicate = item
                .fallback_artists
                .iter()
                .any(|a| library.contains(a, &item.fallback_title));
            if !duplicate {
                candidates.push(RecommendedTrack {
                    artists: item.fallback_artists,
                    title: item.fallback_title,
                    source_artist: item.source_artist,
                    recording_mbid: Some(item.recording_mbid),
                    video_id: None,
                    album: item.fallback_album,
                    duration_ms: item.fallback_duration_ms,
                    listen_count: item.listen_count,
                    tags: item.fallback_tags,
                    source_kind: item.source_kind,
                });
            }
        }
    }

    if candidates.is_empty()
        && let Some(err) = last_error
    {
        return Err(err);
    }

    debug!("Generated {} enriched recommendation candidates", candidates.len());
    candidates.shuffle(&mut rng);
    Ok(RecommendationBatch {
        tracks: candidates,
        playlist_profile,
        seed_artists: effective_seeds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_song_name_with_and_without_artists() {
        let track_with_artist = RecommendedTrack {
            artists: vec!["Daft Punk".to_string()],
            title: "Get Lucky".to_string(),
            source_artist: "Search".to_string(),
            recording_mbid: None,
            video_id: Some("123".to_string()),
            ..Default::default()
        };
        assert_eq!(track_with_artist.song_name(), "Daft Punk - Get Lucky");

        let track_no_artist = RecommendedTrack {
            artists: vec![],
            title: "Solo Track".to_string(),
            source_artist: "URL".to_string(),
            recording_mbid: None,
            video_id: Some("456".to_string()),
            ..Default::default()
        };
        assert_eq!(track_no_artist.song_name(), "Solo Track");
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(
            sanitize_filename("Artist / Name : Track * Title ? \"Quote\" <bracket> | test"),
            "Artist _ Name _ Track _ Title _ _Quote_ _bracket_ _ test"
        );
    }

    #[test]
    fn test_artists_match_diacritics() {
        assert!(artists_match("ÊMIA", "EMIA"));
        assert!(artists_match("emia", "ÊMIA"));
        assert!(artists_match("Beyoncé", "Beyonce"));
        assert!(artists_match("Motörhead", "Motorhead"));
        assert!(!artists_match("Duumu", "EMIA"));
    }

    #[test]
    fn test_recommended_track_top_tags_sorted_slice() {
        let track = RecommendedTrack {
            artists: vec!["Daft Punk".to_string()],
            title: "Voyager".to_string(),
            source_artist: "Daft Punk".to_string(),
            tags: vec![
                ("electronic".to_string(), 0.9),
                ("french house".to_string(), 0.7),
                ("disco".to_string(), 0.4),
            ],
            ..Default::default()
        };
        assert_eq!(
            track.top_tags(2),
            vec!["electronic".to_string(), "french house".to_string()]
        );
    }

    #[test]
    fn test_artist_profile_cache_migrates_legacy_mbid_cache_and_respects_ttl() {
        let root = std::env::temp_dir().join(format!("retro_test_artist_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let legacy = root.join("mbid_cache.json");
        let profile_path = root.join("artist_profile_cache.json");
        std::fs::write(
            &legacy,
            r#"{"Daft Punk": "056e4f3e-d505-4dad-8ec1-d04f521cbb56", "Unknown": null}"#,
        )
        .unwrap();

        let cache = load_artist_profile_cache(&profile_path, Some(&legacy));
        assert_eq!(
            cache.get("daft punk").and_then(|c| c.mbid.as_deref()),
            Some("056e4f3e-d505-4dad-8ec1-d04f521cbb56")
        );
        assert_eq!(cache.get("daft punk").unwrap().fetched_at_unix, 0);
        assert_eq!(cache.get("unknown").unwrap().mbid, None);

        save_artist_profile_cache(&profile_path, &cache).unwrap();
        let reloaded = load_artist_profile_cache(&profile_path, Some(&legacy));
        assert_eq!(reloaded.len(), cache.len());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_mbid_homonym_disambiguation_and_artist_tags_parsing() {
        let json = r#"{
            "artists": [
                { "id": "wrong-id", "name": "Solas", "score": 100, "disambiguation": "Irish traditional band" },
                { "id": "right-id", "name": "Solas", "score": 98, "disambiguation": "Electronic project" }
            ]
        }"#;
        let parsed: MbArtistSearchResponse = serde_json::from_str(json).unwrap();
        let best = pick_best_artist_candidate(&parsed.artists, "Solas", &["right-id".to_string()]).unwrap();
        assert_eq!(best.id, "right-id");

        let detail_json = r#"{
            "id": "right-id",
            "genres": [{ "name": "electronic", "count": 5 }],
            "tags": [{ "name": "ambient", "count": 3 }, { "name": "seen live", "count": 10 }]
        }"#;
        let detail: MbArtistDetailResponse = serde_json::from_str(detail_json).unwrap();
        let profile = mb_detail_to_tag_profile(&detail);
        assert!(profile.top_tags(5).contains(&"electronic".to_string()));
        assert!(profile.top_tags(5).contains(&"ambient".to_string()));
        assert!(!profile.top_tags(5).contains(&"seen live".to_string()));
    }

    #[test]
    fn test_parse_listenbrainz_multi_source_and_metadata_inc_tags_payloads() {
        let artist_radio_json = r#"{
            "056e4f3e-d505-4dad-8ec1-d04f521cbb56": [
                {
                    "recording_mbid": "f1a6a40f-78f5-4918-968d-f64363bae94c",
                    "similar_artist_mbid": "056e4f3e-d505-4dad-8ec1-d04f521cbb56",
                    "similar_artist_name": "Daft Punk",
                    "total_listen_count": 2589138
                }
            ]
        }"#;
        let artist_seeds = parse_lb_radio_artist_response(artist_radio_json).unwrap();
        assert_eq!(artist_seeds.len(), 1);
        assert_eq!(artist_seeds[0].listen_count, Some(2589138));
        assert_eq!(artist_seeds[0].similar_artist_name, "Daft Punk");

        let tag_radio_json = r#"[
            {"percent": 85.5, "recording_mbid": "9d8d0aa9-fe0c-45a5-9134-3393a69b7152", "source": "artist", "tag_count": 10}
        ]"#;
        let tag_mbids = parse_lb_radio_tags_response(tag_radio_json).unwrap();
        assert_eq!(tag_mbids, vec!["9d8d0aa9-fe0c-45a5-9134-3393a69b7152".to_string()]);

        let top_recs_json = r#"[
            {
                "artist_name": "Daft Punk",
                "artists": [{"artist_credit_name": "Daft Punk", "artist_mbid": "056e4f3e", "join_phrase": ""}],
                "length": 224293,
                "recording_mbid": "f1a6a40f-78f5-4918-968d-f64363bae94c",
                "recording_name": "Harder, Better, Faster, Stronger",
                "release_name": "Discovery",
                "tags": [{"count": 3, "genre_mbid": "5acda04e", "tag": "french house"}],
                "total_listen_count": 2589138
            }
        ]"#;
        let top_recs = parse_top_recordings_response(top_recs_json).unwrap();
        assert_eq!(top_recs[0].duration_ms, Some(224293));
        assert_eq!(top_recs[0].album.as_deref(), Some("Discovery"));

        let meta_batch_json = r#"{
            "9d8d0aa9-fe0c-45a5-9134-3393a69b7152": {
                "artist": {
                    "name": "Faithless",
                    "artists": [{"name": "Faithless", "artist_mbid": "23d9d74d", "join_phrase": ""}]
                },
                "recording": { "name": "Thank You", "length": 560000 },
                "release": { "name": "Sunday 8pm", "year": 1999 },
                "tag": {
                    "recording": [{"count": 2, "genre_mbid": "45eb1d9c", "tag": "trip hop"}],
                    "release_group": [{"count": 6, "genre_mbid": "2afc2320", "tag": "trance"}],
                    "artist": [{"count": 5, "genre_mbid": "45eb1d9c", "tag": "trip-hop"}]
                }
            }
        }"#;
        let meta = parse_recording_metadata_batch(meta_batch_json).unwrap();
        let entry = &meta["9d8d0aa9-fe0c-45a5-9134-3393a69b7152"];
        assert_eq!(entry.artists, vec!["Faithless".to_string()]);
        assert_eq!(entry.title, "Thank You");
        assert_eq!(entry.album.as_deref(), Some("Sunday 8pm"));
        assert_eq!(entry.duration_ms, Some(560000));
        let top_tags: Vec<&str> = entry.tags.iter().map(|(t, _)| t.as_str()).collect();
        assert!(top_tags.contains(&"triphop"));
        assert!(top_tags.contains(&"trance"));
    }

    #[test]
    fn test_parse_mb_recording_lookup_extracts_mbid_and_duration() {
        let json = r#"{
            "recordings": [{
                "id": "rec-mbid-123",
                "title": "Nightcall",
                "score": 98,
                "length": 258000,
                "artist-credit": [{"name": "Kavinsky"}],
                "releases": [{"title": "OutRun"}]
            }]
        }"#;
        let parsed: MbRecordingResponse = serde_json::from_str(json).unwrap();
        let best = parsed.recordings.into_iter().next().unwrap();
        let resolved = resolve_mb_recording_entry(best).unwrap();
        assert_eq!(resolved.artists, vec!["Kavinsky".to_string()]);
        assert_eq!(resolved.title, "Nightcall");
        assert_eq!(resolved.album.as_deref(), Some("OutRun"));
        assert_eq!(resolved.recording_mbid.as_deref(), Some("rec-mbid-123"));
        assert_eq!(resolved.duration_ms, Some(258_000));
    }

    #[test]
    #[ignore]
    fn test_diagnose_real_playlist_recommendations() {
        let config = crate::configuration::CONFIGURATION.read().unwrap();
        let playlist_path = crate::configuration::load_last_playlist()
            .filter(|p| !p.is_empty())
            .or_else(|| {
                if !config.songs_directory.is_empty() {
                    Some(config.songs_directory.clone())
                } else {
                    config.song_directories.first().cloned()
                }
            })
            .expect("No configured playlist found on machine");

        let listenbrainz_mode = config.streaming.listenbrainz_mode.clone();
        let recommendations_per_fetch = config.streaming.recommendations_per_fetch;
        drop(config);

        println!("=== REAL PLAYLIST DIAGNOSTIC ===");
        println!("Playlist path: {}", playlist_path);
        println!("listenbrainz_mode: {}, recommendations_per_fetch: {}", listenbrainz_mode, recommendations_per_fetch);

        let mut player = crate::player::PlayerSession::default();
        player.load_playlist(&playlist_path);
        println!("Loaded songs count: {}", player.songs.len());
        for (i, key) in player.songs.keys().take(10).enumerate() {
            println!("  Sample song[{}]: {}", i, key);
        }

        let library = LibraryIndex::from_song_keys(&player.songs);
        println!("Parsed artist_count: {}", library.artist_count());
        let seed_artists = library.seed_artists(10);
        println!("Top 10 seed_artists: {:?}", seed_artists);

        let real_cache_path = crate::PROJECT_DIRECTORY.data_dir().join("mbid_cache.json");
        println!("Real MBID cache path: {:?} (exists={})", real_cache_path, real_cache_path.exists());
        let mut mbid_cache = load_mbid_cache(&real_cache_path);
        println!("MBID cache entries: {}", mbid_cache.len());

        let mut limiter = MbRateLimiter::new();
        for (idx, artist) in seed_artists.iter().enumerate() {
            let cached_state = mbid_cache.get(artist).cloned();
            println!("\n--- Seed Artist #{}: '{}' (in_cache={:?}) ---", idx + 1, artist, cached_state);
            let mbid_res = resolve_artist_mbid(artist, &mut mbid_cache, &mut limiter);
            println!("  resolve_artist_mbid -> {:?}", mbid_res);

            let Ok(Some(seed_mbid)) = mbid_res else {
                continue;
            };

            let lb_url = format!("https://api.listenbrainz.org/1/lb-radio/artist/{}", seed_mbid);
            let lb_resp = crate::streaming::http::http_agent()
                .get(&lb_url)
                .set("User-Agent", USER_AGENT)
                .query("mode", &listenbrainz_mode)
                .query("max_similar_artists", "5")
                .query("max_recordings_per_artist", "3")
                .query("pop_begin", "0")
                .query("pop_end", "100")
                .call();

            match lb_resp {
                Ok(resp) => {
                    let status = resp.status();
                    let rem = resp.header("X-RateLimit-Remaining").map(|s| s.to_string());
                    let reset = resp.header("X-RateLimit-Reset-In").map(|s| s.to_string());
                    let body_str = resp.into_string().unwrap_or_default();
                    println!(
                        "  LB Radio HTTP {} (RateLimit-Remaining={:?}, Reset-In={:?}, body_len={})",
                        status, rem, reset, body_str.len()
                    );
                    if body_str.len() <= 200 {
                        println!("  LB Radio raw body: {}", body_str);
                    }
                    if let Ok(parsed) = serde_json::from_str::<LbRadioArtistResponse>(&body_str) {
                        let mbids: Vec<String> = parsed
                            .values()
                            .flat_map(|v| v.iter().filter_map(|e| e.recording_mbid.clone()))
                            .collect();
                        println!("  LB Radio parsed {} recording MBIDs", mbids.len());
                        if !mbids.is_empty() {
                            let joined = mbids.join(",");
                            let meta_resp = crate::streaming::http::http_agent()
                                .get("https://api.listenbrainz.org/1/metadata/recording/")
                                .set("User-Agent", USER_AGENT)
                                .query("recording_mbids", &joined)
                                .query("inc", "artist")
                                .call();
                            match meta_resp {
                                Ok(mresp) => {
                                    let mstatus = mresp.status();
                                    let mrem = mresp.header("X-RateLimit-Remaining").map(|s| s.to_string());
                                    let mreset = mresp.header("X-RateLimit-Reset-In").map(|s| s.to_string());
                                    let mbody = mresp.into_string().unwrap_or_default();
                                    println!(
                                        "  LB Metadata HTTP {} (RateLimit-Remaining={:?}, Reset-In={:?}, body_len={})",
                                        mstatus, mrem, mreset, mbody.len()
                                    );
                                    if let Ok(titles) = serde_json::from_str::<RecordingMetadataResponse>(&mbody) {
                                        let mut resolved = 0usize;
                                        let mut unowned = 0usize;
                                        for entry in titles.values() {
                                            let a = entry.artist.as_ref().map(|x| x.name.as_str()).or(entry.artist_name.as_deref());
                                            let t = entry.recording.as_ref().map(|x| x.name.as_str()).or(entry.recording_name.as_deref()).or(entry.track_name.as_deref());
                                            if let (Some(a), Some(t)) = (a, t) {
                                                resolved += 1;
                                                if !library.contains(a, t) {
                                                    unowned += 1;
                                                }
                                            }
                                        }
                                        println!("  LB Metadata entries={}, resolved_artist_title={}, unowned={}", titles.len(), resolved, unowned);
                                    } else {
                                        println!("  LB Metadata JSON parse failed! sample={}", &mbody[..mbody.len().min(300)]);
                                    }
                                }
                                Err(e) => println!("  LB Metadata HTTP ERROR: {:?}", e),
                            }
                        }
                    } else {
                        println!("  LB Radio JSON parse FAILED! sample={}", &body_str[..body_str.len().min(300)]);
                    }
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let rem = resp.header("X-RateLimit-Remaining").map(|s| s.to_string());
                    let reset = resp.header("X-RateLimit-Reset-In").map(|s| s.to_string());
                    let retry = resp.header("Retry-After").map(|s| s.to_string());
                    let body = resp.into_string().unwrap_or_default();
                    println!(
                        "  LB Radio HTTP ERROR status={} (Remaining={:?}, Reset={:?}, Retry-After={:?}) body={}",
                        code, rem, reset, retry, body
                    );
                }
                Err(e) => {
                    println!("  LB Radio TRANSPORT ERROR: {:?}", e);
                }
            }
        }

        // Now simulate 5 consecutive generate_recommendations runs using a temp copy of mbid_cache
        let temp_cache = std::env::temp_dir().join(format!("retro_diag_mbid_{}.json", std::process::id()));
        if real_cache_path.exists() {
            let _ = std::fs::copy(&real_cache_path, &temp_cache);
        }
        let snapshot = StreamingConfigSnapshot {
            recommendations_per_fetch,
            pool_size: recommendations_per_fetch.max(40),
            listenbrainz_mode,
            ..Default::default()
        };
        println!("\n=== SIMULATING 5 CONSECUTIVE generate_recommendations() CALLS (2s gap) ===");
        for run in 1..=5 {
            let start = Instant::now();
            let res = generate_recommendations(&library, &library.seed_artists(8), &snapshot, &temp_cache, None);
            match &res {
                Ok(batch) => {
                    println!("Run #{}: OK -> {} tracks in {:?}", run, batch.tracks.len(), start.elapsed());
                    assert!(!batch.tracks.is_empty(), "Expected non-empty recommendations on run #{}", run);
                }
                Err(e) => {
                    println!("Run #{}: ERR -> {} in {:?}", run, e, start.elapsed());
                    panic!("Expected Ok recommendations on run #{}, got Err: {}", run, e);
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        let _ = std::fs::remove_file(&temp_cache);
    }
}
