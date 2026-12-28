//! Adapter bridging `crate::streaming::lyrics` domain types and `crate::alignment` engine.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use log::{info, warn};

use crate::alignment::{
    AlignError, AlignerConfig, AlignmentJob, AlignmentResult, ConfidenceMode, InputLine, ModelTier,
    VocalSeparationMode, run_file_alignment,
};
use crate::configuration::AlignmentConfig;
use crate::streaming::lyrics::{
    AlignProvenance, LyricLine, SyncGranularity, TimedUnit, TrackLyrics, apply_canonical_shift,
};

static WARNED_RUNTIME_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq)]
pub enum AlignmentOutcome {
    Skipped,
    AlignedWords { confidence: f32, shift_ms: i64 },
    CalibratedOffset { shift_ms: i64, confidence: f32 },
    FailedRetryable(String),
    UnavailablePermanent(String),
}

pub fn parse_model_tier(s: &str) -> ModelTier {
    match s.trim().to_ascii_lowercase().as_str() {
        "english" => ModelTier::English,
        "multilingual" => ModelTier::Multilingual,
        _ => ModelTier::Auto,
    }
}

pub fn parse_vocal_separation(s: &str) -> VocalSeparationMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "always" => VocalSeparationMode::Always,
        "off" => VocalSeparationMode::Off,
        _ => VocalSeparationMode::Adaptive,
    }
}

pub fn parse_confidence_mode(s: &str) -> ConfidenceMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "top50" => ConfidenceMode::Top50,
        _ => ConfidenceMode::Mean,
    }
}

pub fn track_lyrics_to_input_lines(lyrics: &TrackLyrics) -> Vec<InputLine> {
    if lyrics.is_instrumental {
        return Vec::new();
    }
    if lyrics.granularity == SyncGranularity::Plain || lyrics.lines.is_empty() {
        return lyrics
            .plain_text
            .lines()
            .map(str::trim)
            .filter(|line| {
                !line.is_empty()
                    && !(line.starts_with('[') && line.ends_with(']') && line.contains(':'))
            })
            .map(|line| InputLine {
                text: line.to_string(),
                start_ms: None,
                end_ms: None,
                words: Vec::new(),
            })
            .collect();
    }
    lyrics
        .lines
        .iter()
        .map(|line| InputLine {
            text: line.text.clone(),
            start_ms: Some(line.start_ms),
            end_ms: Some(line.end_ms),
            words: Vec::new(),
        })
        .collect()
}

pub fn select_alignment_job(
    lyrics: &TrackLyrics,
    offset_checked: bool,
    cfg: &AlignmentConfig,
) -> Option<AlignmentJob> {
    if !cfg.enabled || lyrics.is_instrumental {
        return None;
    }
    match lyrics.granularity {
        SyncGranularity::Plain => Some(AlignmentJob::PlainToWord),
        SyncGranularity::Sentence => Some(AlignmentJob::SentenceToWord {
            calibrate_offset: cfg.calibrate_offsets,
        }),
        SyncGranularity::Word | SyncGranularity::Syllable => {
            if cfg.calibrate_offsets && !offset_checked {
                Some(AlignmentJob::OffsetCalibration)
            } else {
                None
            }
        }
    }
}

