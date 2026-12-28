use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use super::http::{USER_AGENT, http_agent};

const REQUEST_TIMEOUT_SECS: u64 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SyncGranularity {
    Plain = 0,
    Sentence = 1,
    Word = 2,
    Syllable = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedUnit {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    /// Granular sub-units: per-word or per-syllable timings
    pub sub_units: Vec<TimedUnit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlignProvenance {
    AiFromPlain,
    AiFromSentence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackLyrics {
    pub artist: String,
    pub title: String,
    pub granularity: SyncGranularity,
    pub is_instrumental: bool,
    pub lines: Vec<LyricLine>,
    pub plain_text: String,
    pub source: String,
    pub offset_ms: i64,
    pub align_source: Option<AlignProvenance>,
    pub offset_checked: bool,
}

impl TrackLyrics {
    /// Serializes lyrics into the Enhanced LRC (ELRC) format.
    /// Standard players see standard `[mm:ss.xx] Line` format.
    /// Karaoke / word-sync players parse inline `<mm:ss.xx>` word tags.
    pub fn to_elrc_string(&self) -> String {
        if self.is_instrumental {
            return "[00:00.00] ♪ Instrumental ♪\n".to_string();
        }

        if self.lines.is_empty() {
            return self.plain_text.clone();
        }

        let mut out = String::new();
        if let Some(prov) = self.align_source {
            let tag = match prov {
                AlignProvenance::AiFromPlain => "ai_plain",
                AlignProvenance::AiFromSentence => "ai_sentence",
            };
            out.push_str(&format!("[x-align-source:{}]\n", tag));
        }
        if self.offset_checked {
            out.push_str("[x-align-offset:checked]\n");
        }
        if self.offset_ms != 0 {
            out.push_str(&format!("[offset:{}]\n", self.offset_ms));
        }

        for line in &self.lines {
            let line_tag = format_ms(line.start_ms);
            if self.granularity >= SyncGranularity::Word && !line.sub_units.is_empty() {
                out.push_str(&format!("[{}] ", line_tag));
                let mut prev_ended_ws = true;
                for unit in &line.sub_units {
                    if !prev_ended_ws && !unit.text.starts_with(char::is_whitespace) {
                        out.push(' ');
                    }
                    let unit_tag = format_ms(unit.start_ms);
                    out.push_str(&format!("<{}>{}", unit_tag, unit.text));
                    prev_ended_ws = unit.text.ends_with(char::is_whitespace);
                }
                out.push('\n');
            } else {
                out.push_str(&format!("[{}] {}\n", line_tag, line.text));
            }
        }

        out
    }
}

/// Formats milliseconds into the standard `mm:ss.xx` timecode.
pub fn format_ms(ms: u64) -> String {
    let minutes = ms / 60_000;
    let seconds = (ms % 60_000) / 1000;
    let hundredths = (ms % 1000) / 10;
    format!("{:02}:{:02}.{:02}", minutes, seconds, hundredths)
}

/// Parses a timecode string like `[01:23.45]` or `01:23.45` into milliseconds.
pub fn parse_lrc_timestamp(s: &str) -> Option<u64> {
    let trimmed = s
        .trim()
        .trim_matches(|c| c == '[' || c == ']' || c == '<' || c == '>');
    let (min_str, sec_str) = trimmed.split_once(':')?;
    let minutes: u64 = min_str.parse().ok()?;

    let (secs_str, frac_str) = if let Some((s, f)) = sec_str.split_once('.') {
        (s, f)
    } else {
        (sec_str, "0")
    };
    let seconds: u64 = secs_str.parse().ok()?;
    let millis: u64 = match frac_str.len() {
        1 => frac_str.parse::<u64>().ok()? * 100,
        2 => frac_str.parse::<u64>().ok()? * 10,
        3 => frac_str.parse::<u64>().ok()?,
        _ => frac_str[..3].parse::<u64>().ok()?,
    };
    Some(minutes * 60_000 + seconds * 1000 + millis)
}

fn apply_offset(ts: u64, offset_ms: i64) -> u64 {
    (ts as i64 - offset_ms).max(0) as u64
}

fn normalize_word_spacing(raw: &str) -> String {
    let mut s = raw.to_string();
    while s.ends_with("  ") {
        s.pop();
    }
    s
}

/// Computes end timestamps for lines and word sub-units in sorted order.
pub fn finalize_line_timings(lines: &mut Vec<LyricLine>, duration_ms: Option<u64>) {
    lines.sort_by_key(|l| l.start_ms);
    let len = lines.len();
    for i in 0..len {
        let next_start = if i + 1 < len {
            lines[i + 1].start_ms.max(lines[i].start_ms + 100)
        } else {
            duration_ms
                .unwrap_or(lines[i].start_ms + 4000)
                .max(lines[i].start_ms + 1000)
        };
        lines[i].end_ms = next_start;

        let sub_len = lines[i].sub_units.len();
        for j in 0..sub_len {
            let unit_start = lines[i].sub_units[j].start_ms;
            let unit_end = if j + 1 < sub_len {
                lines[i].sub_units[j + 1].start_ms.max(unit_start + 30)
            } else {
                next_start.min(unit_start + 2000).max(unit_start + 60)
            };
            lines[i].sub_units[j].end_ms = unit_end;
        }
    }
}

/// Parses a standard or enhanced LRC text into structured `LyricLine`s.
pub fn parse_lrc_text(content: &str) -> Vec<LyricLine> {
    let mut offset_ms: i64 = 0;
    let mut raw_entries: Vec<(u64, &str)> = Vec::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(inner) = trimmed
            .strip_prefix("[offset:")
            .and_then(|s| s.strip_suffix(']'))
        {
            if let Ok(parsed) = inner.trim().parse::<i64>() {
                offset_ms = parsed;
            }
            continue;
        }

        let mut rest = trimmed;
        let mut line_timestamps = Vec::new();
        while rest.starts_with('[') {
            if let Some(close_idx) = rest.find(']') {
                let tag = &rest[1..close_idx];
                if let Some(ts) = parse_lrc_timestamp(tag) {
                    line_timestamps.push(ts);
                    rest = &rest[close_idx + 1..];
                    continue;
                }
            }
            break;
        }
        if line_timestamps.is_empty() {
            continue;
        }

        let body = rest.trim();
        for ts in line_timestamps {
            raw_entries.push((ts, body));
        }
    }

    let mut lines = Vec::with_capacity(raw_entries.len());
    for (raw_line_ts, after_tag) in raw_entries {
        let start_ms = apply_offset(raw_line_ts, offset_ms);
        let mut sub_units = Vec::new();
        let mut text_buf = String::new();
        let mut remaining = after_tag;

        while let Some(open) = remaining.find('<') {
            let prefix = &remaining[..open];
            if !prefix.is_empty() {
                text_buf.push_str(&normalize_word_spacing(prefix));
            }
            if let Some(close) = remaining[open..].find('>') {
                let tag_content = &remaining[open + 1..open + close];
                let word_start_raw = parse_lrc_timestamp(tag_content).unwrap_or(raw_line_ts);
                let word_start = apply_offset(word_start_raw, offset_ms);
                let rest = &remaining[open + close + 1..];
                let word_end_idx = rest.find('<').unwrap_or(rest.len());
                let word_text = normalize_word_spacing(&rest[..word_end_idx]);

                if !word_text.is_empty() {
                    text_buf.push_str(&word_text);
                    sub_units.push(TimedUnit {
                        text: word_text,
                        start_ms: word_start,
                        end_ms: word_start,
                    });
                }
                remaining = &rest[word_end_idx..];
            } else {
                break;
            }
        }

        let final_text = if !text_buf.is_empty() {
            text_buf.trim().to_string()
        } else {
            after_tag.to_string()
        };

        lines.push(LyricLine {
            text: final_text,
            start_ms,
            end_ms: start_ms,
            sub_units,
        });
    }

    finalize_line_timings(&mut lines, None);
    lines
}

fn is_instrumental_only(lines: &[LyricLine]) -> bool {
    if lines.len() != 1 {
        return false;
    }
    let normalized = lines[0].text.trim().to_ascii_lowercase();
    normalized == "♪ instrumental ♪" || normalized == "instrumental"
}

fn read_embedded_lyrics(audio_path: &std::path::Path) -> Option<String> {
    use lofty::file::TaggedFileExt;
    use lofty::probe::Probe;
    use lofty::tag::ItemKey;

    let tagged = Probe::open(audio_path).ok()?.read().ok()?;
    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag())
        && let Some(text) = tag.get_string(&ItemKey::Lyrics)
    {
        return Some(text.to_string());
    }
    for tag in tagged.tags() {
        if let Some(text) = tag.get_string(&ItemKey::Lyrics) {
            return Some(text.to_string());
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LocalLyricsQuality {
    Missing = 0,
    Instrumental = 1,
    Plain = 2,
    Sentence = 3,
    AiWordFromPlain = 4,
    AiWordFromSentence = 5,
    HumanWord = 6,
    HumanSyllable = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalLyricsState {
    pub quality: LocalLyricsQuality,
    pub offset_checked: bool,
}

pub fn parse_lrc_provenance(content: &str) -> (Option<AlignProvenance>, bool) {
    let mut align_source = None;
    let mut offset_checked = false;
    for line in content.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if lower == "[x-align-source:ai_plain]" {
            align_source = Some(AlignProvenance::AiFromPlain);
        } else if lower == "[x-align-source:ai_sentence]" {
            align_source = Some(AlignProvenance::AiFromSentence);
        } else if lower == "[x-align-offset:checked]" {
            offset_checked = true;
        }
    }
    (align_source, offset_checked)
}

pub fn apply_canonical_shift(lyrics: &mut TrackLyrics, shift_ms: i64) {
    for line in &mut lyrics.lines {
        line.start_ms = ((line.start_ms as i64) + shift_ms).max(0) as u64;
        line.end_ms = ((line.end_ms as i64) + shift_ms).max(line.start_ms as i64) as u64;
        for unit in &mut line.sub_units {
            unit.start_ms = ((unit.start_ms as i64) + shift_ms).max(0) as u64;
            unit.end_ms = ((unit.end_ms as i64) + shift_ms).max(unit.start_ms as i64) as u64;
        }
    }
    lyrics.offset_ms = 0;
    lyrics.offset_checked = true;
}

fn read_raw_local_lyrics(audio_path: &std::path::Path) -> Option<(String, &'static str)> {
    let parent = audio_path.parent().unwrap_or(std::path::Path::new("."));
    let stem = audio_path.file_stem()?.to_string_lossy();
    let subdir_lrc = parent.join("lyrics").join(format!("{}.lrc", stem));
    let sidecar_lrc = parent.join(format!("{}.lrc", stem));

    if let Ok(text) = std::fs::read_to_string(&subdir_lrc)
        && !text.trim().is_empty()
    {
        return Some((text, "lrc_subdir"));
    }
    if let Ok(text) = std::fs::read_to_string(&sidecar_lrc)
        && !text.trim().is_empty()
    {
        return Some((text, "lrc_sidecar"));
    }
    if let Some(text) = read_embedded_lyrics(audio_path)
        && !text.trim().is_empty()
    {
        return Some((text, "embedded_tag"));
    }
    None
}

pub fn inspect_local_lyrics_state(audio_path: &std::path::Path) -> LocalLyricsState {
    let Some((raw_content, _)) = read_raw_local_lyrics(audio_path) else {
        return LocalLyricsState {
            quality: LocalLyricsQuality::Missing,
            offset_checked: false,
        };
    };
    let (align_source, offset_checked) = parse_lrc_provenance(&raw_content);
    let lines = parse_lrc_text(&raw_content);
    if is_instrumental_only(&lines) {
        return LocalLyricsState {
            quality: LocalLyricsQuality::Instrumental,
            offset_checked: true,
        };
    }
    if lines.is_empty() {
        return LocalLyricsState {
            quality: LocalLyricsQuality::Plain,
            offset_checked: false,
        };
    }
    let has_words = lines.iter().any(|l| !l.sub_units.is_empty());
    let quality = if has_words {
        match align_source {
            Some(AlignProvenance::AiFromPlain) => LocalLyricsQuality::AiWordFromPlain,
            Some(AlignProvenance::AiFromSentence) => LocalLyricsQuality::AiWordFromSentence,
            None => LocalLyricsQuality::HumanWord,
        }
    } else {
        LocalLyricsQuality::Sentence
    };
    LocalLyricsState {
        quality,
        offset_checked,
    }
}

pub fn should_attempt_upgrade(state: LocalLyricsState, prefer_synced: bool) -> bool {
    match state.quality {
        LocalLyricsQuality::Missing => true,
        LocalLyricsQuality::Instrumental => false,
        LocalLyricsQuality::Plain
        | LocalLyricsQuality::Sentence
        | LocalLyricsQuality::AiWordFromPlain
        | LocalLyricsQuality::AiWordFromSentence => prefer_synced,
        LocalLyricsQuality::HumanWord | LocalLyricsQuality::HumanSyllable => false,
    }
}

pub fn is_strict_upgrade(existing: LocalLyricsState, fetched: &TrackLyrics) -> bool {
    match existing.quality {
        LocalLyricsQuality::Missing => true,
        LocalLyricsQuality::Instrumental => false,
        existing_q => {
            if fetched.is_instrumental {
                return false;
            }
            let target_q = match fetched.granularity {
                SyncGranularity::Plain => LocalLyricsQuality::Plain,
                SyncGranularity::Sentence => LocalLyricsQuality::Sentence,
                SyncGranularity::Word => match fetched.align_source {
                    Some(AlignProvenance::AiFromPlain) => LocalLyricsQuality::AiWordFromPlain,
                    Some(AlignProvenance::AiFromSentence) => LocalLyricsQuality::AiWordFromSentence,
                    None => LocalLyricsQuality::HumanWord,
                },
                SyncGranularity::Syllable => LocalLyricsQuality::HumanSyllable,
            };
            target_q > existing_q
                || (existing_q == LocalLyricsQuality::AiWordFromPlain
                    && target_q == LocalLyricsQuality::Sentence)
        }
    }
}

pub fn state_to_backfill_status(
    state: LocalLyricsState,
) -> Option<crate::streaming::cache::BackfillStatus> {
    use crate::streaming::cache::BackfillStatus;
    match state.quality {
        LocalLyricsQuality::Missing => Some(BackfillStatus::NotFound),
        LocalLyricsQuality::Plain => Some(BackfillStatus::Plain),
        LocalLyricsQuality::Sentence => Some(BackfillStatus::Sentence),
        LocalLyricsQuality::AiWordFromPlain => Some(BackfillStatus::AiFromPlain),
        LocalLyricsQuality::AiWordFromSentence => Some(BackfillStatus::AiFromSentence),
        LocalLyricsQuality::Instrumental
        | LocalLyricsQuality::HumanWord
        | LocalLyricsQuality::HumanSyllable => None,
    }
}

/// Loads local synced lyrics from companion `.lrc` files or embedded audio tags.
pub fn load_lyrics_for_track(
    audio_path: &std::path::Path,
    duration_ms: Option<u64>,
) -> Option<TrackLyrics> {
    let stem = audio_path.file_stem()?.to_string_lossy();
    let (raw_content, source) = read_raw_local_lyrics(audio_path)?;
    let (align_source, offset_checked) = parse_lrc_provenance(&raw_content);

    let mut lines = parse_lrc_text(&raw_content);
    if lines.is_empty() || is_instrumental_only(&lines) {
        return None;
    }
    finalize_line_timings(&mut lines, duration_ms);

    let has_words = lines.iter().any(|l| !l.sub_units.is_empty());
    let granularity = if has_words {
        SyncGranularity::Word
    } else {
        SyncGranularity::Sentence
    };

    Some(TrackLyrics {
        artist: String::new(),
        title: stem.to_string(),
        granularity,
        is_instrumental: false,
        lines,
        plain_text: String::new(),
        source: source.to_string(),
        offset_ms: 0,
        align_source,
        offset_checked,
    })
}

/// Loads local Plain or synced lyrics for local alignment / offset calibration catch-up.
pub fn load_local_lyrics_for_alignment(
    audio_path: &std::path::Path,
    duration_ms: Option<u64>,
) -> Option<(TrackLyrics, LocalLyricsState)> {
    let stem = audio_path.file_stem()?.to_string_lossy();
    let (raw_content, source) = read_raw_local_lyrics(audio_path)?;
    let state = inspect_local_lyrics_state(audio_path);
    if matches!(
        state.quality,
        LocalLyricsQuality::Missing | LocalLyricsQuality::Instrumental
    ) {
        return None;
    }

    let (align_source, offset_checked) = parse_lrc_provenance(&raw_content);
    let mut lines = parse_lrc_text(&raw_content);
    if lines.is_empty() {
        let plain_lines: Vec<String> = raw_content
            .lines()
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && !(l.starts_with('[') && l.ends_with(']') && l.contains(':'))
            })
            .map(ToString::to_string)
            .collect();
        if plain_lines.is_empty() {
            return None;
        }
        return Some((
            TrackLyrics {
                artist: String::new(),
                title: stem.to_string(),
                granularity: SyncGranularity::Plain,
                is_instrumental: false,
                lines: Vec::new(),
                plain_text: plain_lines.join("\n"),
                source: source.to_string(),
                offset_ms: 0,
                align_source,
                offset_checked,
            },
            state,
        ));
    }

    finalize_line_timings(&mut lines, duration_ms);
    let has_words = lines.iter().any(|l| !l.sub_units.is_empty());
    let plain_text = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Some((
        TrackLyrics {
            artist: String::new(),
            title: stem.to_string(),
            granularity: if has_words {
                SyncGranularity::Word
            } else {
                SyncGranularity::Sentence
            },
            is_instrumental: false,
            lines,
            plain_text,
            source: source.to_string(),
            offset_ms: 0,
            align_source,
            offset_checked,
        },
        state,
    ))
}

// ============================================================================
// LRCLIB Provider
// ============================================================================

#[derive(Debug, Deserialize)]
struct LrclibRecord {
    #[serde(default)]
    pub instrumental: bool,
    #[serde(rename = "plainLyrics")]
    pub plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics")]
    pub synced_lyrics: Option<String>,
}

/// Queries LRCLIB's exact get endpoint.
fn fetch_lrclib_get(
    artist: &str,
    title: &str,
    album: Option<&str>,
    duration: Option<f64>,
) -> Option<TrackLyrics> {
    let mut req = http_agent()
        .get("https://lrclib.net/api/get")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .query("artist_name", artist)
        .query("track_name", title);

    if let Some(alb) = album {
        req = req.query("album_name", alb);
    }
    if let Some(dur) = duration {
        let dur_rounded = format!("{:.0}", dur);
        req = req.query("duration", &dur_rounded);
    }

    let resp: LrclibRecord = req.call().ok()?.into_json().ok()?;
    lrclib_record_to_track_lyrics(resp, artist, title)
}

/// Queries LRCLIB's search endpoint as a fallback.
fn fetch_lrclib_search(artist: &str, title: &str) -> Option<TrackLyrics> {
    let query = format!("{} {}", artist, title);
    let resp: Vec<LrclibRecord> = http_agent()
        .get("https://lrclib.net/api/search")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .query("q", &query)
        .call()
        .ok()?
        .into_json()
        .ok()?;

    for record in resp {
        if let Some(track) = lrclib_record_to_track_lyrics(record, artist, title) {
            return Some(track);
        }
    }

    None
}

fn lrclib_record_to_track_lyrics(
    record: LrclibRecord,
    artist: &str,
    title: &str,
) -> Option<TrackLyrics> {
    if record.instrumental {
        return Some(TrackLyrics {
            artist: artist.to_string(),
            title: title.to_string(),
            granularity: SyncGranularity::Sentence,
            is_instrumental: true,
            lines: Vec::new(),
            plain_text: "♪ Instrumental ♪".to_string(),
            source: "lrclib".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        });
    }

    if let Some(synced) = record.synced_lyrics {
        let lines = parse_lrc_text(&synced);
        let has_words = lines.iter().any(|l| !l.sub_units.is_empty());
        let granularity = if has_words {
            SyncGranularity::Word
        } else {
            SyncGranularity::Sentence
        };

        return Some(TrackLyrics {
            artist: artist.to_string(),
            title: title.to_string(),
            granularity,
            is_instrumental: false,
            lines,
            plain_text: record.plain_lyrics.unwrap_or_default(),
            source: "lrclib".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        });
    }

    if let Some(plain) = record.plain_lyrics {
        if !plain.trim().is_empty() {
            return Some(TrackLyrics {
                artist: artist.to_string(),
                title: title.to_string(),
                granularity: SyncGranularity::Plain,
                is_instrumental: false,
                lines: Vec::new(),
                plain_text: plain,
                source: "lrclib".to_string(),
                offset_ms: 0,
                align_source: None,
                offset_checked: false,
            });
        }
    }

    None
}

// ============================================================================
// Lrcmux Provider (YouTube Music / Deezer / KuGou / NetEase / Genius Aggregator)
// ============================================================================

#[derive(Debug, Deserialize)]
struct LrcmuxResponse {
    #[serde(default)]
    pub meta: Option<LrcmuxMeta>,
    #[serde(default)]
    pub lines: Option<Vec<LrcmuxLineItem>>,
    #[serde(default)]
    pub plain: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxMeta {
    #[serde(default)]
    pub level: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxLineItem {
    pub text: String,
    #[serde(default)]
    pub start: Option<u64>,
    #[serde(default)]
    pub end: Option<u64>,
    #[serde(default)]
    pub words: Option<Vec<LrcmuxWordItem>>,
}

#[derive(Debug, Deserialize)]
struct LrcmuxWordItem {
    pub text: String,
    pub start: u64,
    #[serde(default)]
    pub end: Option<u64>,
}

fn lrcmux_response_to_track_lyrics(
    resp: LrcmuxResponse,
    artist: &str,
    title: &str,
) -> Option<TrackLyrics> {
    let level = resp
        .meta
        .as_ref()
        .and_then(|m| m.level.as_deref())
        .unwrap_or("");
    let is_plain_meta = level.eq_ignore_ascii_case("plain");

    if let Some(line_items) = resp.lines.filter(|items| !items.is_empty()) {
        if !is_plain_meta && line_items.iter().any(|item| item.start.is_some()) {
            let is_word_level = level.eq_ignore_ascii_case("word");
            let mut lines = Vec::new();
            let mut plain_accum = String::new();

            for item in line_items {
                let Some(start_ms) = item.start else {
                    continue;
                };
                let mut sub_units = Vec::new();
                if let Some(words) = item.words {
                    for w in words {
                        sub_units.push(TimedUnit {
                            text: w.text,
                            start_ms: w.start,
                            end_ms: w.end.unwrap_or(w.start),
                        });
                    }
                }

                plain_accum.push_str(&item.text);
                plain_accum.push('\n');

                lines.push(LyricLine {
                    text: item.text,
                    start_ms,
                    end_ms: item.end.unwrap_or(start_ms),
                    sub_units,
                });
            }

            if !lines.is_empty() {
                let granularity =
                    if is_word_level && lines.iter().any(|l| !l.sub_units.is_empty()) {
                        SyncGranularity::Word
                    } else {
                        SyncGranularity::Sentence
                    };

                return Some(TrackLyrics {
                    artist: artist.to_string(),
                    title: title.to_string(),
                    granularity,
                    is_instrumental: false,
                    lines,
                    plain_text: plain_accum.trim().to_string(),
                    source: "lrcmux".to_string(),
                    offset_ms: 0,
                    align_source: None,
                    offset_checked: false,
                });
            }
        } else {
            let plain_text = line_items
                .into_iter()
                .map(|l| l.text.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !plain_text.is_empty() {
                return Some(TrackLyrics {
                    artist: artist.to_string(),
                    title: title.to_string(),
                    granularity: SyncGranularity::Plain,
                    is_instrumental: false,
                    lines: Vec::new(),
                    plain_text,
                    source: "lrcmux".to_string(),
                    offset_ms: 0,
                    align_source: None,
                    offset_checked: false,
                });
            }
        }
    }

    if let Some(plain) = resp.plain.filter(|p| !p.trim().is_empty()) {
        return Some(TrackLyrics {
            artist: artist.to_string(),
            title: title.to_string(),
            granularity: SyncGranularity::Plain,
            is_instrumental: false,
            lines: Vec::new(),
            plain_text: plain.trim().to_string(),
            source: "lrcmux".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        });
    }

    None
}

/// Queries Lrcmux public aggregator across all enabled providers.
fn fetch_lrcmux(artist: &str, title: &str) -> Option<TrackLyrics> {
    let resp: LrcmuxResponse = http_agent()
        .get("https://api.lrcmux.dev/get")
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .query("artist", artist)
        .query("title", title)
        .query("format", "json")
        .call()
        .ok()?
        .into_json()
        .ok()?;

    lrcmux_response_to_track_lyrics(resp, artist, title)
}

// ============================================================================
// Query Normalization & Multi-Tier Cascade Orchestrator
// ============================================================================

#[derive(Debug, Clone)]
pub struct LyricsQuery<'a> {
    pub artists: &'a [String],
    pub title: &'a str,
    pub album: Option<&'a str>,
    pub duration_secs: Option<f64>,
    pub video_url_or_id: Option<&'a str>,
    pub ytdlp_path: Option<&'a str>,
    #[allow(dead_code)]
    pub apple_developer_token: Option<&'a str>,
    pub genius_access_token: Option<&'a str>,
}

fn deaccent_str(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            let folded = crate::streaming::recommend::deaccent_char(c);
            if c.is_uppercase() {
                folded.to_ascii_uppercase()
            } else {
                folded
            }
        })
        .collect()
}

fn is_instrumental_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("instrumental") || lower.contains("karaoke") || lower.contains("off vocal")
}

fn strip_version_suffixes(title: &str) -> String {
    const KEYWORDS: &[&str] = &[
        "remix", "mix", "edit", "live", "acoustic", "stripped", "version", "remaster",
        "sped up", "slowed", "feat.", "ft.", "radio", "extended", "explicit", "clean",
        "monstercat", "lyric",
    ];
    let mut current = title.trim().to_string();
    loop {
        let mut changed = false;
        for (open, close) in [('(', ')'), ('[', ']')] {
            if current.ends_with(close)
                && let Some(idx) = current.rfind(open)
            {
                let inner = current[idx + 1..current.len() - 1].to_ascii_lowercase();
                if KEYWORDS.iter().any(|kw| inner.contains(kw)) {
                    current = current[..idx].trim_end().to_string();
                    changed = true;
                }
            }
        }
        if !changed
            && let Some(idx) = current.rfind(" - ")
        {
            let suffix = current[idx + 3..].to_ascii_lowercase();
            if KEYWORDS.iter().any(|kw| suffix.contains(kw)) {
                current = current[..idx].trim_end().to_string();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    current
}

pub fn build_query_variants(artists: &[String], title: &str) -> Vec<(String, String)> {
    use std::collections::HashSet;

    let mut artist_forms = Vec::new();
    if let Some(first) = artists.first() {
        let trimmed = first.trim();
        if !trimmed.is_empty() {
            artist_forms.push(trimmed.to_string());
            let folded = deaccent_str(trimmed);
            if folded != trimmed {
                artist_forms.push(folded);
            }
        }
    }
    if artists.len() > 1 {
        let joined = artists.join(" & ");
        artist_forms.push(joined.clone());
        let folded = deaccent_str(&joined);
        if folded != joined {
            artist_forms.push(folded);
        }
    }

    let mut exact_titles = vec![title.trim().to_string()];
    let folded_title = deaccent_str(title.trim());
    if folded_title != exact_titles[0] {
        exact_titles.push(folded_title);
    }

    let mut stripped_titles = Vec::new();
    if !is_instrumental_title(title) {
        let stripped = strip_version_suffixes(title);
        if !stripped.is_empty() && !exact_titles.contains(&stripped) {
            let folded_stripped = deaccent_str(&stripped);
            stripped_titles.push(stripped);
            if !stripped_titles.contains(&folded_stripped) {
                stripped_titles.push(folded_stripped);
            }
        }
    }

    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for title_group in [&exact_titles, &stripped_titles] {
        for t in title_group {
            for a in &artist_forms {
                let key = (a.to_ascii_lowercase(), t.to_ascii_lowercase());
                if seen.insert(key) {
                    out.push((a.clone(), t.clone()));
                }
            }
        }
    }
    out
}

fn candidate_rank(lyrics: &TrackLyrics) -> u8 {
    if lyrics.is_instrumental {
        return 2;
    }
    match lyrics.granularity {
        SyncGranularity::Plain => 1,
        SyncGranularity::Sentence => 3,
        SyncGranularity::Word => 4,
        SyncGranularity::Syllable => 5,
    }
}

fn consider_candidate(best: &mut Option<TrackLyrics>, cand: TrackLyrics) {
    let replace = match best {
        None => true,
        Some(existing) => candidate_rank(&cand) > candidate_rank(existing),
    };
    if replace {
        *best = Some(cand);
    }
}

// ============================================================================
// YouTube Manual Captions & Description Provider
// ============================================================================

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

fn select_best_subtitle_track<'a>(
    subtitles: &'a std::collections::HashMap<
        String,
        Vec<crate::streaming::ytdlp::YtdlpSubtitleFormat>,
    >,
) -> Option<(&'a str, &'a crate::streaming::ytdlp::YtdlpSubtitleFormat)> {
    let mut best: Option<(u8, &'a str, &'a crate::streaming::ytdlp::YtdlpSubtitleFormat)> = None;
    for (lang, formats) in subtitles {
        let lower_lang = lang.to_ascii_lowercase();
        if lower_lang == "live_chat" || lower_lang == "rechat" {
            continue;
        }
        let lang_rank: u8 = if lower_lang == "en" {
            3
        } else if lower_lang.starts_with("en-") || lower_lang.starts_with("en_") {
            2
        } else {
            1
        };
        for fmt in formats {
            if fmt.url.trim().is_empty() {
                continue;
            }
            let fmt_rank: u8 = match fmt.ext.to_ascii_lowercase().as_str() {
                "json3" => 3,
                "vtt" => 2,
                "srt" => 1,
                _ => 0,
            };
            if fmt_rank == 0 {
                continue;
            }
            let score = lang_rank * 10 + fmt_rank;
            if best.map_or(true, |(b_score, _, _)| score > b_score) {
                best = Some((score, lang.as_str(), fmt));
            }
        }
    }
    best.map(|(_, lang, fmt)| (lang, fmt))
}

#[derive(Deserialize)]
struct Json3File {
    #[serde(default)]
    events: Vec<Json3Event>,
}

#[derive(Deserialize)]
struct Json3Event {
    #[serde(default, rename = "tStartMs")]
    t_start_ms: Option<u64>,
    #[serde(default, rename = "dDurationMs")]
    d_duration_ms: Option<u64>,
    #[serde(default)]
    segs: Vec<Json3Seg>,
}

#[derive(Deserialize)]
struct Json3Seg {
    #[serde(default)]
    utf8: String,
    #[serde(default, rename = "tOffsetMs")]
    t_offset_ms: Option<u64>,
}

fn parse_youtube_json3(json_body: &str) -> (Vec<LyricLine>, SyncGranularity) {
    let Ok(parsed) = serde_json::from_str::<Json3File>(json_body) else {
        return (Vec::new(), SyncGranularity::Sentence);
    };
    let mut lines = Vec::new();
    let mut has_word_offsets = false;
    for ev in parsed.events {
        let Some(start_ms) = ev.t_start_ms else {
            continue;
        };
        if ev.segs.is_empty() {
            continue;
        }
        let mut line_text = String::new();
        let mut sub_units = Vec::new();
        let event_has_offsets =
            ev.segs.len() > 1 && ev.segs.iter().any(|s| s.t_offset_ms.unwrap_or(0) > 0);
        for seg in ev.segs {
            let cleaned = seg.utf8.replace('\n', " ");
            if cleaned.trim().is_empty() {
                continue;
            }
            if event_has_offsets {
                let seg_start = start_ms.saturating_add(seg.t_offset_ms.unwrap_or(0));
                sub_units.push(TimedUnit {
                    text: normalize_word_spacing(&cleaned),
                    start_ms: seg_start,
                    end_ms: seg_start,
                });
            }
            line_text.push_str(&cleaned);
        }
        let trimmed = line_text.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        if !sub_units.is_empty() {
            has_word_offsets = true;
        }
        let end_ms = ev
            .d_duration_ms
            .map(|d| start_ms.saturating_add(d))
            .unwrap_or(start_ms);
        lines.push(LyricLine {
            text: trimmed,
            start_ms,
            end_ms,
            sub_units,
        });
    }
    finalize_line_timings(&mut lines, None);
    let gran = if has_word_offsets {
        SyncGranularity::Word
    } else {
        SyncGranularity::Sentence
    };
    (lines, gran)
}

fn parse_caption_timestamp_ms(raw: &str) -> Option<u64> {
    let token = raw.split_whitespace().next()?.trim().replace(',', ".");
    let parts: Vec<&str> = token.split(':').collect();
    let (h, m, s_frac) = match parts.as_slice() {
        [m, s] => (0u64, m.parse::<u64>().ok()?, *s),
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };
    let (sec_str, frac_str) = s_frac.split_once('.').unwrap_or((s_frac, "0"));
    let secs: u64 = sec_str.parse().ok()?;
    let millis: u64 = match frac_str.len() {
        0 => 0,
        1 => frac_str.parse::<u64>().ok()? * 100,
        2 => frac_str.parse::<u64>().ok()? * 10,
        _ => frac_str[..3].parse::<u64>().ok()?,
    };
    Some(h * 3_600_000 + m * 60_000 + secs * 1000 + millis)
}

fn strip_html_tags_and_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

fn parse_vtt_or_srt(raw: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut current_start: Option<u64> = None;
    let mut current_text = Vec::new();
    let mut skip_block = false;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if let Some(start_ms) = current_start.take() {
                let text = current_text.join(" ").trim().to_string();
                if !text.is_empty() {
                    lines.push(LyricLine {
                        text,
                        start_ms,
                        end_ms: start_ms,
                        sub_units: Vec::new(),
                    });
                }
                current_text.clear();
            }
            skip_block = false;
            continue;
        }
        if skip_block
            || trimmed.starts_with("WEBVTT")
            || trimmed.starts_with("Kind:")
            || trimmed.starts_with("Language:")
        {
            continue;
        }
        if trimmed.starts_with("NOTE") || trimmed.starts_with("STYLE") {
            skip_block = true;
            continue;
        }
        if let Some((left, _right)) = trimmed.split_once("-->")
            && let Some(ts) = parse_caption_timestamp_ms(left.trim())
        {
            current_start = Some(ts);
            current_text.clear();
            continue;
        }
        if current_start.is_none() && trimmed.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if current_start.is_some() {
            let cleaned = strip_html_tags_and_entities(trimmed);
            let cleaned_trimmed = cleaned.trim();
            if !cleaned_trimmed.is_empty() {
                current_text.push(cleaned_trimmed.to_string());
            }
        }
    }
    if let Some(start_ms) = current_start.take() {
        let text = current_text.join(" ").trim().to_string();
        if !text.is_empty() {
            lines.push(LyricLine {
                text,
                start_ms,
                end_ms: start_ms,
                sub_units: Vec::new(),
            });
        }
    }
    finalize_line_timings(&mut lines, None);
    lines
}

fn extract_lyrics_from_description(description: &str) -> Option<String> {
    let raw_lines: Vec<&str> = description.lines().collect();
    if let Some(marker_idx) = raw_lines.iter().position(|l| {
        let norm = l.trim().trim_end_matches(':').to_ascii_lowercase();
        norm == "lyrics" || norm == "[lyrics]"
    }) {
        let mut collected = Vec::new();
        for line in &raw_lines[marker_idx + 1..] {
            let t = line.trim();
            let lower = t.to_ascii_lowercase();
            if lower.contains("http://")
                || lower.contains("https://")
                || lower.starts_with("credits:")
                || lower.starts_with("follow ")
                || lower.starts_with("provided to youtube by")
                || lower.starts_with("auto-generated by youtube")
            {
                break;
            }
            collected.push(t);
        }
        let body = collected.join("\n").trim().to_string();
        let non_empty = body.lines().filter(|l| !l.trim().is_empty()).count();
        if non_empty >= 4 {
            return Some(body);
        }
    }

    let mut clean_paras = Vec::new();
    for para in description.split("\n\n") {
        let p_lines: Vec<&str> = para
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if p_lines.len() < 2 {
            continue;
        }
        let has_noise = p_lines.iter().any(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("http://")
                || low.contains("https://")
                || low.starts_with("written by:")
                || low.starts_with("produced by:")
                || low.starts_with("mixed")
                || low.starts_with("directed by:")
                || low.starts_with("follow ")
                || (l.len() >= 5
                    && l.chars().take(2).all(|c| c.is_ascii_digit())
                    && l.as_bytes().get(2) == Some(&b':'))
        });
        if !has_noise {
            clean_paras.push(p_lines.join("\n"));
        }
    }
    let joined = clean_paras.join("\n\n");
    let non_empty: Vec<&str> = joined.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.len() >= 6 {
        let avg_len = non_empty.iter().map(|l| l.len()).sum::<usize>() / non_empty.len();
        if avg_len <= 80 {
            return Some(joined);
        }
    }
    None
}

