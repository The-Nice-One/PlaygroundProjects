use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use super::recommend::{RecommendedTrack, artists_match};

#[derive(Debug, Clone, Deserialize)]
pub struct YtdlpCandidate {
    pub id: String,
    pub title: String,
    /// Duration in seconds. yt-dlp's `--dump-json` reports this as a number; some
    /// live streams/playlists omit it entirely, so it's optional and treated as 0
    /// (which the matching heuristic then penalizes, rather than panicking).
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub track: Option<String>,
}

/// Checks whether a query string represents a URL or a general text query.
pub fn is_url(query: &str) -> bool {
    let trimmed = query.trim();
    trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("www.")
        || trimmed.starts_with("youtube.com/")
        || trimmed.starts_with("youtu.be/")
}

/// Strips typical branding / suffix clutter from YouTube channel names.
pub fn clean_uploader_name(uploader: &str) -> String {
    let mut u = uploader.trim();
    if let Some(stripped) = u.strip_suffix(" - Topic") {
        u = stripped.trim();
    }
    if let Some(stripped) = u.strip_suffix(" VEVO") {
        u = stripped.trim();
    }
    if let Some(stripped) = u.strip_suffix("VEVO") {
        u = stripped.trim();
    }
    if let Some(stripped) = u.strip_suffix(" Official") {
        u = stripped.trim();
    }
    u.to_string()
}

/// Checks whether a title or segment describes a cover, live solo, or instrumental performance.
pub fn is_cover_or_performance(text: &str) -> bool {
    let lower = text.to_lowercase();
    let keywords = [
        "cover",
        "piano cover",
        "street piano",
        "violin cover",
        "guitar cover",
        "drum cover",
        "acoustic cover",
        "remix",
        "tribute",
        "performed by",
    ];
    keywords.iter().any(|k| lower.contains(k))
}

/// Strips leading bracketed genre prefixes such as `[Electro] - ` or `[Dubstep] - `
/// commonly found in record label uploads (e.g. Monstercat, NCS).
pub fn strip_leading_bracketed_tag(title: &str) -> &str {
    let t = title.trim();
    if t.starts_with('[') {
        if let Some(close_bracket) = t.find(']') {
            let after = t[close_bracket + 1..].trim();
            if let Some(stripped) = after.strip_prefix('-') {
                return stripped.trim();
            } else if let Some(stripped) = after.strip_prefix('–') {
                return stripped.trim();
            } else if let Some(stripped) = after.strip_prefix('—') {
                return stripped.trim();
            } else if after.contains(" - ") || after.contains(" – ") {
                return after;
            }
        }
    }
    t
}

/// Removes common noise and resolution tags from video titles.
pub fn strip_clutter(text: &str) -> String {
    let clutter_patterns = [
        "(official video)",
        "[official video]",
        "(official music video)",
        "[official music video]",
        "(official audio)",
        "[official audio]",
        "(lyrics)",
        "[lyrics]",
        "(lyric video)",
        "[lyric video]",
        "(audio)",
        "[audio]",
        "(visualizer)",
        "[visualizer]",
        "(4k)",
        "[4k]",
        "(hd)",
        "[hd]",
        "(1080p)",
        "[1080p]",
        "(60fps)",
        "[60fps]",
        "(piano cover)",
        "[piano cover]",
        "(violin cover)",
        "[violin cover]",
        "(guitar cover)",
        "[guitar cover]",
        "(cover)",
        "[cover]",
        "[monstercat release]",
        "(monstercat release)",
        "[monstercat lyric video]",
        "(monstercat lyric video)",
        "[monstercat official music video]",
        "(monstercat official music video)",
        "[ncs release]",
        "(ncs release)",
        "[official lyric video]",
        "(official lyric video)",
    ];

    let mut result = text.to_string();
    for pattern in clutter_patterns {
        let pattern_lower = pattern.to_lowercase();
        while let Some(pos) = result.to_lowercase().find(&pattern_lower) {
            result.replace_range(pos..pos + pattern.len(), "");
        }
    }
    result.trim().to_string()
}

