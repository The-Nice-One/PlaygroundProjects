//! Isolated, mobile-safe local forced alignment and MV offset calibration engine.
//!
//! Boundary invariant: must never import `crate::*` desktop modules.

use std::path::{Path, PathBuf};

#[cfg(feature = "local-alignment")]
pub mod audio;
#[cfg(feature = "local-alignment")]
pub mod backend;
#[cfg(feature = "local-alignment")]
pub mod ctc;
#[cfg(feature = "local-alignment")]
pub mod models;
#[cfg(feature = "local-alignment")]
pub mod offset;
#[cfg(feature = "local-alignment")]
pub mod text;
#[cfg(feature = "local-alignment")]
pub mod vocals;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    EnWav2Vec2,
    MmsMultilingual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelTier {
    #[default]
    Auto,
    English,
    Multilingual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VocalSeparationMode {
    #[default]
    Adaptive,
    Always,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfidenceMode {
    #[default]
    Mean,
    Top50,
}

#[derive(Debug, Clone)]
pub struct AlignerConfig {
    pub models_dir: PathBuf,
    pub model_tier: ModelTier,
    pub vocal_separation: VocalSeparationMode,
    pub auto_download_models: bool,
    pub min_confidence: f32,
    pub confidence_mode: ConfidenceMode,
}

impl AlignerConfig {
    pub fn new(models_dir: PathBuf) -> Self {
        Self {
            models_dir,
            model_tier: ModelTier::Auto,
            vocal_separation: VocalSeparationMode::Adaptive,
            auto_download_models: true,
            min_confidence: 0.45,
            confidence_mode: ConfidenceMode::Mean,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLine {
    pub text: String,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub words: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignmentJob {
    OffsetCalibration,
    SentenceToWord { calibrate_offset: bool },
    PlainToWord,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlignedWord {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlignedLine {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub words: Vec<AlignedWord>,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlignmentResult {
    pub lines: Vec<AlignedLine>,
    pub detected_shift_ms: i64,
    pub confidence: f32,
    pub used_vocal_separation: bool,
    pub used_model: ModelKind,
}

#[derive(Debug)]
pub enum AlignError {
    DisabledOrEmptyInput,
    AudioDecode(String),
    RuntimeUnavailable(String),
    ModelUnavailable(String),
    Inference(String),
    LowConfidence { score: f32, threshold: f32 },
    Cancelled,
}

impl std::fmt::Display for AlignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DisabledOrEmptyInput => write!(f, "alignment skipped: empty lyrics"),
            Self::AudioDecode(msg) => write!(f, "audio decode failed: {}", msg),
            Self::RuntimeUnavailable(msg) => write!(f, "ONNX runtime unavailable: {}", msg),
            Self::ModelUnavailable(msg) => write!(f, "alignment model unavailable: {}", msg),
            Self::Inference(msg) => write!(f, "inference error: {}", msg),
            Self::LowConfidence { score, threshold } => {
                write!(f, "low alignment confidence {:.3} < {:.3}", score, threshold)
            }
            Self::Cancelled => write!(f, "alignment cancelled"),
        }
    }
}

impl std::error::Error for AlignError {}

#[cfg(feature = "local-alignment")]
pub(crate) fn resolve_model_kind(lines: &[InputLine], cfg: &AlignerConfig) -> ModelKind {
    let kind = text::route_model_kind(lines, cfg.model_tier);
    if cfg.model_tier == ModelTier::Auto
        && kind == ModelKind::MmsMultilingual
        && !cfg.auto_download_models
        && !models::is_model_cached(&cfg.models_dir, models::ModelArtifact::AcousticMmsInt8)
        && text::is_ascii_latin_lyrics(lines)
        && models::is_model_cached(&cfg.models_dir, models::ModelArtifact::AcousticEnInt8)
    {
        return ModelKind::EnWav2Vec2;
    }
    kind
}

#[cfg(feature = "local-alignment")]
pub struct AlignerEngine;

#[cfg(feature = "local-alignment")]
impl AlignerEngine {
    fn align_with_pcm(
        pcm_16k: &[f32],
        lines: &[InputLine],
        job: AlignmentJob,
        kind: ModelKind,
        used_vocal_separation: bool,
        confidence_mode: ConfidenceMode,
        backend: &mut dyn backend::InferenceBackend,
        vocab: &text::VocabSpec,
        cancel_check: &dyn Fn() -> bool,
    ) -> Result<AlignmentResult, AlignError> {
        let log_probs = if kind == ModelKind::EnWav2Vec2
            && matches!(job, AlignmentJob::SentenceToWord { .. })
        {
            ctc::extract_sentence_window_log_probs(pcm_16k, lines, backend, cancel_check)?
        } else {
            ctc::extract_chunked_log_probs(pcm_16k, backend, cancel_check)?
        };
        match job {
            AlignmentJob::OffsetCalibration => {
                let est = offset::solve_global_offset(&log_probs, lines, vocab, kind, cancel_check)?
                    .ok_or(AlignError::LowConfidence {
                        score: 0.0,
                        threshold: 0.25,
                    })?;
                let shifted_lines = lines
                    .iter()
                    .map(|l| {
                        let st = ((l.start_ms.unwrap_or(0) as i64) + est.shift_ms).max(0) as u64;
                        let en = l
                            .end_ms
                            .map(|e| ((e as i64) + est.shift_ms).max(st as i64) as u64)
                            .unwrap_or(st + 1000);
                        let words = l
                            .words
                            .iter()
                            .map(|w| AlignedWord {
                                text: w.clone(),
                                start_ms: st,
                                end_ms: en,
                                confidence: 1.0,
                            })
                            .collect();
                        AlignedLine {
                            text: l.text.clone(),
                            start_ms: st,
                            end_ms: en,
                            words,
                            confidence: 1.0,
                        }
                    })
                    .collect();
                Ok(AlignmentResult {
                    lines: shifted_lines,
                    detected_shift_ms: est.shift_ms,
                    confidence: 1.0,
                    used_vocal_separation,
                    used_model: kind,
                })
            }
            AlignmentJob::SentenceToWord { calibrate_offset } => {
                let shift_ms = if calibrate_offset {
                    offset::solve_global_offset(&log_probs, lines, vocab, kind, cancel_check)?
                        .map(|e| e.shift_ms)
                        .unwrap_or(0)
                } else {
                    0
                };
                let (aligned, conf) = ctc::align_sentence_lines_with_mode(
                    &log_probs,
                    lines,
                    vocab,
                    kind,
                    shift_ms,
                    confidence_mode,
                )?;
                Ok(AlignmentResult {
                    lines: aligned,
                    detected_shift_ms: shift_ms,
                    confidence: conf,
                    used_vocal_separation,
                    used_model: kind,
                })
            }
            AlignmentJob::PlainToWord => {
                let (aligned, conf) = ctc::align_plain_lines(&log_probs, lines, vocab, kind)?;
                Ok(AlignmentResult {
                    lines: aligned,
                    detected_shift_ms: 0,
                    confidence: conf,
                    used_vocal_separation,
                    used_model: kind,
                })
            }
        }
    }

    pub fn run(
        audio_path: &Path,
        lines: &[InputLine],
        job: AlignmentJob,
        cfg: &AlignerConfig,
        factory: &mut dyn backend::BackendFactory,
        cancel_check: &dyn Fn() -> bool,
    ) -> Result<AlignmentResult, AlignError> {
        if lines.is_empty() {
            return Err(AlignError::DisabledOrEmptyInput);
        }
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }

        let kind = resolve_model_kind(lines, cfg);

        if cfg.vocal_separation == VocalSeparationMode::Always {
            let vocals_16k = {
                let mut mdx = factory.load_mdxnet()?;
                vocals::extract_vocals_16khz_mono(audio_path, &mut *mdx, cancel_check)?
            };
            let (mut ac, vocab) = factory.load_acoustic(kind)?;
            let res = Self::align_with_pcm(
                &vocals_16k,
                lines,
                job,
                kind,
                true,
                cfg.confidence_mode,
                &mut *ac,
                &vocab,
                cancel_check,
            )?;
            if !matches!(job, AlignmentJob::OffsetCalibration) && res.confidence < cfg.min_confidence {
                return Err(AlignError::LowConfidence {
                    score: res.confidence,
                    threshold: cfg.min_confidence,
                });
            }
            return Ok(res);
        }

        let mono_16k = audio::decode_mono_16khz(audio_path)?;
        let direct_attempt = {
            let (mut ac, vocab) = factory.load_acoustic(kind)?;
            Self::align_with_pcm(
                &mono_16k,
                lines,
                job,
                kind,
                false,
                cfg.confidence_mode,
                &mut *ac,
                &vocab,
                cancel_check,
            )
        };

        let direct_ok = match direct_attempt {
            Ok(res)
                if matches!(job, AlignmentJob::OffsetCalibration)
                    || res.confidence >= cfg.min_confidence =>
            {
                return Ok(res);
            }
            Ok(res) => Some(res),
            Err(
                e @ (AlignError::Cancelled
                | AlignError::RuntimeUnavailable(_)
                | AlignError::ModelUnavailable(_)
                | AlignError::AudioDecode(_)
                | AlignError::DisabledOrEmptyInput),
            ) => return Err(e),
            Err(e) => {
                if cfg.vocal_separation == VocalSeparationMode::Off
                    || matches!(job, AlignmentJob::OffsetCalibration)
                {
                    return Err(e);
                }
                None
            }
        };

        if cfg.vocal_separation == VocalSeparationMode::Off
            || matches!(job, AlignmentJob::OffsetCalibration)
        {
            if let Some(res) = direct_ok {
                return Err(AlignError::LowConfidence {
                    score: res.confidence,
                    threshold: cfg.min_confidence,
                });
            }
            return Err(AlignError::LowConfidence {
                score: 0.0,
                threshold: cfg.min_confidence,
            });
        }

        // Adaptive MDX-Net vocal extraction fallback; drop MDX session before reloading acoustic.
        let vocals_16k = {
            let mut mdx = factory.load_mdxnet()?;
            vocals::extract_vocals_16khz_mono(audio_path, &mut *mdx, cancel_check)?
        };
        let vocal_attempt = {
            let (mut ac, vocab) = factory.load_acoustic(kind)?;
            Self::align_with_pcm(
                &vocals_16k,
                lines,
                job,
                kind,
                true,
                cfg.confidence_mode,
                &mut *ac,
                &vocab,
                cancel_check,
            )
        };

        let best = match (direct_ok, vocal_attempt) {
            (Some(d), Ok(v)) => {
                if v.confidence >= d.confidence { v } else { d }
            }
            (None, Ok(v)) => v,
            (Some(d), Err(AlignError::Cancelled)) => {
                let _ = d;
                return Err(AlignError::Cancelled);
            }
            (Some(d), Err(_)) => d,
            (None, Err(e)) => return Err(e),
        };

        if best.confidence < cfg.min_confidence {
            return Err(AlignError::LowConfidence {
                score: best.confidence,
                threshold: cfg.min_confidence,
            });
        }

        Ok(best)
    }
}

#[cfg(feature = "local-alignment")]
pub fn run_file_alignment(
    audio_path: &Path,
    lines: &[InputLine],
    job: AlignmentJob,
    cfg: &AlignerConfig,
    cancel_check: &dyn Fn() -> bool,
) -> Result<AlignmentResult, AlignError> {
    let mut factory = backend::OrtBackendFactory::new(cfg.models_dir.clone(), cfg.auto_download_models);
    AlignerEngine::run(audio_path, lines, job, cfg, &mut factory, cancel_check)
}

#[cfg(not(feature = "local-alignment"))]
pub fn run_file_alignment(
    _audio_path: &Path,
    _lines: &[InputLine],
    _job: AlignmentJob,
    _cfg: &AlignerConfig,
    _cancel_check: &dyn Fn() -> bool,
) -> Result<AlignmentResult, AlignError> {
    Err(AlignError::RuntimeUnavailable(
        "local-alignment Cargo feature is disabled".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aligner_config_defaults() {
        let cfg = AlignerConfig::new(PathBuf::from("models"));
        assert_eq!(cfg.model_tier, ModelTier::Auto);
        assert_eq!(cfg.vocal_separation, VocalSeparationMode::Adaptive);
        assert_eq!(cfg.confidence_mode, ConfidenceMode::Mean);
        assert!(cfg.auto_download_models);
        assert!((cfg.min_confidence - 0.45).abs() < 1.0e-6);
    }

    #[cfg(feature = "local-alignment")]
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

    #[cfg(feature = "local-alignment")]
    struct AdaptiveMockFactory {
        acoustic_pass: usize,
        mdx_loaded: usize,
        force_low_always: bool,
    }

    #[cfg(feature = "local-alignment")]
    struct AdaptiveMockBackend {
        vocab: text::VocabSpec,
        clean_mode: bool,
    }

    #[cfg(feature = "local-alignment")]
    impl backend::InferenceBackend for AdaptiveMockBackend {
        fn run_acoustic(&mut self, norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
            let frames = audio::wav2vec2_conv_out_len(norm_samples.len());
            let v_len = self.vocab.vocab_size();
            if !self.clean_mode {
                return Ok(vec![vec![0.0_f32; v_len]; frames]);
            }
            let letters = ['H', 'I'];
            let mut out = vec![vec![0.0_f32; v_len]; frames];
            for (t, row) in out.iter_mut().enumerate() {
                let target = if t >= 5 && t < 15 {
                    self.vocab.char_id(letters[0]).unwrap()
                } else if t >= 15 && t < 25 {
                    self.vocab.char_id(letters[1]).unwrap()
                } else {
                    self.vocab.blank_id()
                };
                row[target] = 8.0;
            }
            Ok(out)
        }

        fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
            Ok(stft_tensor.to_vec())
        }
    }

    #[cfg(feature = "local-alignment")]
    impl backend::BackendFactory for AdaptiveMockFactory {
        fn load_acoustic(
            &mut self,
            _kind: ModelKind,
        ) -> Result<(Box<dyn backend::InferenceBackend>, text::VocabSpec), AlignError> {
            const EN_VOCAB: &str = r#"{"<pad>":0,"<s>":1,"</s>":2,"<unk>":3,"|":4,"E":5,"T":6,"A":7,"O":8,"N":9,"I":10,"H":11,"S":12,"R":13,"D":14,"L":15,"U":16,"M":17,"W":18,"C":19,"F":20,"G":21,"Y":22,"P":23,"B":24,"V":25,"K":26,"'":27,"X":28,"J":29,"Q":30,"Z":31}"#;
            let vocab = text::VocabSpec::from_json_str(EN_VOCAB).unwrap();
            self.acoustic_pass += 1;
            let clean_mode = !self.force_low_always && self.mdx_loaded > 0;
            Ok((Box::new(AdaptiveMockBackend { vocab: vocab.clone(), clean_mode }), vocab))
        }

        fn load_mdxnet(&mut self) -> Result<Box<dyn backend::InferenceBackend>, AlignError> {
            const EN_VOCAB: &str = r#"{"<pad>":0,"<s>":1,"</s>":2,"<unk>":3,"|":4,"E":5,"T":6,"A":7,"O":8,"N":9,"I":10,"H":11,"S":12,"R":13,"D":14,"L":15,"U":16,"M":17,"W":18,"C":19,"F":20,"G":21,"Y":22,"P":23,"B":24,"V":25,"K":26,"'":27,"X":28,"J":29,"Q":30,"Z":31}"#;
            self.mdx_loaded += 1;
            Ok(Box::new(AdaptiveMockBackend {
                vocab: text::VocabSpec::from_json_str(EN_VOCAB).unwrap(),
                clean_mode: false,
            }))
        }
    }

    #[cfg(feature = "local-alignment")]
    #[test]
    fn test_adaptive_vocal_fallback_and_low_confidence_rejection() {
        let wav = std::env::temp_dir().join(format!("retro_engine_test_{}.wav", std::process::id()));
        write_silence_wav(&wav, 44_100, 2, 44_100);
        let cfg = AlignerConfig::new(PathBuf::from("unused"));
        let lines = vec![InputLine {
            text: "hi".into(),
            start_ms: None,
            end_ms: None,
            words: vec!["hi".into()],
        }];

        let mut factory = AdaptiveMockFactory {
            acoustic_pass: 0,
            mdx_loaded: 0,
            force_low_always: false,
        };
        let res = AlignerEngine::run(
            &wav,
            &lines,
            AlignmentJob::PlainToWord,
            &cfg,
            &mut factory,
            &|| false,
        )
        .unwrap();
        assert!(res.used_vocal_separation);
        assert_eq!(factory.mdx_loaded, 1);
        assert_eq!(factory.acoustic_pass, 2);
        assert!(res.confidence >= cfg.min_confidence);

        let mut fail_factory = AdaptiveMockFactory {
            acoustic_pass: 0,
            mdx_loaded: 0,
            force_low_always: true,
        };
        let err = AlignerEngine::run(
            &wav,
            &lines,
            AlignmentJob::PlainToWord,
            &cfg,
            &mut fail_factory,
            &|| false,
        )
        .unwrap_err();
        assert!(matches!(err, AlignError::LowConfidence { .. }));
        let _ = std::fs::remove_file(&wav);
    }

    #[cfg(feature = "local-alignment")]
    #[test]
    #[ignore = "requires local ONNX Runtime shared library, models, and RETRO_ALIGN_TEST_AUDIO"]
    fn test_real_model_alignment_and_offset_calibration() {
        fn parse_ts_ms(tag: &str) -> Option<u64> {
            let (m_s, rest) = tag.split_once(':')?;
            let m: u64 = m_s.trim().parse().ok()?;
            let (s_s, frac_s) = rest.split_once('.').unwrap_or((rest, "0"));
            let s: u64 = s_s.trim().parse().ok()?;
            let frac_ms = match frac_s.len() {
                0 => 0,
                1 => frac_s.parse::<u64>().ok()? * 100,
                2 => frac_s.parse::<u64>().ok()? * 10,
                _ => frac_s[..3].parse::<u64>().ok()?,
            };
            Some(m * 60_000 + s * 1_000 + frac_ms)
        }

        fn strip_angle_tags(s: &str) -> String {
            let mut out = String::with_capacity(s.len());
            let mut rest = s;
            while let Some(a) = rest.find('<') {
                out.push_str(&rest[..a]);
                if let Some(b) = rest[a..].find('>') {
                    rest = &rest[a + b + 1..];
                } else {
                    rest = &rest[a..];
                    break;
                }
            }
            out.push_str(rest);
            out
        }

        let audio = std::env::var("RETRO_ALIGN_TEST_AUDIO")
            .expect("Set RETRO_ALIGN_TEST_AUDIO to an audio file path to run this test");
        let models_dir = std::env::var("RETRO_ALIGN_TEST_MODELS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("retro_player_align_models"));
        let mut cfg = AlignerConfig::new(models_dir);
        cfg.auto_download_models = true;
        if let Ok(mode) = std::env::var("RETRO_ALIGN_TEST_CONF_MODE") {
            if mode.trim().eq_ignore_ascii_case("top50") {
                cfg.confidence_mode = ConfidenceMode::Top50;
            }
        }

        let shift_input: i64 = std::env::var("RETRO_ALIGN_TEST_SHIFT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let (mut lines, is_synced) = if let Ok(lrc_path) = std::env::var("RETRO_ALIGN_TEST_LRC") {
            let raw = std::fs::read_to_string(&lrc_path).expect("read RETRO_ALIGN_TEST_LRC");
            let mut parsed = Vec::new();
            let mut any_synced = false;
            for raw_line in raw.lines() {
                let t = raw_line.trim();
                let (st_ms, body) = if let Some(rest) = t.strip_prefix('[') {
                    if let Some((tag, after)) = rest.split_once(']') {
                        if let Some(ms) = parse_ts_ms(tag) {
                            any_synced = true;
                            (Some((ms as i64 + shift_input).max(0) as u64), after.trim())
                        } else {
                            continue;
                        }
                    } else {
                        (None, t)
                    }
                } else {
                    (None, t)
                };
                let cleaned = strip_angle_tags(body).trim().to_string();
                if cleaned.is_empty() {
                    continue;
                }
                let words: Vec<String> = cleaned.split_whitespace().map(str::to_string).collect();
                parsed.push(InputLine {
                    text: cleaned,
                    start_ms: st_ms,
                    end_ms: None,
                    words,
                });
            }
            (parsed, any_synced)
        } else {
            (
                vec![InputLine {
                    text: "Hello world".into(),
                    start_ms: None,
                    end_ms: None,
                    words: vec!["Hello".into(), "world".into()],
                }],
                false,
            )
        };

        if is_synced {
            for i in 0..lines.len() {
                if lines[i].end_ms.is_none() {
                    lines[i].end_ms = lines
                        .get(i + 1)
                        .and_then(|n| n.start_ms)
                        .or_else(|| lines[i].start_ms.map(|s| s + 4_000));
                }
            }
        }

        let job = if is_synced {
            AlignmentJob::SentenceToWord {
                calibrate_offset: true,
            }
        } else {
            AlignmentJob::PlainToWord
        };
        let expected_lines = lines.len();
        let result = run_file_alignment(Path::new(&audio), &lines, job, &cfg, &|| false)
            .expect("real model alignment should succeed");
        eprintln!(
            "REAL ALIGN OK: audio={} lines={} conf={:.3} shift={}ms sep={} model={:?}",
            audio,
            result.lines.len(),
            result.confidence,
            result.detected_shift_ms,
            result.used_vocal_separation,
            result.used_model
        );
        assert_eq!(result.lines.len(), expected_lines);
        assert!(result.confidence >= cfg.min_confidence);
    }

    #[cfg(feature = "local-alignment")]
    #[test]
    fn test_resolve_model_kind_offline_en_fallback_and_sentence_dispatch() {
        let dir = std::env::temp_dir().join(format!("retro_fallback_kind_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let en_dir = dir.join("acoustic-en-int8");
        std::fs::create_dir_all(&en_dir).unwrap();
        std::fs::write(en_dir.join("model_quantized.onnx"), b"stub").unwrap();
        std::fs::write(en_dir.join("vocab.json"), b"{}").unwrap();

        let en_lines = vec![InputLine {
            text: "Hello world".into(),
            start_ms: Some(100),
            end_ms: Some(900),
            words: vec!["Hello".into(), "world".into()],
        }];
        let mut cfg = AlignerConfig::new(dir.clone());
        cfg.auto_download_models = false;
        assert_eq!(resolve_model_kind(&en_lines, &cfg), ModelKind::EnWav2Vec2);

        cfg.auto_download_models = true;
        assert_eq!(
            resolve_model_kind(&en_lines, &cfg),
            ModelKind::MmsMultilingual
        );

        let jp_lines = vec![InputLine {
            text: "こんにちは".into(),
            start_ms: None,
            end_ms: None,
            words: vec![],
        }];
        cfg.auto_download_models = false;
        assert_eq!(
            resolve_model_kind(&jp_lines, &cfg),
            ModelKind::MmsMultilingual
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