fn fetch_youtube_captions_or_description(
    artist: &str,
    title: &str,
    video_url_or_id: &str,
    ytdlp_path: &str,
    allow_plain_description: bool,
) -> Option<TrackLyrics> {
    let info = crate::streaming::ytdlp::fetch_video_lyrics_info(ytdlp_path, video_url_or_id)?;

    if let Some((_lang, fmt)) = select_best_subtitle_track(&info.subtitles)
        && let Ok(resp) = http_agent()
            .get(&fmt.url)
            .set("User-Agent", USER_AGENT)
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .call()
        && let Ok(body) = resp.into_string()
    {
        let (lines, granularity) = if fmt.ext.eq_ignore_ascii_case("json3") {
            parse_youtube_json3(&body)
        } else {
            (parse_vtt_or_srt(&body), SyncGranularity::Sentence)
        };
        if lines.len() >= 2 && !is_instrumental_only(&lines) {
            let plain_text = lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            return Some(TrackLyrics {
                artist: artist.to_string(),
                title: title.to_string(),
                granularity,
                is_instrumental: false,
                lines,
                plain_text,
                source: "youtube_captions".to_string(),
                offset_ms: 0,
                align_source: None,
                offset_checked: false,
            });
        }
    }

    if allow_plain_description
        && let Some(desc) = info.description.as_deref()
        && let Some(plain) = extract_lyrics_from_description(desc)
    {
        return Some(TrackLyrics {
            artist: artist.to_string(),
            title: title.to_string(),
            granularity: SyncGranularity::Plain,
            is_instrumental: false,
            lines: Vec::new(),
            plain_text: plain,
            source: "youtube_description".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        });
    }

    None
}