/// Extracts featured artist mentions (e.g. `(feat. X)`, `[feat. X]`, `ft. X`) from title text.
pub fn extract_features(text: &str) -> (Vec<String>, String) {
    let lower = text.to_lowercase();
    let marker_prefixes = [
        "(feat. ",
        "(feat ",
        "(ft. ",
        "(ft ",
        "(featuring ",
        "(with ",
        "[feat. ",
        "[feat ",
        "[ft. ",
        "[ft ",
        "[featuring ",
        "[with ",
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
        " with ",
    ];

    for marker in marker_prefixes {
        if let Some(idx) = lower.find(marker) {
            let close_char = if marker.starts_with('(') {
                Some(')')
            } else if marker.starts_with('[') {
                Some(']')
            } else {
                None
            };

            let left = text[..idx].trim();
            let rest = &text[idx + marker.len()..];

            let (raw_feats, clean_title) = if let Some(close) = close_char {
                if let Some(close_idx) = rest.find(close) {
                    let feats_part = &rest[..close_idx];
                    let trailing = rest[close_idx + 1..].trim();
                    let clean = if trailing.is_empty() {
                        left.to_string()
                    } else {
                        format!("{} {}", left, trailing)
                    };
                    (feats_part, clean)
                } else {
                    let clean_feats = rest.trim_end_matches(|c| c == ')' || c == ']' || c == '}');
                    (clean_feats, left.to_string())
                }
            } else {
                let clean_feats = rest.trim_end_matches(|c| c == ')' || c == ']' || c == '}');
                (clean_feats, left.to_string())
            };

            let features: Vec<String> = raw_feats
                .split(|c| c == ',' || c == '&')
                .flat_map(|part| {
                    if let Some(idx) = part.to_lowercase().find(" and ") {
                        let a = part[..idx].trim().to_string();
                        let b = part[idx + 5..].trim().to_string();
                        vec![a, b]
                    } else {
                        vec![part.trim().to_string()]
                    }
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();

            if !features.is_empty() {
                return (features, clean_title.trim().to_string());
            }
        }
    }

    (vec![], text.to_string())
}

/// Parses artist(s) and track title from a raw YouTube title using multi-segment
/// analysis, uploader deduplication, feature extraction, and cover crediting.
pub fn parse_youtube_title_smart(
    raw_title: &str,
    uploader: Option<&str>,
    channel: Option<&str>,
) -> (Vec<String>, String) {
    let raw_uploader = uploader.or(channel).unwrap_or("");
    let clean_uploader = clean_uploader_name(raw_uploader);
    let mut is_cover = is_cover_or_performance(raw_title);

    // 0. Strip leading bracketed genre tag (e.g. "[Electro] - ")
    let title_without_tag = strip_leading_bracketed_tag(raw_title);

    // 1. Split into segments using pipe (|), slash (/), bullet (•), or broken bar (¦)
    let segments: Vec<&str> = title_without_tag
        .split(|c| c == '|' || c == '/' || c == '•' || c == '¦')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let mut filtered_segments = Vec::new();
    for &seg in &segments {
        let seg_lower = seg.to_lowercase();
        let up_lower = clean_uploader.to_lowercase();

        // Drop segment if it matches the uploader branding (e.g. "YUKI PIANO")
        if !up_lower.is_empty()
            && (seg_lower == up_lower || seg_lower == format!("{} piano", up_lower))
        {
            continue;
        }

        // Drop clickbait/genre prefixes without a song delimiter (e.g. "Soulful Street Piano Cover")
        if is_cover_or_performance(seg) && !seg.contains(" - ") {
            is_cover = true;
            continue;
        }

        filtered_segments.push(seg);
    }

    if filtered_segments.is_empty() {
        filtered_segments = segments.clone();
    }

    // 2. Locate the core musical segment containing " - "
    let core_segment = filtered_segments
        .iter()
        .find(|&&s| s.contains(" - "))
        .copied()
        .unwrap_or(
            filtered_segments
                .first()
                .copied()
                .unwrap_or(title_without_tag),
        );

    // 3. Extract primary artist and title part
    let mut artists: Vec<String> = Vec::new();
    let raw_title_part: String;

    if let Some((left, right)) = core_segment.split_once(" - ") {
        let left_trimmed = left.trim();
        let right_trimmed = right.trim();

        if left_trimmed.eq_ignore_ascii_case("full album")
            || left_trimmed.eq_ignore_ascii_case("soundtrack")
        {
            artists.push(right_trimmed.to_string());
            raw_title_part = left_trimmed.to_string();
        } else {
            for a in left_trimmed.split(|c| c == ',' || c == '&') {
                let trimmed = a.trim();
                if !trimmed.is_empty() && !artists.iter().any(|x| artists_match(x, trimmed)) {
                    artists.push(trimmed.to_string());
                }
            }
            raw_title_part = right_trimmed.to_string();
        }
    } else {
        raw_title_part = core_segment.to_string();
        if !clean_uploader.is_empty() {
            artists.push(clean_uploader.clone());
        } else {
            artists.push("Unknown Artist".to_string());
        }
    }

    // 4. Extract featured artists from title part (e.g. "Safe & Sound (feat. Danyka Nadeau)")
    let (features, title_without_features) = extract_features(&raw_title_part);
    for feat in features {
        if !artists.iter().any(|x| artists_match(x, &feat)) {
            artists.push(feat);
        }
    }

    // 5. Strip clutter tags
    let final_title = strip_clutter(&title_without_features);

    // 6. If it is a cover/performance and uploader is distinct, credit performer as co-artist
    if is_cover
        && !clean_uploader.is_empty()
        && !artists.iter().any(|x| artists_match(x, &clean_uploader))
    {
        artists.push(clean_uploader);
    }

    (artists, final_title)
}

/// True if `yt-dlp` resolves on PATH.
pub fn is_available(ytdlp_path: &str) -> bool {
    Command::new(ytdlp_path)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// True if `ffmpeg` resolves and runs cleanly.
pub fn is_ffmpeg_available(ffmpeg_path: &str) -> bool {
    Command::new(ffmpeg_path)
        .arg("-version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Runs `yt-dlp --dump-json "ytsearch{count}:{query}"`.
pub fn search(ytdlp_path: &str, query: &str, count: u32) -> anyhow::Result<Vec<YtdlpCandidate>> {
    let search_term = format!("ytsearch{}:{}", count, query);
    let output = Command::new(ytdlp_path)
        .arg("--dump-json")
        .arg("--no-warnings")
        .arg(&search_term)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("yt-dlp search failed: {}", stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut candidates = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(candidate) = serde_json::from_str::<YtdlpCandidate>(line) {
            candidates.push(candidate);
        }
    }
    Ok(candidates)
}

/// Searches yt-dlp using either a direct URL or a general query, utilizing `--flat-playlist`
/// for near-instant metadata retrieval.
pub fn search_query_or_url(
    ytdlp_path: &str,
    query: &str,
    count: u32,
) -> anyhow::Result<Vec<YtdlpCandidate>> {
    let trimmed = query.trim();
    let mut cmd = Command::new(ytdlp_path);
    cmd.arg("--dump-json")
        .arg("--no-warnings")
        .arg("--flat-playlist");

    if is_url(trimmed) {
        let full_url = if trimmed.starts_with("www.") {
            format!("https://{}", trimmed)
        } else {
            trimmed.to_string()
        };

        if full_url.contains("watch?v=") || full_url.contains("youtu.be/") {
            cmd.arg("--no-playlist").arg(&full_url);
        } else {
            cmd.arg("--playlist-end")
                .arg(count.to_string())
                .arg(&full_url);
        }
    } else {
        let search_term = format!("ytsearch{}:{}", count, trimmed);
        cmd.arg(&search_term);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("yt-dlp search failed: {}", stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut candidates = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(candidate) = serde_json::from_str::<YtdlpCandidate>(line) {
            candidates.push(candidate);
        }
    }
    Ok(candidates)
}

/// Converts a `YtdlpCandidate` into a `RecommendedTrack`, populating artist and title
/// via the smart multi-segment heuristic parser.
pub fn parse_candidate(candidate: YtdlpCandidate, query: &str) -> RecommendedTrack {
    let (artists, title) = if let (Some(a), Some(t)) = (candidate.artist, candidate.track) {
        if !a.trim().is_empty() && !t.trim().is_empty() {
            (vec![a.trim().to_string()], t.trim().to_string())
        } else {
            parse_youtube_title_smart(
                &candidate.title,
                candidate.uploader.as_deref(),
                candidate.channel.as_deref(),
            )
        }
    } else {
        parse_youtube_title_smart(
            &candidate.title,
            candidate.uploader.as_deref(),
            candidate.channel.as_deref(),
        )
    };

    let source_kind = if is_url(query) {
        super::recommend::RecommendationSource::Url
    } else {
        super::recommend::RecommendationSource::Search
    };
    let source = if is_url(query) {
        "URL".to_string()
    } else {
        "Search".to_string()
    };

    RecommendedTrack {
        artists,
        title,
        source_artist: source,
        recording_mbid: None,
        video_id: Some(candidate.id),
        source_kind,
        ..Default::default()
    }
}

/// Picks the best-matching candidate from a search result list for a given artist/title pair,
/// factoring in variant/junk penalties, expected MusicBrainz duration, and `DownloadFormat`
/// source preferences (`- Topic` / Official Audio for MP3 vs Official Music Video / Topic for MP4).
pub fn pick_best<'a>(
    candidates: &'a [YtdlpCandidate],
    artist: &str,
    title: &str,
    expected_duration_secs: Option<f64>,
    download_format: crate::configuration::DownloadFormat,
) -> Option<&'a YtdlpCandidate> {
    if candidates.is_empty() {
        return None;
    }

    let title_lower = title.to_lowercase();
    let title_tokens: Vec<String> = title_lower
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    let artist_lower = artist.to_lowercase();
    let artist_tokens: Vec<String> = artist_lower
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();

    const SEVERE_JUNK_KEYWORDS: &[&str] = &["reaction", "tutorial", "1 hour", "1hr", "hour loop"];
    const VARIANT_KEYWORDS: &[&str] = &[
        "cover",
        "karaoke",
        "nightcore",
        "slowed",
        "reverb",
        "8d audio",
        "loop",
        "live",
        "concert",
        "remix",
        "tribute",
        "performed by",
    ];

    let mut best: Option<(&YtdlpCandidate, i64)> = None;

    for candidate in candidates {
        let candidate_lower = candidate.title.to_lowercase();
        let uploader_lower = candidate
            .uploader
            .as_deref()
            .unwrap_or("")
            .to_lowercase();
        let channel_lower = candidate
            .channel
            .as_deref()
            .unwrap_or("")
            .to_lowercase();

        let title_matches = title_tokens
            .iter()
            .filter(|t| candidate_lower.contains(t.as_str()))
            .count() as i64;
        let artist_matches = artist_tokens
            .iter()
            .filter(|t| candidate_lower.contains(t.as_str()) || uploader_lower.contains(t.as_str()))
            .count() as i64;

        let mut score = title_matches * 10 + artist_matches * 3;

        if let Some(duration) = candidate.duration {
            if duration < 30.0 || duration > 900.0 {
                score -= 25;
            }
            if let Some(expected) = expected_duration_secs.filter(|&d| d > 0.0) {
                let diff = (duration - expected).abs();
                match download_format {
                    crate::configuration::DownloadFormat::Mp3 => {
                        if diff <= 8.0 {
                            score += 25;
                        } else if diff <= 20.0 {
                            score += 10;
                        } else if diff > 60.0 {
                            score -= 60;
                        } else if diff > 30.0 {
                            score -= 25;
                        }
                    }
                    crate::configuration::DownloadFormat::Mp4 => {
                        if diff <= 25.0 {
                            score += 20;
                        } else if diff <= 45.0 {
                            score += 5;
                        } else if diff > 90.0 {
                            score -= 50;
                        }
                    }
                }
            }
        } else {
            score -= 20;
        }

        for kw in SEVERE_JUNK_KEYWORDS {
            if candidate_lower.contains(kw) && !title_lower.contains(kw) {
                score -= 80;
            }
        }
        for kw in VARIANT_KEYWORDS {
            if candidate_lower.contains(kw) && !title_lower.contains(kw) {
                score -= 60;
            }
        }

        let is_topic = uploader_lower.ends_with("- topic") || channel_lower.ends_with("- topic");
        let is_official_audio = candidate_lower.contains("official audio");
        let is_official_mv = candidate_lower.contains("official music video")
            || candidate_lower.contains("official video");
        let is_vevo = uploader_lower.contains("vevo") || channel_lower.contains("vevo");
        let channel_matches_artist = !artist_tokens.is_empty()
            && artist_tokens
                .iter()
                .all(|tok| uploader_lower.contains(tok) || channel_lower.contains(tok));

        match download_format {
            crate::configuration::DownloadFormat::Mp3 => {
                if is_topic {
                    score += 25;
                } else if is_official_audio {
                    score += 20;
                } else if channel_matches_artist || is_vevo {
                    score += 15;
                }
            }
            crate::configuration::DownloadFormat::Mp4 => {
                if is_official_mv {
                    score += 25;
                } else if is_vevo || (channel_matches_artist && !is_topic) {
                    score += 20;
                } else if is_topic || is_official_audio {
                    score += 15;
                }
            }
        }

        if best.is_none() || score > best.unwrap().1 {
            best = Some((candidate, score));
        }
    }

    best.map(|(candidate, _)| candidate)
}

/// Builds CLI arguments for `yt-dlp` in either MP3 audio or MP4 video+audio mode.
pub fn build_ytdlp_download_args(
    ffmpeg_path: &str,
    format: crate::configuration::DownloadFormat,
    mp4: &crate::configuration::Mp4Config,
    url: &str,
    output_template: &str,
) -> Vec<String> {
    let mut args = Vec::new();
    let trimmed_ffmpeg = ffmpeg_path.trim();
    if !trimmed_ffmpeg.is_empty() && trimmed_ffmpeg != "ffmpeg" {
        args.push("--ffmpeg-location".to_string());
        args.push(trimmed_ffmpeg.to_string());
    }

    match format {
        crate::configuration::DownloadFormat::Mp3 => {
            args.extend([
                "-f".to_string(),
                "ba".to_string(),
                "-x".to_string(),
                "--audio-format".to_string(),
                "mp3".to_string(),
                "--audio-quality".to_string(),
                "320".to_string(),
            ]);
        }
        crate::configuration::DownloadFormat::Mp4 => {
            let profile = mp4.resolve_profile();
            let selector = match (profile.reencode_video, profile.max_height) {
                (false, None) => "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b".to_string(),
                (false, Some(h)) => format!(
                    "bv*[height<={h}][ext=mp4]+ba[ext=m4a]/bv*[height<={h}]+ba/b[height<={h}][ext=mp4]/b[height<={h}]/bv*+ba/b"
                ),
                (true, None) => "bv*+ba/b".to_string(),
                (true, Some(h)) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
            };
            args.extend([
                "-f".to_string(),
                selector,
                "--merge-output-format".to_string(),
                "mp4".to_string(),
            ]);
        }
    }

    args.extend([
        "-o".to_string(),
        output_template.to_string(),
        "--write-thumbnail".to_string(),
        "--convert-thumbnails".to_string(),
        "jpg".to_string(),
        "--no-warnings".to_string(),
        url.to_string(),
    ]);
    args
}

/// Builds FFmpeg CLI arguments for optional MP4 transcoding, audio compatibility fixups, or `+faststart`.
/// Returns `None` when no remuxing or re-encoding is needed.
pub fn build_ffmpeg_mp4_args(
    input: &Path,
    output: &Path,
    profile: &crate::configuration::ResolvedMp4Profile,
    audio_supported: bool,
) -> Option<Vec<String>> {
    if !profile.reencode_video && audio_supported && !profile.faststart {
        return None;
    }

    let mut args = vec![
        "-y".to_string(),
        "-i".to_string(),
        input.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0?".to_string(),
        "-map".to_string(),
        "0:a:0".to_string(),
    ];

    if profile.reencode_video {
        args.extend([
            "-c:v".to_string(),
            "libx264".to_string(),
            "-crf".to_string(),
            profile.crf.to_string(),
            "-preset".to_string(),
            profile.encoder_preset.clone(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
        ]);
        if let Some(h) = profile.max_height {
            args.push("-vf".to_string());
            args.push(format!("scale=-2:'min(ih,{})'", h));
        }
        args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            profile.audio_bitrate.clone(),
        ]);
    } else if audio_supported {
        args.extend(["-c".to_string(), "copy".to_string()]);
    } else {
        args.extend([
            "-c:v".to_string(),
            "copy".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            profile.audio_bitrate.clone(),
        ]);
    }

    if profile.faststart {
        args.extend(["-movflags".to_string(), "+faststart".to_string()]);
    }
    args.extend([
        "-f".to_string(),
        "mp4".to_string(),
        output.to_string_lossy().to_string(),
    ]);
    Some(args)
}

/// Downloads media (audio `.mp3` or video+audio `.mp4`) for a video ID or URL via `yt-dlp`.
pub fn download_media(
    ytdlp_path: &str,
    ffmpeg_path: &str,
    format: crate::configuration::DownloadFormat,
    mp4: &crate::configuration::Mp4Config,
    video_id_or_url: &str,
    output_path: &Path,
) -> anyhow::Result<()> {
    if let Some(parent) = output_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let output_template = output_path.with_extension("%(ext)s");
    let url = if video_id_or_url.starts_with("http://") || video_id_or_url.starts_with("https://") {
        video_id_or_url.to_string()
    } else {
        format!("https://www.youtube.com/watch?v={}", video_id_or_url)
    };
    let args = build_ytdlp_download_args(
        ffmpeg_path,
        format,
        mp4,
        &url,
        output_template.to_string_lossy().as_ref(),
    );
    let output = Command::new(ytdlp_path).args(&args).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("yt-dlp download failed: {}", stderr);
    }
    if !output_path.exists() {
        anyhow::bail!(
            "yt-dlp completed without creating expected file {:?} (check that ffmpeg at '{}' is installed)",
            output_path,
            ffmpeg_path
        );
    }
    Ok(())
}

/// Runs FFmpeg post-processing on `input` into `output` when required by `mp4` or audio codec compatibility.
pub fn process_mp4_with_ffmpeg(
    ffmpeg_path: &str,
    input: &Path,
    output: &Path,
    mp4: &crate::configuration::Mp4Config,
    audio_supported: bool,
) -> anyhow::Result<bool> {
    let profile = mp4.resolve_profile();
    let Some(args) = build_ffmpeg_mp4_args(input, output, &profile, audio_supported) else {
        return Ok(false);
    };
    let result = Command::new(ffmpeg_path).args(&args).output()?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        anyhow::bail!("ffmpeg mp4 processing failed: {}", stderr);
    }
    Ok(true)
}

/// Writes artist/title/album and optional lyrics tags onto a downloaded file.
const MP4_SOURCE_URL_MEAN: &str = "com.apple.iTunes";
const MP4_SOURCE_URL_NAME: &str = "AudioSourceUrl";
const MP4_MOOD_NAME: &str = "MOOD";
const MP4_MBID_NAME: &str = "MusicBrainz Track Id";
const ID3_MOOD_DESC: &str = "MOOD";
const ID3_MBID_DESC: &str = "MusicBrainz Track Id";

static FILE_TAG_WRITE_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackTagWritePayload {
    pub genre: Option<String>,
    pub mood: Option<String>,
    pub recording_mbid: Option<String>,
}

impl TrackTagWritePayload {
    pub fn is_empty(&self) -> bool {
        self.genre.as_deref().map(str::trim).unwrap_or("").is_empty()
            && self.mood.as_deref().map(str::trim).unwrap_or("").is_empty()
            && self
                .recording_mbid
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }
}

#[derive(Clone)]
struct Mp4AtomSpan {
    start: usize,
    size: usize,
    header: usize,
    extended: bool,
    fourcc: [u8; 4],
}

impl Mp4AtomSpan {
    fn payload_start(&self) -> usize {
        self.start + self.header
    }
    fn end(&self) -> usize {
        self.start + self.size
    }
    fn len(&self) -> usize {
        self.size
    }
}

fn parse_mp4_atom_spans(data: &[u8], start: usize, end: usize) -> anyhow::Result<Vec<Mp4AtomSpan>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into()?) as usize;
        let fourcc: [u8; 4] = data[pos + 4..pos + 8].try_into()?;
        let (size, header, extended) = if size32 == 1 {
            if pos + 16 > end {
                break;
            }
            let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into()?) as usize;
            (size64, 16, true)
        } else if size32 == 0 {
            (end - pos, 8, false)
        } else {
            (size32, 8, false)
        };
        if size < header || pos + size > end {
            break;
        }
        out.push(Mp4AtomSpan {
            start: pos,
            size,
            header,
            extended,
            fourcc,
        });
        pos += size;
    }
    Ok(out)
}