pub fn apply_alignment_result(
    lyrics: &mut TrackLyrics,
    original_granularity: SyncGranularity,
    result: AlignmentResult,
) {
    lyrics.lines = result
        .lines
        .into_iter()
        .map(|line| LyricLine {
            text: line.text,
            start_ms: line.start_ms,
            end_ms: line.end_ms,
            sub_units: line
                .words
                .into_iter()
                .map(|w| TimedUnit {
                    text: w.text,
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                })
                .collect(),
        })
        .collect();
    if lyrics.plain_text.trim().is_empty() {
        lyrics.plain_text = lyrics
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    lyrics.granularity = SyncGranularity::Word;
    lyrics.offset_ms = 0;
    lyrics.offset_checked = true;
    lyrics.align_source = match original_granularity {
        SyncGranularity::Plain => Some(AlignProvenance::AiFromPlain),
        _ => Some(AlignProvenance::AiFromSentence),
    };
}

pub fn enhance_lyrics_with_alignment(
    audio_path: &Path,
    lyrics: &mut TrackLyrics,
    cfg: &AlignmentConfig,
    models_dir: &Path,
    cancel_check: &dyn Fn() -> bool,
) -> AlignmentOutcome {
    let original_granularity = lyrics.granularity;
    let was_offset_checked = lyrics.offset_checked;
    let Some(job) = select_alignment_job(lyrics, was_offset_checked, cfg) else {
        return AlignmentOutcome::Skipped;
    };

    if lyrics.offset_ms != 0 {
        let pending_offset = lyrics.offset_ms;
        apply_canonical_shift(lyrics, -pending_offset);
        lyrics.offset_checked = was_offset_checked;
    }

    let input_lines = track_lyrics_to_input_lines(lyrics);
    if input_lines.is_empty() {
        return AlignmentOutcome::Skipped;
    }

    let engine_cfg = AlignerConfig {
        models_dir: models_dir.to_path_buf(),
        model_tier: parse_model_tier(&cfg.model_tier),
        vocal_separation: parse_vocal_separation(&cfg.vocal_separation),
        auto_download_models: cfg.auto_download_models,
        min_confidence: cfg.min_confidence,
        confidence_mode: parse_confidence_mode(&cfg.confidence_mode),
    };

    match run_file_alignment(audio_path, &input_lines, job, &engine_cfg, cancel_check) {
        Ok(res) => match job {
            AlignmentJob::OffsetCalibration => {
                let shift_ms = res.detected_shift_ms;
                let confidence = res.confidence;
                apply_canonical_shift(lyrics, shift_ms);
                info!(
                    "Local offset calibration {:?}: shift={}ms",
                    audio_path, shift_ms
                );
                AlignmentOutcome::CalibratedOffset {
                    shift_ms,
                    confidence,
                }
            }
            AlignmentJob::PlainToWord | AlignmentJob::SentenceToWord { .. } => {
                let confidence = res.confidence;
                let shift_ms = res.detected_shift_ms;
                let sep = res.used_vocal_separation;
                apply_alignment_result(lyrics, original_granularity, res);
                info!(
                    "Local word alignment {:?}: conf={:.3}, shift={}ms, vocals_sep={}",
                    audio_path, confidence, shift_ms, sep
                );
                AlignmentOutcome::AlignedWords {
                    confidence,
                    shift_ms,
                }
            }
        },
        Err(AlignError::RuntimeUnavailable(msg)) => {
            if !WARNED_RUNTIME_UNAVAILABLE.swap(true, Ordering::Relaxed) {
                warn!("Local forced alignment disabled for this session: {}", msg);
            }
            AlignmentOutcome::UnavailablePermanent(msg)
        }
        Err(AlignError::DisabledOrEmptyInput | AlignError::Cancelled) => {
            AlignmentOutcome::Skipped
        }
        Err(err) => AlignmentOutcome::FailedRetryable(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alignment::{AlignedLine, AlignedWord, ModelKind};

    fn dummy_alignment_cfg() -> AlignmentConfig {
        AlignmentConfig {
            enabled: true,
            auto_align_on_download: true,
            auto_align_on_backfill: true,
            calibrate_offsets: true,
            model_tier: "auto".to_string(),
            vocal_separation: "adaptive".to_string(),
            auto_download_models: false,
            min_confidence: 0.45,
            confidence_mode: "mean".to_string(),
        }
    }

    fn mk_lyrics(granularity: SyncGranularity) -> TrackLyrics {
        TrackLyrics {
            artist: "Artist".into(),
            title: "Song".into(),
            granularity,
            is_instrumental: false,
            lines: match granularity {
                SyncGranularity::Plain => Vec::new(),
                SyncGranularity::Sentence => vec![LyricLine {
                    text: "Hello world".into(),
                    start_ms: 1000,
                    end_ms: 2500,
                    sub_units: Vec::new(),
                }],
                SyncGranularity::Word | SyncGranularity::Syllable => vec![LyricLine {
                    text: "Hello world".into(),
                    start_ms: 1000,
                    end_ms: 2500,
                    sub_units: vec![
                        TimedUnit {
                            text: "Hello".into(),
                            start_ms: 1000,
                            end_ms: 1500,
                        },
                        TimedUnit {
                            text: "world".into(),
                            start_ms: 1600,
                            end_ms: 2500,
                        },
                    ],
                }],
            },
            plain_text: "Hello world\n[ti:Ignore]\nNext line".into(),
            source: "test".into(),
            offset_ms: 0,
            align_source: None,
            offset_checked: false,
        }
    }

    fn write_silence_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize) {
        use std::io::Write;
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16_u32.to_le_bytes());
        buf.extend_from_slice(&1_u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        buf.extend_from_slice(&(channels * 2).to_le_bytes());
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        buf.resize(44 + data_bytes as usize, 0);
        std::fs::File::create(path).unwrap().write_all(&buf).unwrap();
    }

    #[test]
    fn test_parse_tier_and_separation_modes() {
        assert_eq!(parse_model_tier("English"), ModelTier::English);
        assert_eq!(parse_model_tier(" multilingual "), ModelTier::Multilingual);
        assert_eq!(parse_model_tier("unknown"), ModelTier::Auto);

        assert_eq!(parse_vocal_separation("ALWAYS"), VocalSeparationMode::Always);
        assert_eq!(parse_vocal_separation("off"), VocalSeparationMode::Off);
        assert_eq!(parse_vocal_separation("other"), VocalSeparationMode::Adaptive);

        assert_eq!(parse_confidence_mode("TOP50"), ConfidenceMode::Top50);
        assert_eq!(parse_confidence_mode("mean"), ConfidenceMode::Mean);
        assert_eq!(parse_confidence_mode("other"), ConfidenceMode::Mean);
    }

    #[test]
    fn test_track_lyrics_to_input_lines_plain_and_synced() {
        let plain = mk_lyrics(SyncGranularity::Plain);
        let plain_lines = track_lyrics_to_input_lines(&plain);
        assert_eq!(plain_lines.len(), 2);
        assert_eq!(plain_lines[0].text, "Hello world");
        assert_eq!(plain_lines[0].start_ms, None);
        assert_eq!(plain_lines[1].text, "Next line");

        let sent = mk_lyrics(SyncGranularity::Sentence);
        let sent_lines = track_lyrics_to_input_lines(&sent);
        assert_eq!(sent_lines.len(), 1);
        assert_eq!(sent_lines[0].start_ms, Some(1000));
        assert_eq!(sent_lines[0].end_ms, Some(2500));

        let mut inst = plain;
        inst.is_instrumental = true;
        assert!(track_lyrics_to_input_lines(&inst).is_empty());
    }

    #[test]
    fn test_select_alignment_job_for_all_granularities_and_flags() {
        let mut cfg = dummy_alignment_cfg();
        let plain = mk_lyrics(SyncGranularity::Plain);
        assert_eq!(
            select_alignment_job(&plain, false, &cfg),
            Some(AlignmentJob::PlainToWord)
        );

        let sent = mk_lyrics(SyncGranularity::Sentence);
        assert_eq!(
            select_alignment_job(&sent, false, &cfg),
            Some(AlignmentJob::SentenceToWord {
                calibrate_offset: true
            })
        );

        let word = mk_lyrics(SyncGranularity::Word);
        assert_eq!(
            select_alignment_job(&word, false, &cfg),
            Some(AlignmentJob::OffsetCalibration)
        );
        assert_eq!(select_alignment_job(&word, true, &cfg), None);

        cfg.calibrate_offsets = false;
        assert_eq!(select_alignment_job(&word, false, &cfg), None);
        assert_eq!(
            select_alignment_job(&sent, false, &cfg),
            Some(AlignmentJob::SentenceToWord {
                calibrate_offset: false
            })
        );

        cfg.enabled = false;
        assert_eq!(select_alignment_job(&plain, false, &cfg), None);
    }

    #[test]
    fn test_apply_alignment_result_sets_provenance_and_words() {
        let mut from_plain = mk_lyrics(SyncGranularity::Plain);
        let res = AlignmentResult {
            lines: vec![AlignedLine {
                text: "Hello world".into(),
                start_ms: 1200,
                end_ms: 2100,
                words: vec![
                    AlignedWord {
                        text: "Hello".into(),
                        start_ms: 1200,
                        end_ms: 1600,
                        confidence: 0.9,
                    },
                    AlignedWord {
                        text: "world".into(),
                        start_ms: 1650,
                        end_ms: 2100,
                        confidence: 0.85,
                    },
                ],
                confidence: 0.88,
            }],
            detected_shift_ms: 0,
            confidence: 0.88,
            used_vocal_separation: false,
            used_model: ModelKind::EnWav2Vec2,
        };
        apply_alignment_result(&mut from_plain, SyncGranularity::Plain, res.clone());
        assert_eq!(from_plain.granularity, SyncGranularity::Word);
        assert_eq!(from_plain.align_source, Some(AlignProvenance::AiFromPlain));
        assert!(from_plain.offset_checked);
        assert_eq!(from_plain.offset_ms, 0);
        assert_eq!(from_plain.lines[0].sub_units.len(), 2);
        assert!(from_plain.to_elrc_string().contains("[x-align-source:ai_plain]"));

        let mut from_sent = mk_lyrics(SyncGranularity::Sentence);
        apply_alignment_result(&mut from_sent, SyncGranularity::Sentence, res);
        assert_eq!(from_sent.align_source, Some(AlignProvenance::AiFromSentence));
        assert!(from_sent.to_elrc_string().contains("[x-align-source:ai_sentence]"));
    }

    #[test]
    fn test_missing_runtime_warns_once_and_returns_unavailable() {
        let root = std::env::temp_dir().join(format!(
            "retro_align_adapter_missing_ort_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let models_dir = root.join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let wav = root.join("sample.wav");
        write_silence_wav(&wav, 16_000, 1, 16_000);

        let mut lyrics = mk_lyrics(SyncGranularity::Plain);
        let cfg = dummy_alignment_cfg();
        let out = enhance_lyrics_with_alignment(&wav, &mut lyrics, &cfg, &models_dir, &|| false);
        assert!(
            matches!(out, AlignmentOutcome::UnavailablePermanent(_)),
            "expected UnavailablePermanent, got {:?}",
            out
        );
        assert!(WARNED_RUNTIME_UNAVAILABLE.load(Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&root);
    }
}