// ============================================================================
// Genius Plain Lyrics Fallback Provider
// ============================================================================

#[derive(Deserialize)]
struct GeniusApiSearchResponse {
    #[serde(default)]
    response: GeniusApiSearchInner,
}

#[derive(Deserialize, Default)]
struct GeniusApiSearchInner {
    #[serde(default)]
    hits: Vec<GeniusHit>,
}

#[derive(Deserialize)]
struct GeniusMultiSearchResponse {
    #[serde(default)]
    response: GeniusMultiSearchInner,
}

#[derive(Deserialize, Default)]
struct GeniusMultiSearchInner {
    #[serde(default)]
    sections: Vec<GeniusMultiSection>,
}

#[derive(Deserialize)]
struct GeniusMultiSection {
    #[serde(default, rename = "type")]
    section_type: String,
    #[serde(default)]
    hits: Vec<GeniusHit>,
}

#[derive(Deserialize)]
struct GeniusHit {
    #[serde(default, rename = "type")]
    hit_type: Option<String>,
    #[serde(default)]
    result: Option<GeniusSongResult>,
}

#[derive(Deserialize)]
struct GeniusSongResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    artist_names: Option<String>,
    #[serde(default)]
    primary_artist: Option<GeniusPrimaryArtist>,
}

#[derive(Deserialize)]
struct GeniusPrimaryArtist {
    #[serde(default)]
    name: String,
}