fn build_empty_mp4_meta_atom() -> Vec<u8> {
    let mut hdlr = Vec::with_capacity(33);
    hdlr.extend_from_slice(&33_u32.to_be_bytes());
    hdlr.extend_from_slice(b"hdlr");
    hdlr.extend_from_slice(&[0u8; 8]);
    hdlr.extend_from_slice(b"mdir");
    hdlr.extend_from_slice(b"appl");
    hdlr.extend_from_slice(&[0u8; 9]);

    let meta_len = (12 + hdlr.len()) as u32;
    let mut meta = Vec::with_capacity(meta_len as usize);
    meta.extend_from_slice(&meta_len.to_be_bytes());
    meta.extend_from_slice(b"meta");
    meta.extend_from_slice(&[0u8; 4]);
    meta.extend_from_slice(&hdlr);
    meta
}

fn shift_mp4_chunk_offsets(
    data: &mut [u8],
    start: usize,
    end: usize,
    threshold: u64,
    delta: u64,
) -> anyhow::Result<()> {
    const CONTAINERS: &[[u8; 4]] = &[*b"trak", *b"mdia", *b"minf", *b"stbl"];
    for span in parse_mp4_atom_spans(data, start, end)? {
        if CONTAINERS.contains(&span.fourcc) {
            shift_mp4_chunk_offsets(data, span.payload_start(), span.end(), threshold, delta)?;
        } else if &span.fourcc == b"stco" {
            let base = span.payload_start();
            if base + 8 <= span.end() {
                let count = u32::from_be_bytes(data[base + 4..base + 8].try_into()?) as usize;
                for i in 0..count {
                    let off = base + 8 + i * 4;
                    if off + 4 > span.end() {
                        break;
                    }
                    let val = u32::from_be_bytes(data[off..off + 4].try_into()?) as u64;
                    if val >= threshold {
                        let updated = (val + delta) as u32;
                        data[off..off + 4].copy_from_slice(&updated.to_be_bytes());
                    }
                }
            }
        } else if &span.fourcc == b"co64" {
            let base = span.payload_start();
            if base + 8 <= span.end() {
                let count = u32::from_be_bytes(data[base + 4..base + 8].try_into()?) as usize;
                for i in 0..count {
                    let off = base + 8 + i * 8;
                    if off + 8 > span.end() {
                        break;
                    }
                    let val = u64::from_be_bytes(data[off..off + 8].try_into()?);
                    if val >= threshold {
                        let updated = val + delta;
                        data[off..off + 8].copy_from_slice(&updated.to_be_bytes());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Ensures `moov/udta/meta` exists before `lofty` writes MP4 tags when `moov` precedes `mdat`,
/// preventing lofty 0.21.1 from leaving `stco`/`co64` offsets stale in its `udta`/`meta` creation path.
pub fn ensure_mp4_meta_for_faststart(path: &Path) -> anyhow::Result<()> {
    use std::io::{Seek, SeekFrom, Write};

    let mut data = std::fs::read(path)?;
    let top_atoms = parse_mp4_atom_spans(&data, 0, data.len())?;
    let Some(moov) = top_atoms.iter().find(|a| &a.fourcc == b"moov").cloned() else {
        return Ok(());
    };
    let Some(mdat) = top_atoms.iter().find(|a| &a.fourcc == b"mdat").cloned() else {
        return Ok(());
    };
    if moov.start > mdat.start || moov.extended {
        return Ok(());
    }

    let moov_children = parse_mp4_atom_spans(&data, moov.payload_start(), moov.end())?;
    let existing_udta = moov_children.iter().find(|a| &a.fourcc == b"udta").cloned();

    let (insert_pos, insert_bytes, update_udta_at): (usize, Vec<u8>, Option<(usize, u32)>) =
        if let Some(ref udta) = existing_udta {
            if udta.extended {
                return Ok(());
            }
            let udta_children = parse_mp4_atom_spans(&data, udta.payload_start(), udta.end())?;
            if udta_children.iter().any(|a| &a.fourcc == b"meta") {
                return Ok(());
            }
            let meta = build_empty_mp4_meta_atom();
            let new_udta_size = (udta.len() + meta.len()) as u32;
            (udta.payload_start(), meta, Some((udta.start, new_udta_size)))
        } else {
            let meta = build_empty_mp4_meta_atom();
            let mut udta = Vec::with_capacity(8 + meta.len());
            udta.extend_from_slice(&((8 + meta.len()) as u32).to_be_bytes());
            udta.extend_from_slice(b"udta");
            udta.extend_from_slice(&meta);
            (moov.end(), udta, None)
        };

    let delta = insert_bytes.len() as u64;
    if let Some((udta_start, new_udta_size)) = update_udta_at {
        data[udta_start..udta_start + 4].copy_from_slice(&new_udta_size.to_be_bytes());
    }
    let new_moov_size = (moov.len() + insert_bytes.len()) as u32;
    data[moov.start..moov.start + 4].copy_from_slice(&new_moov_size.to_be_bytes());

    shift_mp4_chunk_offsets(
        &mut data,
        moov.payload_start(),
        moov.end(),
        insert_pos as u64,
        delta,
    )?;
    data.splice(insert_pos..insert_pos, insert_bytes);

    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&data)?;
    Ok(())
}

/// Reads the embedded source URL across standard tags and MP4 iTunes freeform atoms.
pub fn read_audio_source_url(path: &Path, tagged_file: &lofty::file::TaggedFile) -> Option<String> {
    use lofty::config::ParseOptions;
    use lofty::file::{AudioFile, FileType, TaggedFileExt};
    use lofty::mp4::{AtomData, AtomIdent, Mp4File};
    use lofty::tag::{ItemKey, ItemValue};

    if let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
        && let Some(item) = tag.get(&ItemKey::AudioSourceUrl)
    {
        match item.value() {
            ItemValue::Locator(s) | ItemValue::Text(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            _ => {}
        }
    }

    if tagged_file.file_type() == FileType::Mp4
        && let Ok(mut file) = std::fs::File::open(path)
        && let Ok(mp4) = Mp4File::read_from(&mut file, ParseOptions::new().read_properties(false))
        && let Some(ilst) = mp4.ilst()
    {
        let ident = AtomIdent::Freeform {
            mean: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_MEAN),
            name: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_NAME),
        };
        if let Some(atom) = ilst.get(&ident) {
            for data in atom.data() {
                if let AtomData::UTF8(s) | AtomData::UTF16(s) = data {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }

    None
}

fn normalize_id3_picture_descriptions(id3: &mut lofty::id3::v2::Id3v2Tag) {
    let apic_id = lofty::id3::v2::FrameId::Valid(std::borrow::Cow::Borrowed("APIC"));
    let frames: Vec<_> = id3.remove(&apic_id).collect();
    for mut frame in frames {
        if let lofty::id3::v2::Frame::Picture(ref mut attached) = frame
            && attached.picture.description().is_none()
        {
            attached.picture.set_description(Some(String::new()));
        }
        let _ = id3.insert(frame);
    }
}

fn apply_id3v2_metadata_fields(
    id3: &mut lofty::id3::v2::Id3v2Tag,
    payload: &TrackTagWritePayload,
    overwrite: bool,
) -> bool {
    use lofty::tag::Accessor;
    let mut changed = false;

    if let Some(genre) = payload.genre.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let has_genre = id3.genre().map(|g| !g.trim().is_empty()).unwrap_or(false);
        if overwrite || !has_genre {
            id3.set_genre(genre.to_string());
            changed = true;
        }
    }

    if let Some(mood) = payload.mood.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let has_mood = id3
            .get_user_text(ID3_MOOD_DESC)
            .map(|m| !m.trim().is_empty())
            .unwrap_or(false);
        if overwrite || !has_mood {
            id3.insert_user_text(ID3_MOOD_DESC.to_string(), mood.to_string());
            changed = true;
        }
    }

    if let Some(mbid) = payload
        .recording_mbid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let has_mbid = id3
            .get_user_text(ID3_MBID_DESC)
            .map(|m| !m.trim().is_empty())
            .unwrap_or(false);
        if overwrite || !has_mbid {
            id3.insert_user_text(ID3_MBID_DESC.to_string(), mbid.to_string());
            changed = true;
        }
    }

    changed
}

fn apply_mp4_metadata_fields(
    ilst: &mut lofty::mp4::Ilst,
    payload: &TrackTagWritePayload,
    overwrite: bool,
) -> bool {
    use lofty::mp4::{Atom, AtomData, AtomIdent};
    use lofty::tag::Accessor;
    let mut changed = false;

    if let Some(genre) = payload.genre.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let has_genre = ilst.genre().map(|g| !g.trim().is_empty()).unwrap_or(false);
        if overwrite || !has_genre {
            ilst.set_genre(genre.to_string());
            changed = true;
        }
    }

    let mood_ident = AtomIdent::Freeform {
        mean: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_MEAN),
        name: std::borrow::Cow::Borrowed(MP4_MOOD_NAME),
    };
    if let Some(mood) = payload.mood.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let has_mood = ilst
            .get(&mood_ident)
            .map(|a| {
                a.data().any(|d| {
                    matches!(d, AtomData::UTF8(s) | AtomData::UTF16(s) if !s.trim().is_empty())
                })
            })
            .unwrap_or(false);
        if overwrite || !has_mood {
            ilst.replace_atom(Atom::new(mood_ident, AtomData::UTF8(mood.to_string())));
            changed = true;
        }
    }

    let mbid_ident = AtomIdent::Freeform {
        mean: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_MEAN),
        name: std::borrow::Cow::Borrowed(MP4_MBID_NAME),
    };
    if let Some(mbid) = payload
        .recording_mbid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let has_mbid = ilst
            .get(&mbid_ident)
            .map(|a| {
                a.data().any(|d| {
                    matches!(d, AtomData::UTF8(s) | AtomData::UTF16(s) if !s.trim().is_empty())
                })
            })
            .unwrap_or(false);
        if overwrite || !has_mbid {
            ilst.replace_atom(Atom::new(mbid_ident, AtomData::UTF8(mbid.to_string())));
            changed = true;
        }
    }

    changed
}