fn strip_parenthetical_alias(s: &str) -> String {
    if let Some(idx) = s.find('(') {
        s[..idx].trim().to_string()
    } else {
        s.trim().to_string()
    }
}

fn genius_artist_and_title_match(
    target_artists: &[String],
    target_title: &str,
    hit_artist: &str,
    hit_title: &str,
) -> bool {
    let clean_hit_artist = deaccent_str(&strip_parenthetical_alias(hit_artist));
    let artist_ok = target_artists.iter().any(|a| {
        let folded = deaccent_str(a);
        crate::streaming::recommend::artists_match(&folded, &clean_hit_artist)
            || crate::streaming::recommend::artists_match(&folded, &deaccent_str(hit_artist))
    });
    if !artist_ok {
        return false;
    }

    if !is_instrumental_title(target_title) && is_instrumental_title(hit_title) {
        return false;
    }
    let norm_t = deaccent_str(&strip_version_suffixes(target_title)).to_ascii_lowercase();
    let norm_hit = deaccent_str(&strip_version_suffixes(hit_title)).to_ascii_lowercase();
    !norm_t.is_empty() && (norm_t == norm_hit || norm_hit.contains(&norm_t) || norm_t.contains(&norm_hit))
}

fn remove_excluded_subtrees(chunk: &str) -> String {
    let mut out = chunk.to_string();
    let marker = "data-exclude-from-selection=\"true\"";
    while let Some(pos) = out.find(marker) {
        let Some(div_start) = out[..pos].rfind("<div") else {
            break;
        };
        let mut i = div_start;
        let mut depth = 0usize;
        let mut div_end = out.len();
        while i < out.len() {
            let next_open = out[i..].find("<div").map(|o| i + o);
            let next_close = out[i..].find("</div").map(|c| i + c);
            let Some(close_idx) = next_close else {
                break;
            };
            if let Some(open_idx) = next_open
                && open_idx < close_idx
            {
                depth += 1;
                i = open_idx + 4;
            } else {
                depth = depth.saturating_sub(1);
                i = close_idx + 5;
                if depth == 0 {
                    if let Some(gt) = out[close_idx..].find('>') {
                        div_end = close_idx + gt + 1;
                    }
                    break;
                }
            }
        }
        out.replace_range(div_start..div_end, "");
    }
    out
}

fn extract_genius_lyrics_from_html(html: &str) -> Option<String> {
    let marker = "data-lyrics-container=\"true\"";
    let mut pos = 0usize;
    let mut blocks = Vec::new();
    while let Some(rel_pos) = html[pos..].find(marker) {
        let found = pos + rel_pos;
        let Some(div_start) = html[..found].rfind("<div") else {
            pos = found + marker.len();
            continue;
        };
        let mut i = div_start;
        let mut depth = 0usize;
        let mut div_end = html.len();
        while i < html.len() {
            let next_open = html[i..].find("<div").map(|o| i + o);
            let next_close = html[i..].find("</div").map(|c| i + c);
            let Some(close_idx) = next_close else {
                break;
            };
            if let Some(open_idx) = next_open
                && open_idx < close_idx
            {
                depth += 1;
                i = open_idx + 4;
            } else {
                depth = depth.saturating_sub(1);
                i = close_idx + 5;
                if depth == 0 {
                    if let Some(gt) = html[close_idx..].find('>') {
                        div_end = close_idx + gt + 1;
                    }
                    break;
                }
            }
        }
        let cleaned_html = remove_excluded_subtrees(&html[div_start..div_end])
            .replace("<br/>", "\n")
            .replace("<br />", "\n")
            .replace("<br>", "\n");
        let text = strip_html_tags_and_entities(&cleaned_html);
        let trimmed_lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
        let block = trimmed_lines.join("\n").trim().to_string();
        if !block.is_empty() {
            blocks.push(block);
        }
        pos = div_end;
    }
    let joined = blocks.join("\n\n").trim().to_string();
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn fetch_genius_lyrics(
    artists: &[String],
    title: &str,
    variants: &[(String, String)],
    access_token: Option<&str>,
) -> Option<TrackLyrics> {
    let mut song_url: Option<String> = None;

    for (a, t) in variants {
        let q = format!("{} {}", a, t);
        let candidates: Vec<GeniusSongResult> = if let Some(tok) = access_token.filter(|s| !s.trim().is_empty()) {
            let Ok(resp) = http_agent()
                .get("https://api.genius.com/search")
                .set("Authorization", &format!("Bearer {}", tok.trim()))
                .set("User-Agent", USER_AGENT)
                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
                .query("q", &q)
                .call()
            else {
                continue;
            };
            let Ok(parsed) = resp.into_json::<GeniusApiSearchResponse>() else {
                continue;
            };
            parsed.response.hits.into_iter().filter_map(|h| h.result).collect()
        } else {
            let Ok(resp) = http_agent()
                .get("https://genius.com/api/search/multi")
                .set("User-Agent", BROWSER_USER_AGENT)
                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
                .query("q", &q)
                .call()
            else {
                continue;
            };
            let Ok(parsed) = resp.into_json::<GeniusMultiSearchResponse>() else {
                continue;
            };
            parsed
                .response
                .sections
                .into_iter()
                .filter(|s| s.section_type == "song" || s.section_type == "top_hit")
                .flat_map(|s| s.hits)
                .filter(|h| h.hit_type.as_deref().map_or(true, |ht| ht == "song"))
                .filter_map(|h| h.result)
                .collect()
        };

        for res in candidates {
            let hit_artist = res
                .artist_names
                .as_deref()
                .or_else(|| res.primary_artist.as_ref().map(|p| p.name.as_str()))
                .unwrap_or("");
            if !res.url.is_empty() && genius_artist_and_title_match(artists, title, hit_artist, &res.title) {
                song_url = Some(res.url);
                break;
            }
        }
        if song_url.is_some() {
            break;
        }
    }

    let url = song_url?;
    let html = http_agent()
        .get(&url)
        .set("User-Agent", BROWSER_USER_AGENT)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let plain_text = extract_genius_lyrics_from_html(&html)?;

    Some(TrackLyrics {
        artist: artists.first().cloned().unwrap_or_default(),
        title: title.to_string(),
        granularity: SyncGranularity::Plain,
        is_instrumental: false,
        lines: Vec::new(),
        plain_text,
        source: "genius".to_string(),
        offset_ms: 0,
        align_source: None,
        offset_checked: false,
    })
}

/// Orchestrates the multi-tier lyrics cascade:
/// Lrcmux (Word/Line/Plain) -> LRCLIB (Synced/Instrumental/Plain) ->
/// YouTube manual captions/description -> Genius (Plain).
pub fn fetch_best_lyrics(query: &LyricsQuery<'_>) -> Option<TrackLyrics> {
    let variants = build_query_variants(query.artists, query.title);
    if variants.is_empty() {
        return None;
    }

    let (primary_a, primary_t) = &variants[0];
    info!("Searching lyrics for '{} - {}'...", primary_a, primary_t);

    let mut best: Option<TrackLyrics> = None;

    // Tier 1a: Lrcmux across normalized variants (word-level short-circuits immediately)
    for (artist, title) in &variants {
        if let Some(lyrics) = fetch_lrcmux(artist, title) {
            let rank = candidate_rank(&lyrics);
            consider_candidate(&mut best, lyrics);
            if rank >= 4 {
                info!(
                    "Found word-level synced lyrics from lrcmux for '{} - {}'",
                    artist, title
                );
                return best;
            }
        }
    }

    // Tier 1b: LRCLIB get & search (retaining Plain instead of discarding it)
    if best.as_ref().map_or(true, |b| candidate_rank(b) < 2) {
        if let Some(lyrics) =
            fetch_lrclib_get(primary_a, primary_t, query.album, query.duration_secs)
        {
            consider_candidate(&mut best, lyrics);
        }
        if best.as_ref().map_or(true, |b| candidate_rank(b) < 2) {
            for (artist, title) in &variants {
                if let Some(lyrics) = fetch_lrclib_search(artist, title) {
                    consider_candidate(&mut best, lyrics);
                    if best.as_ref().map_or(false, |b| candidate_rank(b) >= 2) {
                        break;
                    }
                }
            }
        }
    }

    // Tier 2: YouTube manual captions (synced) & description (plain) via yt-dlp
    if best.as_ref().map_or(true, |b| candidate_rank(b) < 2)
        && let (Some(video), Some(ytdlp)) = (query.video_url_or_id, query.ytdlp_path)
        && let Some(lyrics) = fetch_youtube_captions_or_description(
            primary_a,
            primary_t,
            video,
            ytdlp,
            best.is_none(),
        )
    {
        consider_candidate(&mut best, lyrics);
    }

    // Tier 3: Genius plain fallback when no lyrics were found in earlier tiers
    if best.is_none()
        && let Some(lyrics) = fetch_genius_lyrics(
            query.artists,
            query.title,
            &variants,
            query.genius_access_token,
        )
    {
        consider_candidate(&mut best, lyrics);
    }

    if let Some(ref found) = best {
        info!(
            "Found {:?} lyrics from {} for '{} - {}'",
            found.granularity, found.source, primary_a, primary_t
        );
    } else {
        warn!("No lyrics found for '{} - {}'", primary_a, primary_t);
    }

    best
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_ms() {
        assert_eq!(format_ms(0), "00:00.00");
        assert_eq!(format_ms(1500), "00:01.50");
        assert_eq!(format_ms(65430), "01:05.43");
        assert_eq!(format_ms(245670), "04:05.67");
    }

    #[test]
    fn test_parse_lrc_timestamp() {
        assert_eq!(parse_lrc_timestamp("[00:00.00]"), Some(0));
        assert_eq!(parse_lrc_timestamp("00:01.50"), Some(1500));
        assert_eq!(parse_lrc_timestamp("<01:05.43>"), Some(65430));
        assert_eq!(parse_lrc_timestamp("[04:05.67]"), Some(245670));
    }

    #[test]
    fn test_instrumental_formatting() {
        let lyrics = TrackLyrics {
            artist: "Hans Zimmer".to_string(),
            title: "Time".to_string(),
            granularity: SyncGranularity::Sentence,
            is_instrumental: true,
            lines: Vec::new(),
            plain_text: "Instrumental".to_string(),
            source: "lrclib".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        };

        assert_eq!(lyrics.to_elrc_string(), "[00:00.00] ♪ Instrumental ♪\n");
    }

    #[test]
    fn test_sentence_elrc_formatting() {
        let lyrics = TrackLyrics {
            artist: "Coldplay".to_string(),
            title: "Yellow".to_string(),
            granularity: SyncGranularity::Sentence,
            is_instrumental: false,
            lines: vec![
                LyricLine {
                    text: "Look at the stars".to_string(),
                    start_ms: 33580,
                    end_ms: 35700,
                    sub_units: Vec::new(),
                },
                LyricLine {
                    text: "Look how they shine for you".to_string(),
                    start_ms: 36300,
                    end_ms: 40200,
                    sub_units: Vec::new(),
                },
            ],
            plain_text: "Look at the stars\nLook how they shine for you".to_string(),
            source: "lrclib".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        };

        let elrc = lyrics.to_elrc_string();
        assert!(elrc.contains("[00:33.58] Look at the stars\n"));
        assert!(elrc.contains("[00:36.30] Look how they shine for you\n"));
    }

    #[test]
    fn test_word_elrc_formatting() {
        let lyrics = TrackLyrics {
            artist: "Coldplay".to_string(),
            title: "Yellow".to_string(),
            granularity: SyncGranularity::Word,
            is_instrumental: false,
            lines: vec![LyricLine {
                text: "Look at the stars".to_string(),
                start_ms: 33580,
                end_ms: 35700,
                sub_units: vec![
                    TimedUnit {
                        text: "Look ".to_string(),
                        start_ms: 33580,
                        end_ms: 33870,
                    },
                    TimedUnit {
                        text: "at ".to_string(),
                        start_ms: 33870,
                        end_ms: 34160,
                    },
                    TimedUnit {
                        text: "the ".to_string(),
                        start_ms: 34160,
                        end_ms: 34450,
                    },
                    TimedUnit {
                        text: "stars".to_string(),
                        start_ms: 34450,
                        end_ms: 35700,
                    },
                ],
            }],
            plain_text: "Look at the stars".to_string(),
            source: "lrcmux".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        };

        let elrc = lyrics.to_elrc_string();
        assert_eq!(
            elrc,
            "[00:33.58] <00:33.58>Look <00:33.87>at <00:34.16>the <00:34.45>stars\n"
        );
    }

    #[test]
    fn test_parse_lrc_text() {
        let text = "[00:33.58] Look at the stars\n[00:36.30] Look how they shine for you\n";
        let lines = parse_lrc_text(text);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Look at the stars");
        assert_eq!(lines[0].start_ms, 33580);
        assert_eq!(lines[1].text, "Look how they shine for you");
        assert_eq!(lines[1].start_ms, 36300);
    }

    #[test]
    fn test_parse_lrc_offset_multi_timestamp_and_end_ms() {
        let lrc = "[offset:500]\n[00:10.00][00:30.00] Chorus line\n[00:15.00] Next line\n";
        let mut lines = parse_lrc_text(lrc);
        finalize_line_timings(&mut lines, Some(45_000));
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].start_ms, 9_500);
        assert_eq!(lines[0].end_ms, 14_500);
        assert_eq!(lines[1].start_ms, 14_500);
        assert_eq!(lines[1].end_ms, 29_500);
        assert_eq!(lines[2].start_ms, 29_500);
        assert_eq!(lines[2].end_ms, 45_000);
    }

    #[test]
    fn test_parse_elrc_normalizes_double_spaces_and_word_end_ms() {
        let raw = "[00:18.35] <00:18.35>Last  <00:18.88>Christmas\n[00:25.00] Next\n";
        let lines = parse_lrc_text(raw);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Last Christmas");
        assert_eq!(lines[0].sub_units.len(), 2);
        assert_eq!(lines[0].sub_units[0].text, "Last ");
        assert_eq!(lines[0].sub_units[0].start_ms, 18_350);
        assert_eq!(lines[0].sub_units[0].end_ms, 18_880);
        assert_eq!(lines[0].sub_units[1].text, "Christmas");
        // Last word before a 6s gap caps word sweep duration at 2000ms
        assert_eq!(lines[0].sub_units[1].end_ms, 20_880);
    }

    #[test]
    fn test_load_lyrics_for_track_precedence_and_filtering() {
        let root = std::env::temp_dir().join("retro_player_test_lyrics_loader");
        let _ = std::fs::remove_dir_all(&root);
        let lyrics_dir = root.join("lyrics");
        std::fs::create_dir_all(&lyrics_dir).unwrap();

        let audio = root.join("Track One.mp3");
        std::fs::write(&audio, b"").unwrap();
        std::fs::write(root.join("Track One.lrc"), "[00:05.00] Sidecar\n").unwrap();
        std::fs::write(
            lyrics_dir.join("Track One.lrc"),
            "[00:02.00] <00:02.00>Subdir\n",
        )
        .unwrap();

        let loaded = load_lyrics_for_track(&audio, Some(30_000)).unwrap();
        assert_eq!(loaded.granularity, SyncGranularity::Word);
        assert_eq!(loaded.lines[0].text, "Subdir");

        let plain_audio = root.join("Plain.mp3");
        std::fs::write(&plain_audio, b"").unwrap();
        std::fs::write(lyrics_dir.join("Plain.lrc"), "Just plain unsynced lyrics\n").unwrap();
        assert!(load_lyrics_for_track(&plain_audio, Some(30_000)).is_none());

        let inst_audio = root.join("Inst.mp3");
        std::fs::write(&inst_audio, b"").unwrap();
        std::fs::write(lyrics_dir.join("Inst.lrc"), "[00:00.00] ♪ Instrumental ♪\n").unwrap();
        assert!(load_lyrics_for_track(&inst_audio, Some(30_000)).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_load_lyrics_for_track_reads_embedded_id3_tag() {
        use lofty::config::WriteOptions;
        use lofty::file::TaggedFileExt;
        use lofty::probe::Probe;
        use lofty::tag::{ItemKey, ItemValue, Tag, TagExt, TagItem};

        let root = std::env::temp_dir().join("retro_player_test_embedded_lyrics");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mp3_path = root.join("Embedded.mp3");
        let mut frame = vec![0u8; 417 * 2];
        // Two minimal MPEG1 Layer3 128kbps 44.1kHz frames
        for off in [0usize, 417usize] {
            frame[off] = 0xFF;
            frame[off + 1] = 0xFB;
            frame[off + 2] = 0x90;
            frame[off + 3] = 0x00;
        }
        std::fs::write(&mp3_path, &frame).unwrap();

        let tagged = Probe::open(&mp3_path).unwrap().read().unwrap();
        let tag_type = tagged.primary_tag_type();
        let mut tag = Tag::new(tag_type);
        tag.insert(TagItem::new(
            ItemKey::Lyrics,
            ItemValue::Text("[00:01.00] <00:01.00>Hello  <00:01.50>world\n".to_string()),
        ));
        let mut opts = WriteOptions::new();
        opts.use_id3v23(true);
        tag.save_to_path(&mp3_path, opts).unwrap();

        let loaded = load_lyrics_for_track(&mp3_path, Some(10_000)).unwrap();
        assert_eq!(loaded.source, "embedded_tag");
        assert_eq!(loaded.granularity, SyncGranularity::Word);
        assert_eq!(loaded.lines.len(), 1);
        assert_eq!(loaded.lines[0].text, "Hello world");
        assert_eq!(loaded.lines[0].sub_units[0].text, "Hello ");
        assert_eq!(loaded.lines[0].sub_units[1].text, "world");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_inspect_local_lyrics_state_all_variants() {
        let root = std::env::temp_dir().join(format!("retro_test_local_state_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lyrics_dir = root.join("lyrics");
        std::fs::create_dir_all(&lyrics_dir).unwrap();

        let missing = root.join("Missing.mp3");
        std::fs::write(&missing, b"").unwrap();
        assert_eq!(inspect_local_lyrics_state(&missing).quality, LocalLyricsQuality::Missing);

        let plain = root.join("Plain.mp3");
        std::fs::write(&plain, b"").unwrap();
        std::fs::write(lyrics_dir.join("Plain.lrc"), "Line one\nLine two\n").unwrap();
        assert_eq!(
            inspect_local_lyrics_state(&plain).quality,
            LocalLyricsQuality::Plain
        );

        let sentence = root.join("Sentence.mp3");
        std::fs::write(&sentence, b"").unwrap();
        std::fs::write(lyrics_dir.join("Sentence.lrc"), "[00:05.00] Line one\n").unwrap();
        assert_eq!(
            inspect_local_lyrics_state(&sentence).quality,
            LocalLyricsQuality::Sentence
        );

        let word = root.join("Word.mp3");
        std::fs::write(&word, b"").unwrap();
        std::fs::write(
            lyrics_dir.join("Word.lrc"),
            "[00:05.00] <00:05.00>Line <00:05.50>one\n",
        )
        .unwrap();
        assert_eq!(
            inspect_local_lyrics_state(&word).quality,
            LocalLyricsQuality::HumanWord
        );

        let inst = root.join("Inst.mp3");
        std::fs::write(&inst, b"").unwrap();
        std::fs::write(lyrics_dir.join("Inst.lrc"), "[00:00.00] ♪ Instrumental ♪\n").unwrap();
        assert_eq!(inspect_local_lyrics_state(&inst).quality, LocalLyricsQuality::Instrumental);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_strict_upgrade_and_attempt_policy() {
        let s = |q| LocalLyricsState { quality: q, offset_checked: false };
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::Missing), true));
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::Missing), false));
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::Plain), true));
        assert!(!should_attempt_upgrade(s(LocalLyricsQuality::Plain), false));
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::Sentence), true));
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::AiWordFromPlain), true));
        assert!(should_attempt_upgrade(s(LocalLyricsQuality::AiWordFromSentence), true));
        assert!(!should_attempt_upgrade(s(LocalLyricsQuality::HumanWord), true));
        assert!(!should_attempt_upgrade(s(LocalLyricsQuality::Instrumental), true));

        let mk = |granularity, is_instrumental| TrackLyrics {
            artist: "A".to_string(),
            title: "T".to_string(),
            granularity,
            is_instrumental,
            lines: Vec::new(),
            plain_text: "txt".to_string(),
            source: "test".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        };

        let plain = mk(SyncGranularity::Plain, false);
        let sentence = mk(SyncGranularity::Sentence, false);
        let word = mk(SyncGranularity::Word, false);
        let inst = mk(SyncGranularity::Sentence, true);

        assert!(is_strict_upgrade(s(LocalLyricsQuality::Missing), &plain));
        assert!(is_strict_upgrade(s(LocalLyricsQuality::Missing), &inst));
        assert!(!is_strict_upgrade(s(LocalLyricsQuality::Plain), &plain));
        assert!(is_strict_upgrade(s(LocalLyricsQuality::Plain), &sentence));
        assert!(!is_strict_upgrade(s(LocalLyricsQuality::Sentence), &plain));
        assert!(!is_strict_upgrade(s(LocalLyricsQuality::Sentence), &sentence));
        assert!(!is_strict_upgrade(s(LocalLyricsQuality::Sentence), &inst));
        assert!(is_strict_upgrade(s(LocalLyricsQuality::Sentence), &word));
        assert!(!is_strict_upgrade(s(LocalLyricsQuality::Instrumental), &word));
    }

    #[test]
    fn test_provenance_headers_canonical_shift_and_ai_upgrade_ladder() {
        let mut plain_ai = TrackLyrics {
            artist: "A".into(),
            title: "T".into(),
            granularity: SyncGranularity::Word,
            is_instrumental: false,
            lines: vec![LyricLine {
                text: "Hello world".into(),
                start_ms: 1000,
                end_ms: 2000,
                sub_units: vec![
                    TimedUnit { text: "Hello".into(), start_ms: 1000, end_ms: 1400 },
                    TimedUnit { text: "world".into(), start_ms: 1500, end_ms: 2000 },
                ],
            }],
            plain_text: "Hello world".into(),
            source: "local_ai".into(),
            offset_ms: 0,
            align_source: Some(AlignProvenance::AiFromPlain),
            offset_checked: true,
        };
        let encoded = plain_ai.to_elrc_string();
        assert!(encoded.contains("[x-align-source:ai_plain]"));
        assert!(encoded.contains("[x-align-offset:checked]"));
        let (src, checked) = parse_lrc_provenance(&encoded);
        assert_eq!(src, Some(AlignProvenance::AiFromPlain));
        assert!(checked);

        apply_canonical_shift(&mut plain_ai, 14_000);
        assert_eq!(plain_ai.offset_ms, 0);
        assert_eq!(plain_ai.lines[0].start_ms, 15_000);
        assert_eq!(plain_ai.lines[0].sub_units[1].start_ms, 15_500);

        // Sentence upgrades AiWordFromPlain, does not downgrade AiWordFromSentence
        let root = std::env::temp_dir().join(format!("retro_test_ai_ladder_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lyr_dir = root.join("lyrics");
        std::fs::create_dir_all(&lyr_dir).unwrap();
        let mp3 = root.join("Track.mp3");
        std::fs::write(&mp3, b"").unwrap();
        std::fs::write(lyr_dir.join("Track.lrc"), encoded).unwrap();

        let state_plain_ai = inspect_local_lyrics_state(&mp3);
        assert_eq!(state_plain_ai.quality, LocalLyricsQuality::AiWordFromPlain);
        assert!(state_plain_ai.offset_checked);

        let sentence_fetched = TrackLyrics {
            granularity: SyncGranularity::Sentence,
            align_source: None,
            offset_checked: false,
            ..plain_ai.clone()
        };
        assert!(is_strict_upgrade(state_plain_ai, &sentence_fetched));

        let sent_ai = TrackLyrics {
            align_source: Some(AlignProvenance::AiFromSentence),
            ..plain_ai.clone()
        };
        std::fs::write(lyr_dir.join("Track.lrc"), sent_ai.to_elrc_string()).unwrap();
        let state_sent_ai = inspect_local_lyrics_state(&mp3);
        assert_eq!(state_sent_ai.quality, LocalLyricsQuality::AiWordFromSentence);
        assert!(!is_strict_upgrade(state_sent_ai, &sentence_fetched));

        let human_word = TrackLyrics {
            align_source: None,
            ..plain_ai
        };
        assert!(is_strict_upgrade(state_sent_ai, &human_word));

        let plain_mp3 = root.join("PlainTrack.mp3");
        std::fs::write(&plain_mp3, b"").unwrap();
        std::fs::write(lyr_dir.join("PlainTrack.lrc"), "Line 1\nLine 2\n").unwrap();
        let (loaded_plain, loaded_state) =
            load_local_lyrics_for_alignment(&plain_mp3, None).unwrap();
        assert_eq!(loaded_state.quality, LocalLyricsQuality::Plain);
        assert_eq!(loaded_plain.granularity, SyncGranularity::Plain);
        assert!(loaded_plain.plain_text.contains("Line 1"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_build_query_variants_deaccent_multi_artist_and_remix_stripping() {
        let artists = vec!["Duumu".to_string(), "ÊMIA".to_string()];
        let variants = build_query_variants(&artists, "Talk! (Acoustic Version)");
        assert_eq!(
            variants[0],
            ("Duumu".to_string(), "Talk! (Acoustic Version)".to_string())
        );
        assert!(variants.contains(&(
            "Duumu & ÊMIA".to_string(),
            "Talk! (Acoustic Version)".to_string()
        )));
        assert!(variants.contains(&(
            "Duumu & EMIA".to_string(),
            "Talk! (Acoustic Version)".to_string()
        )));
        assert!(variants.contains(&("Duumu".to_string(), "Talk!".to_string())));

        let solo = vec!["ÊMIA".to_string()];
        let solo_variants = build_query_variants(&solo, "Gut Feeling");
        assert!(solo_variants.contains(&("EMIA".to_string(), "Gut Feeling".to_string())));

        let inst_artists = vec!["Lana Del Rey".to_string()];
        let inst_variants = build_query_variants(&inst_artists, "Salvatore (instrumental)");
        assert!(!inst_variants.iter().any(|(_, t)| t == "Salvatore"));
    }

    #[test]
    fn test_lrcmux_plain_response_parsing() {
        let json_plain = r#"{
            "meta": { "level": "plain" },
            "lines": [
                { "text": "Line one" },
                { "text": "Line two" }
            ]
        }"#;
        let parsed: LrcmuxResponse = serde_json::from_str(json_plain).unwrap();
        let lyrics = lrcmux_response_to_track_lyrics(parsed, "Artist", "Title").unwrap();
        assert_eq!(lyrics.granularity, SyncGranularity::Plain);
        assert_eq!(lyrics.plain_text, "Line one\nLine two");
        assert!(lyrics.lines.is_empty());

        let json_plain_field = r#"{ "plain": "Hello\nWorld" }"#;
        let parsed2: LrcmuxResponse = serde_json::from_str(json_plain_field).unwrap();
        let lyrics2 = lrcmux_response_to_track_lyrics(parsed2, "Artist", "Title").unwrap();
        assert_eq!(lyrics2.granularity, SyncGranularity::Plain);
        assert_eq!(lyrics2.plain_text, "Hello\nWorld");
    }

    #[test]
    fn test_prefer_higher_lyrics_candidate_retains_plain_and_prefers_synced() {
        let mk = |granularity, is_instrumental| TrackLyrics {
            artist: "A".to_string(),
            title: "T".to_string(),
            granularity,
            is_instrumental,
            lines: Vec::new(),
            plain_text: "txt".to_string(),
            source: "test".to_string(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        };
        let mut best: Option<TrackLyrics> = None;
        consider_candidate(&mut best, mk(SyncGranularity::Plain, false));
        assert_eq!(best.as_ref().unwrap().granularity, SyncGranularity::Plain);

        consider_candidate(&mut best, mk(SyncGranularity::Sentence, false));
        assert_eq!(best.as_ref().unwrap().granularity, SyncGranularity::Sentence);

        consider_candidate(&mut best, mk(SyncGranularity::Plain, false));
        assert_eq!(best.as_ref().unwrap().granularity, SyncGranularity::Sentence);

        consider_candidate(&mut best, mk(SyncGranularity::Word, false));
        assert_eq!(best.as_ref().unwrap().granularity, SyncGranularity::Word);
    }

    #[test]
    fn test_select_subtitle_skips_live_chat_and_prefers_english_json3() {
        use crate::streaming::ytdlp::YtdlpSubtitleFormat;
        use std::collections::HashMap;

        let mut only_chat = HashMap::new();
        only_chat.insert(
            "live_chat".to_string(),
            vec![YtdlpSubtitleFormat {
                ext: "json".to_string(),
                url: "https://example.com/chat".to_string(),
            }],
        );
        assert!(select_best_subtitle_track(&only_chat).is_none());

        let mut subs = only_chat;
        subs.insert(
            "en".to_string(),
            vec![
                YtdlpSubtitleFormat {
                    ext: "vtt".to_string(),
                    url: "https://example.com/en.vtt".to_string(),
                },
                YtdlpSubtitleFormat {
                    ext: "json3".to_string(),
                    url: "https://example.com/en.json3".to_string(),
                },
            ],
        );
        let (lang, fmt) = select_best_subtitle_track(&subs).unwrap();
        assert_eq!(lang, "en");
        assert_eq!(fmt.ext, "json3");
    }

    #[test]
    fn test_parse_youtube_json3_line_and_word_cues() {
        let json3_line = r#"{
            "events": [
                { "tStartMs": 5440, "dDurationMs": 1700, "segs": [{ "utf8": "Somewhere" }] },
                { "tStartMs": 8020, "dDurationMs": 3160, "segs": [{ "utf8": "Maybe under your bed\n" }] },
                { "tStartMs": 9000, "dDurationMs": 100, "segs": [{ "utf8": "\n" }] }
            ]
        }"#;
        let (lines, gran) = parse_youtube_json3(json3_line);
        assert_eq!(gran, SyncGranularity::Sentence);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Somewhere");
        assert_eq!(lines[0].start_ms, 5440);
        assert_eq!(lines[1].text, "Maybe under your bed");

        let json3_words = r#"{
            "events": [
                {
                    "tStartMs": 1000,
                    "dDurationMs": 2000,
                    "segs": [
                        { "utf8": "Hello ", "tOffsetMs": 0 },
                        { "utf8": "world", "tOffsetMs": 500 }
                    ]
                },
                {
                    "tStartMs": 4000,
                    "dDurationMs": 1500,
                    "segs": [
                        { "utf8": "Next ", "tOffsetMs": 0 },
                        { "utf8": "line", "tOffsetMs": 400 }
                    ]
                }
            ]
        }"#;
        let (word_lines, word_gran) = parse_youtube_json3(json3_words);
        assert_eq!(word_gran, SyncGranularity::Word);
        assert_eq!(word_lines[0].sub_units.len(), 2);
        assert_eq!(word_lines[0].sub_units[1].start_ms, 1500);
    }

    #[test]
    fn test_parse_vtt_and_srt_strips_tags() {
        let vtt = "WEBVTT\nKind: captions\nLanguage: en\n\n00:00:05.440 --> 00:00:07.140\n<c>Somewhere</c>\n\n00:08.020 --> 00:11.180\n<i>Maybe under your bed</i>\n";
        let lines = parse_vtt_or_srt(vtt);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start_ms, 5440);
        assert_eq!(lines[0].text, "Somewhere");
        assert_eq!(lines[1].start_ms, 8020);
        assert_eq!(lines[1].text, "Maybe under your bed");

        let srt = "1\n00:00:12,150 --> 00:00:15,000\nFirst line\n\n2\n00:00:17,680 --> 00:00:20,500\nSecond line\n";
        let srt_lines = parse_vtt_or_srt(srt);
        assert_eq!(srt_lines.len(), 2);
        assert_eq!(srt_lines[0].start_ms, 12150);
        assert_eq!(srt_lines[1].text, "Second line");
    }

    #[test]
    fn test_extract_lyrics_from_description_handles_bio_links_and_lyrics_marker() {
        let desc = "Hi this is my new music video!\n\nFOLLOW ME FOR MORE:\nhttps://instagram.com/example\n\nSONG CREDITS\nWritten by: EMIA\n\nLYRICS:\nLine one of the song\nLine two of the song\n\nLine three of the song\nLine four of the song\n";
        let extracted = extract_lyrics_from_description(desc).unwrap();
        assert!(extracted.starts_with("Line one of the song"));
        assert!(!extracted.contains("FOLLOW ME"));
        assert!(!extracted.contains("https://"));

        let promo_only =
            "Stream now: https://example.com\n00:00 Intro\n01:30 Drop\nFollow us on IG";
        assert!(extract_lyrics_from_description(promo_only).is_none());
    }

    #[test]
    fn test_genius_matching_and_html_container_extraction() {
        assert!(genius_artist_and_title_match(
            &["ÊMIA".to_string()],
            "Gut Feeling",
            "ÊMIA (Anh Le)",
            "Gut Feeling"
        ));
        assert!(!genius_artist_and_title_match(
            &["ÊMIA".to_string()],
            "Gut Feeling",
            "Random Artist",
            "Gut Feeling"
        ));

        let html = r#"
        <html><body>
        <div data-lyrics-container="true" class="Lyrics__Container">
            <div data-exclude-from-selection="true" class="LyricsHeader">
                <div><span>2 Contributors</span><h2>Gut Feeling Lyrics</h2></div>
            </div>
            [Verse 1]<br/>When is this plane gonna take off<br/>It&#x27;s getting hard to breathe
        </div>
        <div data-lyrics-container="true" class="Lyrics__Container"></div>
        <div data-lyrics-container="true" class="Lyrics__Container">
            [Outro]<br/><i>Picturing you</i> waiting &amp; hoping
        </div>
        </body></html>"#;

        let extracted = extract_genius_lyrics_from_html(html).unwrap();
        assert!(!extracted.contains("Contributors"));
        assert!(!extracted.contains("Gut Feeling Lyrics"));
        assert!(extracted.contains("It's getting hard to breathe"));
        assert!(extracted.contains("Picturing you waiting & hoping"));
    }
}