#[allow(dead_code)]
pub fn tag_file(
    path: &Path,
    artists: &[String],
    title: &str,
    album: Option<&str>,
    url: &str,
    lyrics: Option<&str>,
) -> anyhow::Result<()> {
    tag_file_with_metadata(
        path,
        artists,
        title,
        album,
        url,
        lyrics,
        &TrackTagWritePayload::default(),
    )
}

pub fn tag_file_with_metadata(
    path: &Path,
    artists: &[String],
    title: &str,
    album: Option<&str>,
    url: &str,
    lyrics: Option<&str>,
    extra: &TrackTagWritePayload,
) -> anyhow::Result<()> {
    use lofty::config::{ParseOptions, WriteOptions};
    use lofty::file::{AudioFile, FileType, TaggedFileExt};
    use lofty::mp4::{Atom, AtomData, AtomIdent, Mp4File};
    use lofty::mpeg::MpegFile;
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::probe::Probe;
    use lofty::tag::{Accessor, ItemKey, ItemValue, Tag, TagExt, TagItem, TagType};

    let _guard = FILE_TAG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut tagged_file = Probe::open(path)?.read()?;
    let artist_str = if artists.is_empty() {
        "Unknown Artist".to_string()
    } else {
        artists.join(", ")
    };
    let album_str = album.unwrap_or(title).to_string();
    let thumb_path = path.with_extension("jpg");

    if tagged_file.file_type() == FileType::Mp4 {
        drop(tagged_file);
        ensure_mp4_meta_for_faststart(path)?;
        let mut mp4_file = {
            let mut file = std::fs::File::open(path)?;
            Mp4File::read_from(&mut file, ParseOptions::new())?
        };
        let mut ilst = mp4_file.remove_ilst().unwrap_or_default();
        ilst.set_artist(artist_str);
        ilst.set_title(title.to_string());
        ilst.set_album(album_str);
        ilst.replace_atom(Atom::new(
            AtomIdent::Freeform {
                mean: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_MEAN),
                name: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_NAME),
            },
            AtomData::UTF8(url.to_string()),
        ));
        if let Some(lyr) = lyrics {
            ilst.replace_atom(Atom::new(
                AtomIdent::Fourcc(*b"\xa9lyr"),
                AtomData::UTF8(lyr.to_string()),
            ));
        }
        apply_mp4_metadata_fields(&mut ilst, extra, true);
        if thumb_path.exists() {
            if let Ok(pic_data) = std::fs::read(&thumb_path) {
                let pic = Picture::new_unchecked(
                    PictureType::CoverFront,
                    Some(MimeType::Jpeg),
                    Some(String::new()),
                    pic_data,
                );
                ilst.remove_pictures();
                ilst.insert_picture(pic);
            }
            let _ = std::fs::remove_file(&thumb_path);
        }
        ilst.save_to_path(path, WriteOptions::default())?;
        return Ok(());
    }

    let is_mpeg = tagged_file.file_type() == FileType::Mpeg;
    let tag_type = tagged_file.primary_tag_type();

    if tagged_file.primary_tag().is_none() {
        tagged_file.insert_tag(Tag::new(tag_type));
    }

    let tag = tagged_file
        .primary_tag_mut()
        .expect("tag was just inserted if missing");
    tag.set_artist(artist_str);
    tag.set_title(title.to_string());
    tag.set_album(album_str);

    if let Some(genre) = extra.genre.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        tag.set_genre(genre.to_string());
    }
    if !is_mpeg {
        if let Some(mood) = extra.mood.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            tag.insert(TagItem::new(
                ItemKey::Mood,
                ItemValue::Text(mood.to_string()),
            ));
        }
        if let Some(mbid) = extra
            .recording_mbid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            tag.insert(TagItem::new(
                ItemKey::MusicBrainzRecordingId,
                ItemValue::Text(mbid.to_string()),
            ));
        }
    }

    tag.insert(TagItem::new(
        ItemKey::AudioSourceUrl,
        ItemValue::Locator(url.to_string()),
    ));

    if let Some(lyr) = lyrics {
        tag.insert(TagItem::new(
            ItemKey::Lyrics,
            ItemValue::Text(lyr.to_string()),
        ));
    }

    if thumb_path.exists() {
        if let Ok(pic_data) = std::fs::read(&thumb_path) {
            let pic = Picture::new_unchecked(
                PictureType::CoverFront,
                Some(MimeType::Jpeg),
                Some(String::new()),
                pic_data,
            );
            tag.push_picture(pic);
        }
        let _ = std::fs::remove_file(thumb_path);
    }

    let mut write_options = WriteOptions::new();
    if tag_type == TagType::Id3v2 {
        write_options.use_id3v23(true);
    }
    tag.save_to_path(path, write_options)?;

    if is_mpeg
        && (extra
            .mood
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some()
            || extra
                .recording_mbid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some())
    {
        let mut mp3_file = {
            let mut file = std::fs::File::open(path)?;
            MpegFile::read_from(&mut file, ParseOptions::new().read_properties(false))?
        };
        let mut id3 = mp3_file.remove_id3v2().unwrap_or_default();
        if apply_id3v2_metadata_fields(&mut id3, extra, true) {
            normalize_id3_picture_descriptions(&mut id3);
            let mut opts = WriteOptions::new();
            opts.use_id3v23(true);
            id3.save_to_path(path, opts)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct TrackFileMetadata {
    pub artists: Vec<String>,
    pub title: String,
    pub album: Option<String>,
    pub duration_secs: Option<f64>,
    pub video_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct YtdlpSubtitleFormat {
    #[serde(default)]
    pub ext: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct YtdlpVideoLyricsInfo {
    #[serde(default)]
    pub subtitles: HashMap<String, Vec<YtdlpSubtitleFormat>>,
    #[serde(default)]
    pub description: Option<String>,
}

fn split_artist_credits(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(", ") {
        for sub in part.split(" & ") {
            let trimmed = sub.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

pub fn read_track_metadata(path: &Path) -> TrackFileMetadata {
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::Accessor;

    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let (fallback_artists, fallback_title) = if let Some((a, t)) = stem.split_once(" - ") {
        (split_artist_credits(a), t.trim().to_string())
    } else {
        (Vec::new(), stem.clone())
    };

    let Ok(probe) = Probe::open(path) else {
        return TrackFileMetadata {
            artists: fallback_artists,
            title: fallback_title,
            album: None,
            duration_secs: None,
            video_url: None,
        };
    };
    let Ok(tagged_file) = probe.read() else {
        return TrackFileMetadata {
            artists: fallback_artists,
            title: fallback_title,
            album: None,
            duration_secs: None,
            video_url: None,
        };
    };

    let dur = tagged_file.properties().duration().as_secs_f64();
    let duration_secs = if dur > 0.0 { Some(dur) } else { None };
    let video_url = read_audio_source_url(path, &tagged_file);
    let tag = tagged_file.primary_tag().or_else(|| tagged_file.first_tag());

    let (artists, title, album) = if let Some(t) = tag {
        let artists = t
            .artist()
            .map(|a| split_artist_credits(a.as_ref()))
            .filter(|v| !v.is_empty())
            .unwrap_or(fallback_artists);
        let title = t
            .title()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_title);
        let album = t
            .album()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        (artists, title, album)
    } else {
        (fallback_artists, fallback_title, None)
    };

    TrackFileMetadata {
        artists,
        title,
        album,
        duration_secs,
        video_url,
    }
}

/// Reads normalized genre and mood tags embedded in a single local audio/MP4 file.
pub fn read_track_genre_and_mood(path: &Path) -> Vec<String> {
    use lofty::config::ParseOptions;
    use lofty::file::{AudioFile, FileType, TaggedFileExt};
    use lofty::mpeg::MpegFile;
    use lofty::probe::Probe;
    use lofty::tag::ItemKey;

    let Ok(probe) = Probe::open(path) else {
        return Vec::new();
    };
    let Ok(tagged_file) = probe.read() else {
        return Vec::new();
    };

    let mut raw = Vec::new();
    let push_split = |text: &str, out: &mut Vec<String>| {
        for part in text.split([',', ';', '/']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    };

    if let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
    {
        for g in tag.get_strings(&ItemKey::Genre) {
            push_split(g, &mut raw);
        }
        for m in tag.get_strings(&ItemKey::Mood) {
            push_split(m, &mut raw);
        }
    }

    if tagged_file.file_type() == FileType::Mpeg
        && let Ok(mut file) = std::fs::File::open(path)
        && let Ok(mp3) = MpegFile::read_from(&mut file, ParseOptions::new().read_properties(false))
        && let Some(id3) = mp3.id3v2()
    {
        if let Some(genres) = id3.genres() {
            for g in genres {
                push_split(g, &mut raw);
            }
        }
        if let Some(mood) = id3.get_user_text(ID3_MOOD_DESC) {
            push_split(mood, &mut raw);
        }
    }

    super::tags::normalize_tag_list(&raw)
}

pub fn read_track_recording_mbid(path: &Path) -> Option<String> {
    use lofty::config::ParseOptions;
    use lofty::file::{AudioFile, FileType, TaggedFileExt};
    use lofty::mp4::{AtomData, AtomIdent, Mp4File};
    use lofty::mpeg::MpegFile;
    use lofty::probe::Probe;
    use lofty::tag::ItemKey;

    let tagged_file = Probe::open(path).ok()?.read().ok()?;
    if let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
        && let Some(mbid) = tag
            .get_strings(&ItemKey::MusicBrainzRecordingId)
            .map(str::trim)
            .find(|s| !s.is_empty())
    {
        return Some(mbid.to_string());
    }

    match tagged_file.file_type() {
        FileType::Mp4 => {
            let mut file = std::fs::File::open(path).ok()?;
            let mp4 =
                Mp4File::read_from(&mut file, ParseOptions::new().read_properties(false)).ok()?;
            let ilst = mp4.ilst()?;
            let ident = AtomIdent::Freeform {
                mean: std::borrow::Cow::Borrowed(MP4_SOURCE_URL_MEAN),
                name: std::borrow::Cow::Borrowed(MP4_MBID_NAME),
            };
            let atom = ilst.get(&ident)?;
            atom.data().find_map(|d| match d {
                AtomData::UTF8(s) | AtomData::UTF16(s) if !s.trim().is_empty() => {
                    Some(s.trim().to_string())
                }
                _ => None,
            })
        }
        FileType::Mpeg => {
            let mut file = std::fs::File::open(path).ok()?;
            let mp3 =
                MpegFile::read_from(&mut file, ParseOptions::new().read_properties(false)).ok()?;
            let id3 = mp3.id3v2()?;
            id3.get_user_text(ID3_MBID_DESC)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        }
        _ => None,
    }
}

pub fn embed_tags_only(path: &Path, payload: &TrackTagWritePayload) -> anyhow::Result<bool> {
    use lofty::config::{ParseOptions, WriteOptions};
    use lofty::file::{AudioFile, FileType, TaggedFileExt};
    use lofty::mp4::Mp4File;
    use lofty::mpeg::MpegFile;
    use lofty::probe::Probe;
    use lofty::tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType};

    if payload.is_empty() {
        return Ok(false);
    }

    let _guard = FILE_TAG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut tagged_file = Probe::open(path)?.read()?;
    match tagged_file.file_type() {
        FileType::Mp4 => {
            drop(tagged_file);
            ensure_mp4_meta_for_faststart(path)?;
            let mut mp4_file = {
                let mut file = std::fs::File::open(path)?;
                Mp4File::read_from(&mut file, ParseOptions::new().read_properties(false))?
            };
            let mut ilst = mp4_file.remove_ilst().unwrap_or_default();
            if !apply_mp4_metadata_fields(&mut ilst, payload, false) {
                return Ok(false);
            }
            ilst.save_to_path(path, WriteOptions::default())?;
            Ok(true)
        }
        FileType::Mpeg => {
            drop(tagged_file);
            let mut mp3_file = {
                let mut file = std::fs::File::open(path)?;
                MpegFile::read_from(&mut file, ParseOptions::new().read_properties(false))?
            };
            let mut id3 = mp3_file.remove_id3v2().unwrap_or_default();
            if !apply_id3v2_metadata_fields(&mut id3, payload, false) {
                return Ok(false);
            }
            normalize_id3_picture_descriptions(&mut id3);
            let mut write_options = WriteOptions::new();
            write_options.use_id3v23(true);
            id3.save_to_path(path, write_options)?;
            Ok(true)
        }
        _ => {
            let tag_type = tagged_file.primary_tag_type();
            if matches!(tag_type, TagType::Id3v1 | TagType::RiffInfo | TagType::AiffText) {
                return Ok(false);
            }
            if tagged_file.primary_tag().is_none() {
                tagged_file.insert_tag(Tag::new(tag_type));
            }
            let tag = tagged_file
                .primary_tag_mut()
                .ok_or_else(|| anyhow::anyhow!("missing primary tag container"))?;
            let mut changed = false;
            if let Some(genre) = payload.genre.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && tag.get_strings(&ItemKey::Genre).next().is_none()
            {
                tag.insert(TagItem::new(
                    ItemKey::Genre,
                    ItemValue::Text(genre.to_string()),
                ));
                changed = true;
            }
            if let Some(mood) = payload.mood.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && tag.get_strings(&ItemKey::Mood).next().is_none()
            {
                tag.insert(TagItem::new(
                    ItemKey::Mood,
                    ItemValue::Text(mood.to_string()),
                ));
                changed = true;
            }
            if let Some(mbid) = payload
                .recording_mbid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && tag.get_strings(&ItemKey::MusicBrainzRecordingId).next().is_none()
            {
                tag.insert(TagItem::new(
                    ItemKey::MusicBrainzRecordingId,
                    ItemValue::Text(mbid.to_string()),
                ));
                changed = true;
            }
            if !changed {
                return Ok(false);
            }
            tagged_file.save_to_path(path, WriteOptions::default())?;
            Ok(true)
        }
    }
}

pub fn embed_lyrics_only(path: &Path, lyrics_content: &str) -> anyhow::Result<()> {
    use lofty::config::WriteOptions;
    use lofty::file::{FileType, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType};

    let _guard = FILE_TAG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut tagged_file = Probe::open(path)?.read()?;
    if tagged_file.file_type() == FileType::Mp4 {
        drop(tagged_file);
        ensure_mp4_meta_for_faststart(path)?;
        tagged_file = Probe::open(path)?.read()?;
    }
    let tag_type = tagged_file.primary_tag_type();

    if tagged_file.primary_tag().is_none() {
        tagged_file.insert_tag(Tag::new(tag_type));
    }

    let tag = tagged_file
        .primary_tag_mut()
        .expect("tag was just inserted if missing");
    tag.remove_key(&ItemKey::Lyrics);
    tag.insert(TagItem::new(
        ItemKey::Lyrics,
        ItemValue::Text(lyrics_content.to_string()),
    ));

    let mut write_options = WriteOptions::new();
    if tag_type == TagType::Id3v2 {
        // lofty 0.21 writes a single 0x00 terminator byte for UTF-16 APIC frames when
        // description is None (including empty descriptions decoded back as None),
        // which breaks subsequent UTF-16 BOM reads unless normalized to Some("").
        for idx in 0..tag.pictures().len() {
            if tag.pictures()[idx].description().is_none() {
                let mut pic = tag.pictures()[idx].clone();
                pic.set_description(Some(String::new()));
                tag.set_picture(idx, pic);
            }
        }
        write_options.use_id3v23(true);
    }
    tag.save_to_path(path, write_options)?;
    Ok(())
}

pub fn fetch_video_lyrics_info(
    ytdlp_path: &str,
    video_url_or_id: &str,
) -> Option<YtdlpVideoLyricsInfo> {
    let trimmed = video_url_or_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://www.youtube.com/watch?v={}", trimmed)
    };

    let output = Command::new(ytdlp_path)
        .arg("--dump-json")
        .arg("--skip-download")
        .arg("--no-warnings")
        .arg("--no-playlist")
        .arg(&url)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }
    serde_json::from_slice::<YtdlpVideoLyricsInfo>(&output.stdout).ok()
}

/// Writes companion `.lrc` file inside a `lyrics/` subdirectory alongside the given audio file path.
pub fn save_lrc_file(path: &Path, content: &str) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let lyrics_dir = parent.join("lyrics");
    std::fs::create_dir_all(&lyrics_dir)?;
    let file_stem = path.file_stem().unwrap_or_default();
    let lrc_path = lyrics_dir.join(format!("{}.lrc", file_stem.to_string_lossy()));
    std::fs::write(lrc_path, content)?;
    Ok(())
}

/// Builds the search query for a `RecommendedTrack`.
pub fn search_query(track: &RecommendedTrack) -> String {
    if track.artists.is_empty() {
        track.title.clone()
    } else {
        format!("{} - {}", track.artists.join(", "), track.title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_url() {
        assert!(is_url("https://www.youtube.com/watch?v=123"));
        assert!(is_url("http://example.com/audio.mp3"));
        assert!(is_url("www.youtube.com/watch?v=123"));
        assert!(is_url("youtu.be/12345"));
        assert!(!is_url("daft punk get lucky"));
        assert!(!is_url("coldplay - yellow"));
    }

    #[test]
    fn test_parse_candidate_piped_cover() {
        let candidate = YtdlpCandidate {
            id: "vid3e9".to_string(),
            title: "Soulful Street Piano Cover | Jamie Duffy - Solas | YUKI PIANO".to_string(),
            duration: Some(210.0),
            uploader: Some("YUKI PIANO ".to_string()),
            channel: Some("YUKI PIANO ".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "Solas Yuki Piano");
        assert_eq!(
            track.artists,
            vec!["Jamie Duffy".to_string(), "YUKI PIANO".to_string()]
        );
        assert_eq!(track.title, "Solas");
        assert_eq!(track.source_artist, "Search");
        assert_eq!(track.video_id, Some("vid3e9".to_string()));
    }

    #[test]
    fn test_parse_candidate_performer_cover() {
        let candidate = YtdlpCandidate {
            id: "vid_time".to_string(),
            title: "Hans Zimmer - Time | Street Piano | YUKI PIANO".to_string(),
            duration: Some(270.0),
            uploader: Some("YUKI PIANO".to_string()),
            channel: Some("YUKI PIANO".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "Hans Zimmer Time");
        assert_eq!(
            track.artists,
            vec!["Hans Zimmer".to_string(), "YUKI PIANO".to_string()]
        );
        assert_eq!(track.title, "Time");
    }

    #[test]
    fn test_parse_candidate_featured_artists() {
        let candidate = YtdlpCandidate {
            id: "vid_lucky".to_string(),
            title: "Daft Punk - Get Lucky (Official Audio) ft. Pharrell Williams, Nile Rodgers"
                .to_string(),
            duration: Some(248.0),
            uploader: Some("Daft Punk".to_string()),
            channel: Some("Daft Punk".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "get lucky");
        assert_eq!(
            track.artists,
            vec![
                "Daft Punk".to_string(),
                "Pharrell Williams".to_string(),
                "Nile Rodgers".to_string()
            ]
        );
        assert_eq!(track.title, "Get Lucky");
    }

    #[test]
    fn test_parse_candidate_safe_and_sound() {
        let candidate = YtdlpCandidate {
            id: "mc9LKJMedaY".to_string(),
            title:
                "[Electro] - Nitro Fun - Safe & Sound (feat. Danyka Nadeau) [Monstercat Release]"
                    .to_string(),
            duration: Some(245.0),
            uploader: Some("Monstercat Uncaged".to_string()),
            channel: Some("Monstercat Uncaged".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "Nitro Fun - Safe & Sound");
        assert_eq!(
            track.artists,
            vec!["Nitro Fun".to_string(), "Danyka Nadeau".to_string()]
        );
        assert_eq!(track.title, "Safe & Sound");
    }

    #[test]
    fn test_parse_candidate_duumu_talk() {
        let candidate = YtdlpCandidate {
            id: "vid_talk".to_string(),
            title: "Duumu & ÊMIA - Talk! [Monstercat Lyric Video]".to_string(),
            duration: Some(180.0),
            uploader: Some("Monstercat Instinct".to_string()),
            channel: Some("Monstercat Instinct".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "Duumu Talk");
        assert_eq!(track.artists, vec!["Duumu".to_string(), "ÊMIA".to_string()]);
        assert_eq!(track.title, "Talk!");
    }

    #[test]
    fn test_parse_candidate_clutter_stripping() {
        let candidate = YtdlpCandidate {
            id: "vid_queen".to_string(),
            title: "Queen - Bohemian Rhapsody (Lyrics)".to_string(),
            duration: Some(355.0),
            uploader: Some("7clouds Rock".to_string()),
            channel: Some("7clouds Rock".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "bohemian rhapsody");
        assert_eq!(track.artists, vec!["Queen".to_string()]);
        assert_eq!(track.title, "Bohemian Rhapsody");
    }

    #[test]
    fn test_parse_candidate_official_video_clutter() {
        let candidate = YtdlpCandidate {
            id: "vid_yellow".to_string(),
            title: "Coldplay - Yellow (Official Video)".to_string(),
            duration: Some(269.0),
            uploader: Some("Coldplay".to_string()),
            channel: Some("Coldplay".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "coldplay yellow");
        assert_eq!(track.artists, vec!["Coldplay".to_string()]);
        assert_eq!(track.title, "Yellow");
    }

    #[test]
    fn test_parse_candidate_topic_channel_fallback() {
        let candidate = YtdlpCandidate {
            id: "vid456".to_string(),
            title: "Viva La Vida".to_string(),
            duration: Some(240.0),
            uploader: Some("Coldplay - Topic".to_string()),
            channel: Some("Coldplay - Topic".to_string()),
            artist: None,
            track: None,
        };
        let track = parse_candidate(candidate, "https://www.youtube.com/watch?v=vid456");
        assert_eq!(track.artists, vec!["Coldplay".to_string()]);
        assert_eq!(track.title, "Viva La Vida");
        assert_eq!(track.source_artist, "URL");
        assert_eq!(track.video_id, Some("vid456".to_string()));
    }

    #[test]
    fn test_save_lrc_file() {
        let temp_dir = std::env::temp_dir().join("retro_player_test_ytdlp_lyrics");
        std::fs::create_dir_all(&temp_dir).unwrap();
        let audio_path = temp_dir.join("test_song.mp3");
        let lrc_path = temp_dir.join("lyrics").join("test_song.lrc");

        let lrc_content = "[00:10.00] Test line\n";
        save_lrc_file(&audio_path, lrc_content).unwrap();

        assert!(lrc_path.exists());
        let read_back = std::fs::read_to_string(&lrc_path).unwrap();
        assert_eq!(read_back, lrc_content);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    fn write_minimal_mp3(path: &Path) {
        let mut frame = vec![0u8; 417 * 2];
        for off in [0usize, 417usize] {
            frame[off] = 0xFF;
            frame[off + 1] = 0xFB;
            frame[off + 2] = 0x90;
            frame[off + 3] = 0x00;
        }
        std::fs::write(path, &frame).unwrap();
    }

    #[test]
    fn test_read_track_metadata_from_tags_and_filename_fallback() {
        let root = std::env::temp_dir().join(format!("retro_test_meta_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let tagged_mp3 = root.join("Ignored - Filename.mp3");
        write_minimal_mp3(&tagged_mp3);
        tag_file(
            &tagged_mp3,
            &["Duumu".to_string(), "ÊMIA".to_string()],
            "Forward",
            Some("Forward EP"),
            "https://www.youtube.com/watch?v=Ba_n0eHnNDc",
            None,
        )
        .unwrap();

        let meta = read_track_metadata(&tagged_mp3);
        assert_eq!(meta.artists, vec!["Duumu".to_string(), "ÊMIA".to_string()]);
        assert_eq!(meta.title, "Forward");
        assert_eq!(meta.album.as_deref(), Some("Forward EP"));
        assert_eq!(
            meta.video_url.as_deref(),
            Some("https://www.youtube.com/watch?v=Ba_n0eHnNDc")
        );

        let untagged_mp3 = root.join("Summer Was Fun, Q'AILA - Hold On.mp3");
        write_minimal_mp3(&untagged_mp3);
        let fallback_meta = read_track_metadata(&untagged_mp3);
        assert_eq!(
            fallback_meta.artists,
            vec!["Summer Was Fun".to_string(), "Q'AILA".to_string()]
        );
        assert_eq!(fallback_meta.title, "Hold On");
        assert_eq!(fallback_meta.video_url, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_embed_lyrics_only_preserves_existing_tags_and_artwork() {
        use lofty::file::TaggedFileExt;
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::probe::Probe;
        use lofty::tag::{Accessor, ItemKey, ItemValue, TagExt};

        let root = std::env::temp_dir().join(format!("retro_test_embed_only_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mp3 = root.join("Track.mp3");
        write_minimal_mp3(&mp3);
        tag_file(
            &mp3,
            &["Taylor Swift".to_string()],
            "willow",
            Some("evermore"),
            "https://www.youtube.com/watch?v=RsEZmictANA",
            Some("old plain lyrics"),
        )
        .unwrap();

        {
            let mut tf = Probe::open(&mp3).unwrap().read().unwrap();
            let tag = tf.primary_tag_mut().unwrap();
            tag.push_picture(Picture::new_unchecked(
                PictureType::CoverFront,
                Some(MimeType::Jpeg),
                Some(String::new()),
                vec![0xFF, 0xD8, 0xFF, 0xD9],
            ));
            let mut opts = lofty::config::WriteOptions::new();
            opts.use_id3v23(true);
            tag.save_to_path(&mp3, opts).unwrap();
        }

        embed_lyrics_only(&mp3, "[00:12.15] <00:12.15>Updated").unwrap();

        let tf = Probe::open(&mp3).unwrap().read().unwrap();
        let tag = tf.primary_tag().unwrap();
        assert_eq!(tag.artist().as_deref(), Some("Taylor Swift"));
        assert_eq!(tag.title().as_deref(), Some("willow"));
        assert_eq!(tag.album().as_deref(), Some("evermore"));
        assert_eq!(tag.pictures().len(), 1);
        let woas = tag.get(&ItemKey::AudioSourceUrl).and_then(|item| match item.value() {
            ItemValue::Locator(s) | ItemValue::Text(s) => Some(s.as_str()),
            _ => None,
        });
        assert_eq!(woas, Some("https://www.youtube.com/watch?v=RsEZmictANA"));
        let lyrics_items: Vec<_> = tag.get_strings(&ItemKey::Lyrics).collect();
        assert_eq!(lyrics_items, vec!["[00:12.15] <00:12.15>Updated"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_mp4_tag_file_read_metadata_and_embed_lyrics_only_preserve_all_atoms() {
        use lofty::file::{AudioFile, TaggedFileExt};
        use lofty::mp4::{AtomData, AtomIdent, Mp4File};
        use lofty::probe::Probe;
        use lofty::tag::{Accessor, ItemKey};

        let root =
            std::env::temp_dir().join(format!("retro_test_mp4_tags_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mp4 = root.join("Ignored - Name.mp4");
        crate::playback::write_minimal_mp4(&mp4).unwrap();
        let thumb = mp4.with_extension("jpg");
        std::fs::write(&thumb, &[0xFF, 0xD8, 0xFF, 0xD9]).unwrap();

        tag_file(
            &mp4,
            &["Duumu".to_string(), "ÊMIA".to_string()],
            "Forward",
            Some("Forward EP"),
            "https://www.youtube.com/watch?v=Ba_n0eHnNDc",
            Some("[00:01.00] Old sentence"),
        )
        .unwrap();
        assert!(!thumb.exists());

        let meta = read_track_metadata(&mp4);
        assert_eq!(meta.artists, vec!["Duumu".to_string(), "ÊMIA".to_string()]);
        assert_eq!(meta.title, "Forward");
        assert_eq!(meta.album.as_deref(), Some("Forward EP"));
        assert_eq!(
            meta.video_url.as_deref(),
            Some("https://www.youtube.com/watch?v=Ba_n0eHnNDc")
        );
        assert!(meta.duration_secs.is_some());

        embed_lyrics_only(&mp4, "[00:01.00] <00:01.00>Updated <00:01.50>word").unwrap();

        let tf = Probe::open(&mp4).unwrap().read().unwrap();
        let tag = tf.primary_tag().unwrap();
        assert_eq!(tag.artist().as_deref(), Some("Duumu, ÊMIA"));
        assert_eq!(tag.title().as_deref(), Some("Forward"));
        assert_eq!(tag.album().as_deref(), Some("Forward EP"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(
            tag.get_string(&ItemKey::Lyrics),
            Some("[00:01.00] <00:01.00>Updated <00:01.50>word")
        );
        assert_eq!(
            read_audio_source_url(&mp4, &tf).as_deref(),
            Some("https://www.youtube.com/watch?v=Ba_n0eHnNDc")
        );

        let mut f = std::fs::File::open(&mp4).unwrap();
        let mp4_file =
            Mp4File::read_from(&mut f, lofty::config::ParseOptions::new().read_properties(false))
                .unwrap();
        let ilst = mp4_file.ilst().unwrap();
        assert!(ilst
            .get(&AtomIdent::Freeform {
                mean: std::borrow::Cow::Borrowed("com.apple.iTunes"),
                name: std::borrow::Cow::Borrowed("AudioSourceUrl"),
            })
            .is_some_and(|atom| atom
                .data()
                .any(|d| matches!(d, AtomData::UTF8(s) if s == "https://www.youtube.com/watch?v=Ba_n0eHnNDc"))));

        // Verify stco/co64 offsets in faststart MP4 remain valid for playback after lofty writes.
        let mut dec = crate::playback::SymphoniaStreamDecoder::open(&mp4).unwrap();
        use kira::sound::streaming::Decoder;
        assert_eq!(dec.decode().unwrap().len(), 1024);
        assert_eq!(dec.seek(0).unwrap(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_build_ytdlp_download_args_mp3_and_mp4_modes() {
        use crate::configuration::{DownloadFormat, Mp4Config, Mp4Preset};

        let mp3_args = build_ytdlp_download_args(
            "ffmpeg",
            DownloadFormat::Mp3,
            &Mp4Config::default(),
            "https://www.youtube.com/watch?v=abc",
            "out.%(ext)s",
        );
        assert!(mp3_args.windows(2).any(|w| w == ["--audio-format", "mp3"]));
        assert!(!mp3_args.iter().any(|a| a == "--ffmpeg-location"));

        let mp4_orig = build_ytdlp_download_args(
            "C:/bin/ffmpeg.exe",
            DownloadFormat::Mp4,
            &Mp4Config::default(),
            "https://www.youtube.com/watch?v=abc",
            "out.%(ext)s",
        );
        assert!(mp4_orig
            .windows(2)
            .any(|w| w == ["--ffmpeg-location", "C:/bin/ffmpeg.exe"]));
        assert!(mp4_orig
            .windows(2)
            .any(|w| w == ["--merge-output-format", "mp4"]));
        assert!(mp4_orig.iter().any(|a| a.contains("bv*[ext=mp4]+ba[ext=m4a]")));

        let compact = Mp4Config {
            preset: Mp4Preset::Compact,
            ..Default::default()
        };
        let mp4_compact = build_ytdlp_download_args(
            "ffmpeg",
            DownloadFormat::Mp4,
            &compact,
            "https://www.youtube.com/watch?v=abc",
            "out.%(ext)s",
        );
        assert!(mp4_compact.iter().any(|a| a.contains("height<=720")));
    }

    #[test]
    fn test_build_ffmpeg_mp4_args_across_presets_and_audio_compat() {
        use crate::configuration::{Mp4Config, Mp4Preset};

        let inp = Path::new("in.mp4");
        let out = Path::new("out.mp4");

        // Original + AAC + faststart=false -> no ffmpeg run needed.
        let orig_nofs = Mp4Config {
            preset: Mp4Preset::Original,
            faststart: Some(false),
            ..Default::default()
        }
        .resolve_profile();
        assert!(build_ffmpeg_mp4_args(inp, out, &orig_nofs, true).is_none());

        // Original + AAC + faststart=true -> stream copy remux with +faststart.
        let orig_fs = Mp4Config::default().resolve_profile();
        let remux = build_ffmpeg_mp4_args(inp, out, &orig_fs, true).unwrap();
        assert!(remux.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(remux.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        // Original + incompatible audio (Opus) -> copy video, encode AAC.
        let opus_fix = build_ffmpeg_mp4_args(inp, out, &orig_fs, false).unwrap();
        assert!(opus_fix.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(opus_fix.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(opus_fix.windows(2).any(|w| w == ["-b:a", "256k"]));

        // Compact preset -> libx264 CRF 28, yuv420p, scale<=720, aac 128k, +faststart.
        let compact = Mp4Config {
            preset: Mp4Preset::Compact,
            ..Default::default()
        }
        .resolve_profile();
        let cmp_args = build_ffmpeg_mp4_args(inp, out, &compact, true).unwrap();
        assert!(cmp_args.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(cmp_args.windows(2).any(|w| w == ["-crf", "28"]));
        assert!(cmp_args.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        assert!(cmp_args
            .windows(2)
            .any(|w| w == ["-vf", "scale=-2:'min(ih,720)'"]));
        assert!(cmp_args.windows(2).any(|w| w == ["-b:a", "128k"]));
    }

    #[test]
    fn test_pick_best_format_aware_and_junk_rejection() {
        use crate::configuration::DownloadFormat;

        let topic = YtdlpCandidate {
            id: "topic_id".to_string(),
            title: "Nightcall".to_string(),
            duration: Some(258.0),
            uploader: Some("Kavinsky - Topic".to_string()),
            channel: Some("Kavinsky - Topic".to_string()),
            artist: Some("Kavinsky".to_string()),
            track: Some("Nightcall".to_string()),
        };
        let mv = YtdlpCandidate {
            id: "mv_id".to_string(),
            title: "Kavinsky - Nightcall (Official Music Video)".to_string(),
            duration: Some(274.0),
            uploader: Some("KavinskyVEVO".to_string()),
            channel: Some("Kavinsky".to_string()),
            artist: None,
            track: None,
        };
        let nightcore = YtdlpCandidate {
            id: "nc_id".to_string(),
            title: "Kavinsky - Nightcall (Nightcore / Slowed + Reverb)".to_string(),
            duration: Some(210.0),
            uploader: Some("Random Mixes".to_string()),
            channel: None,
            artist: None,
            track: None,
        };
        let hour_loop = YtdlpCandidate {
            id: "loop_id".to_string(),
            title: "Kavinsky - Nightcall (1 Hour Loop)".to_string(),
            duration: Some(3600.0),
            uploader: Some("Loop Channel".to_string()),
            channel: None,
            artist: None,
            track: None,
        };

        let candidates = vec![nightcore, hour_loop, mv.clone(), topic.clone()];

        let best_mp3 =
            pick_best(&candidates, "Kavinsky", "Nightcall", Some(258.0), DownloadFormat::Mp3)
                .unwrap();
        assert_eq!(best_mp3.id, "topic_id");

        let best_mp4 =
            pick_best(&candidates, "Kavinsky", "Nightcall", Some(258.0), DownloadFormat::Mp4)
                .unwrap();
        assert_eq!(best_mp4.id, "mv_id");
    }

    #[test]
    fn test_read_track_genre_and_mood_from_mp4() {
        use lofty::config::{ParseOptions, WriteOptions};
        use lofty::file::AudioFile;
        use lofty::mp4::{Atom, AtomData, AtomIdent, Mp4File};
        use lofty::tag::TagExt;

        let root = std::env::temp_dir().join(format!("retro_test_read_gm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mp4 = root.join("Kavinsky - Nightcall.mp4");
        crate::playback::write_minimal_mp4(&mp4).unwrap();
        ensure_mp4_meta_for_faststart(&mp4).unwrap();
        let mut mp4_file = {
            let mut f = std::fs::File::open(&mp4).unwrap();
            Mp4File::read_from(&mut f, ParseOptions::new()).unwrap()
        };
        let mut ilst = mp4_file.remove_ilst().unwrap_or_default();
        ilst.replace_atom(Atom::new(
            AtomIdent::Fourcc(*b"\xa9gen"),
            AtomData::UTF8("Synthwave".to_string()),
        ));
        ilst.replace_atom(Atom::new(
            AtomIdent::Freeform {
                mean: std::borrow::Cow::Borrowed("com.apple.iTunes"),
                name: std::borrow::Cow::Borrowed("MOOD"),
            },
            AtomData::UTF8("Nocturnal".to_string()),
        ));
        ilst.save_to_path(&mp4, WriteOptions::default()).unwrap();

        let tags = read_track_genre_and_mood(&mp4);
        assert_eq!(tags, vec!["synthwave".to_string(), "nocturnal".to_string()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_mp3_tag_file_writes_genre_txxx_mood_and_mbid_surviving_id3v23_and_lyrics_embed() {
        let root = std::env::temp_dir().join(format!(
            "retro_test_mp3_genre_mood_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mp3 = root.join("Track.mp3");
        write_minimal_mp3(&mp3);

        let payload = TrackTagWritePayload {
            genre: Some("Synthwave, Electronic".to_string()),
            mood: Some("Dreamy, Nostalgic".to_string()),
            recording_mbid: Some("11111111-2222-3333-4444-555555555555".to_string()),
        };

        tag_file_with_metadata(
            &mp3,
            &["Kavinsky".to_string()],
            "Nightcall",
            Some("OutRun"),
            "https://music.youtube.com/watch?v=test",
            None,
            &payload,
        )
        .unwrap();

        let tags = read_track_genre_and_mood(&mp3);
        assert!(tags.contains(&"synthwave".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"electronic".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"dreamy".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"nostalgic".to_string()), "got {:?}", tags);
        assert_eq!(
            read_track_recording_mbid(&mp3).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );

        // Embedding lyrics later must preserve Genre, TXXX:MOOD, and MBID cleanly.
        embed_lyrics_only(&mp3, "[00:01.00] Midnight drive").unwrap();
        let tags_after = read_track_genre_and_mood(&mp3);
        assert!(tags_after.contains(&"synthwave".to_string()));
        assert!(tags_after.contains(&"dreamy".to_string()));
        assert_eq!(
            read_track_recording_mbid(&mp3).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_embed_tags_only_is_non_destructive_on_mp3_and_mp4() {
        let root = std::env::temp_dir().join(format!(
            "retro_test_embed_tags_nondestructive_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // MP4: write user Genre first, leave Mood empty, embed cover + lyrics + artist/title.
        let mp4 = root.join("Song.mp4");
        crate::playback::write_minimal_mp4(&mp4).unwrap();
        tag_file_with_metadata(
            &mp4,
            &["Daft Punk".to_string()],
            "Veridis Quo",
            Some("Discovery"),
            "https://music.youtube.com/watch?v=vq",
            Some("[00:02.00] Test lyrics"),
            &TrackTagWritePayload {
                genre: Some("French House".to_string()),
                mood: None,
                recording_mbid: None,
            },
        )
        .unwrap();

        let modified = embed_tags_only(
            &mp4,
            &TrackTagWritePayload {
                genre: Some("Electronic, Synthpop".to_string()),
                mood: Some("Dreamy".to_string()),
                recording_mbid: Some("mbid-mp4-1".to_string()),
            },
        )
        .unwrap();
        assert!(modified);

        let tags = read_track_genre_and_mood(&mp4);
        assert!(tags.contains(&"french house".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"dreamy".to_string()), "got {:?}", tags);
        assert!(!tags.contains(&"synthpop".to_string()), "got {:?}", tags);
        assert_eq!(read_track_recording_mbid(&mp4).as_deref(), Some("mbid-mp4-1"));

        let second = embed_tags_only(
            &mp4,
            &TrackTagWritePayload {
                genre: Some("Other".to_string()),
                mood: Some("Dark".to_string()),
                recording_mbid: Some("mbid-mp4-2".to_string()),
            },
        )
        .unwrap();
        assert!(!second);

        // MP3: pre-populate artist/title/Genre, then embed missing Mood only.
        let mp3 = root.join("Song.mp3");
        write_minimal_mp3(&mp3);
        tag_file_with_metadata(
            &mp3,
            &["Daft Punk".to_string()],
            "Veridis Quo",
            None,
            "https://music.youtube.com/watch?v=vq",
            None,
            &TrackTagWritePayload {
                genre: Some("Custom Genre".to_string()),
                mood: None,
                recording_mbid: None,
            },
        )
        .unwrap();

        let mp3_mod = embed_tags_only(
            &mp3,
            &TrackTagWritePayload {
                genre: Some("Ignored Overwrite".to_string()),
                mood: Some("Calm".to_string()),
                recording_mbid: Some("mbid-mp3-1".to_string()),
            },
        )
        .unwrap();
        assert!(mp3_mod);
        let mp3_tags = read_track_genre_and_mood(&mp3);
        assert!(mp3_tags.contains(&"custom genre".to_string()), "got {:?}", mp3_tags);
        assert!(mp3_tags.contains(&"calm".to_string()), "got {:?}", mp3_tags);
        assert!(!mp3_tags.contains(&"ignored overwrite".to_string()));
        assert_eq!(read_track_recording_mbid(&mp3).as_deref(), Some("mbid-mp3-1"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
