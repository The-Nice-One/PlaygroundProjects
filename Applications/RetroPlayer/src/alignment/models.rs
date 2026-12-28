use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::AlignError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelArtifact {
    AcousticEnInt8,
    AcousticMmsInt8,
    VocalsMdxNet,
}

#[derive(Debug, Clone, Copy)]
pub struct PinnedModelSpec {
    pub subdir: &'static str,
    pub onnx_filename: &'static str,
    pub onnx_url: &'static str,
    pub onnx_sha256: &'static str,
    pub vocab_url: Option<&'static str>,
}

impl ModelArtifact {
    pub fn spec(self) -> PinnedModelSpec {
        match self {
            Self::AcousticEnInt8 => PinnedModelSpec {
                subdir: "acoustic-en-int8",
                onnx_filename: "model_quantized.onnx",
                onnx_url: "https://huggingface.co/onnx-community/wav2vec2-base-960h-ONNX/resolve/main/onnx/model_quantized.onnx",
                onnx_sha256: "1d9a366c27b2966625cd5035ac3db8847c53bba617169912bb251b42975a3a22",
                vocab_url: Some("https://huggingface.co/onnx-community/wav2vec2-base-960h-ONNX/resolve/main/vocab.json"),
            },
            Self::AcousticMmsInt8 => PinnedModelSpec {
                subdir: "acoustic-mms-int8",
                onnx_filename: "model_quantized.onnx",
                onnx_url: "https://huggingface.co/onnx-community/mms-300m-1130-forced-aligner-ONNX/resolve/main/onnx/model_quantized.onnx",
                onnx_sha256: "dc79e3bd48bffa9b4fb850d6195710d4eeb13e2fdf1f521eccbca512ab530254",
                vocab_url: Some("https://huggingface.co/onnx-community/mms-300m-1130-forced-aligner-ONNX/resolve/main/vocab.json"),
            },
            Self::VocalsMdxNet => PinnedModelSpec {
                subdir: "vocals-mdxnet",
                onnx_filename: "UVR_MDXNET_3_9662.onnx",
                onnx_url: "https://github.com/TRvlvr/model_repo/releases/download/all_public_uvr_models/UVR_MDXNET_3_9662.onnx",
                onnx_sha256: "e02220e80d8253f4c2209f8924298b2b686bbdf2868b788ff5500fb9bd94aadc",
                vocab_url: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub onnx_path: PathBuf,
    pub vocab_path: Option<PathBuf>,
}

static MODEL_DOWNLOAD_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_for_dir(dir: &Path) -> Arc<Mutex<()>> {
    let mut map = MODEL_DOWNLOAD_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn format_hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

pub fn compute_sha256_hex(path: &Path) -> Result<String, AlignError> {
    let mut file = File::open(path)
        .map_err(|e| AlignError::ModelUnavailable(format!("open {:?}: {}", path, e)))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| AlignError::ModelUnavailable(format!("read {:?}: {}", path, e)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format_hex_lower(&hasher.finalize()))
}

pub fn verify_sha256_hex(path: &Path, expected_hex: &str) -> Result<bool, AlignError> {
    if !path.is_file() {
        return Ok(false);
    }
    let actual = compute_sha256_hex(path)?;
    Ok(actual.eq_ignore_ascii_case(expected_hex))
}

pub fn is_model_cached(models_dir: &Path, artifact: ModelArtifact) -> bool {
    let spec = artifact.spec();
    let model_dir = models_dir.join(spec.subdir);
    let onnx_ok = model_dir.join(spec.onnx_filename).is_file();
    let vocab_ok = spec
        .vocab_url
        .map(|_| model_dir.join("vocab.json").is_file())
        .unwrap_or(true);
    onnx_ok && vocab_ok
}

fn download_with_retries<F>(
    max_attempts: usize,
    base_backoff: Duration,
    mut op: F,
) -> Result<(), AlignError>
where
    F: FnMut() -> Result<(), AlignError>,
{
    let attempts = max_attempts.max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts {
                    std::thread::sleep(base_backoff.saturating_mul((attempt + 1) as u32));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| AlignError::ModelUnavailable("download failed".into())))
}

fn download_verified_file(
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
) -> Result<(), AlignError> {
    download_with_retries(3, Duration::from_millis(500), || {
        download_verified_file_once(url, dest, expected_sha256)
    })
}

fn download_verified_file_once(
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
) -> Result<(), AlignError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AlignError::ModelUnavailable(format!("mkdir {:?}: {}", parent, e)))?;
    }
    let part = dest.with_extension("part");
    let _ = std::fs::remove_file(&part);

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", "RetroPlayer-Aligner/1.0")
        .call()
        .map_err(|e| AlignError::ModelUnavailable(format!("download {}: {}", url, e)))?;

    let mut reader = resp.into_reader();
    let mut file = File::create(&part)
        .map_err(|e| AlignError::ModelUnavailable(format!("create {:?}: {}", part, e)))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            AlignError::ModelUnavailable(format!("stream {}: {}", url, e))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Err(e) = file.write_all(&buf[..n]) {
            let _ = std::fs::remove_file(&part);
            return Err(AlignError::ModelUnavailable(format!("write {:?}: {}", part, e)));
        }
    }
    drop(file);

    if let Some(expected) = expected_sha256 {
        let actual = format_hex_lower(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = std::fs::remove_file(&part);
            return Err(AlignError::ModelUnavailable(format!(
                "SHA-256 mismatch for {}: expected {}, got {}",
                url, expected, actual
            )));
        }
    }

    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    std::fs::rename(&part, dest)
        .map_err(|e| AlignError::ModelUnavailable(format!("rename {:?}: {}", dest, e)))?;
    Ok(())
}

pub fn ensure_model_ready(
    models_dir: &Path,
    artifact: ModelArtifact,
    auto_download: bool,
) -> Result<ModelPaths, AlignError> {
    let spec = artifact.spec();
    let model_dir = models_dir.join(spec.subdir);
    let onnx_path = model_dir.join(spec.onnx_filename);
    let vocab_path = spec.vocab_url.map(|_| model_dir.join("vocab.json"));

    let dir_lock = lock_for_dir(&model_dir);
    let _guard = dir_lock.lock().unwrap_or_else(|e| e.into_inner());

    let onnx_ok = verify_sha256_hex(&onnx_path, spec.onnx_sha256)?;
    let vocab_ok = vocab_path.as_ref().map(|p| p.is_file()).unwrap_or(true);

    if onnx_ok && vocab_ok {
        return Ok(ModelPaths {
            onnx_path,
            vocab_path,
        });
    }

    if !auto_download {
        return Err(AlignError::ModelUnavailable(format!(
            "model {:?} missing in {:?} and auto_download_models is disabled",
            spec.subdir, model_dir
        )));
    }

    if let (Some(v_url), Some(v_path)) = (spec.vocab_url, vocab_path.as_ref()) {
        if !v_path.is_file() {
            download_verified_file(v_url, v_path, None)?;
        }
    }
    if !onnx_ok {
        download_verified_file(spec.onnx_url, &onnx_path, Some(spec.onnx_sha256))?;
    }

    Ok(ModelPaths {
        onnx_path,
        vocab_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verify_sha256_and_offline_guard() {
        let dir = std::env::temp_dir().join(format!("retro_models_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = ensure_model_ready(&dir, ModelArtifact::AcousticEnInt8, false).unwrap_err();
        assert!(matches!(err, AlignError::ModelUnavailable(_)));

        let file = dir.join("dummy.bin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, b"retro-player-test").unwrap();
        let digest = compute_sha256_hex(&file).unwrap();
        assert_eq!(digest.len(), 64);
        assert!(verify_sha256_hex(&file, &digest).unwrap());
        assert!(!verify_sha256_hex(&file, "0000").unwrap());

        // Cached valid model passes even with auto_download = false
        let en_dir = dir.join("acoustic-en-int8");
        std::fs::create_dir_all(&en_dir).unwrap();
        // Check invalid hash still rejects when auto_download = false
        std::fs::write(en_dir.join("model_quantized.onnx"), b"wrong").unwrap();
        std::fs::write(en_dir.join("vocab.json"), b"{}").unwrap();
        let err2 = ensure_model_ready(&dir, ModelArtifact::AcousticEnInt8, false).unwrap_err();
        assert!(matches!(err2, AlignError::ModelUnavailable(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_vocals_spec_uses_uvr_3_9662_and_cache_probe_and_retries() {
        let spec = ModelArtifact::VocalsMdxNet.spec();
        assert_eq!(spec.onnx_filename, "UVR_MDXNET_3_9662.onnx");
        assert!(spec.onnx_url.contains("UVR_MDXNET_3_9662.onnx"));
        assert_eq!(
            spec.onnx_sha256,
            "e02220e80d8253f4c2209f8924298b2b686bbdf2868b788ff5500fb9bd94aadc"
        );

        let dir = std::env::temp_dir().join(format!("retro_cache_probe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!is_model_cached(&dir, ModelArtifact::AcousticEnInt8));

        let en_dir = dir.join("acoustic-en-int8");
        std::fs::create_dir_all(&en_dir).unwrap();
        std::fs::write(en_dir.join("model_quantized.onnx"), b"stub").unwrap();
        std::fs::write(en_dir.join("vocab.json"), b"{}").unwrap();
        assert!(is_model_cached(&dir, ModelArtifact::AcousticEnInt8));
        assert!(!is_model_cached(&dir, ModelArtifact::AcousticMmsInt8));
        let _ = std::fs::remove_dir_all(&dir);

        let mut attempts = 0usize;
        let res = download_with_retries(3, Duration::from_millis(1), || {
            attempts += 1;
            if attempts < 3 {
                Err(AlignError::ModelUnavailable("transient reset".into()))
            } else {
                Ok(())
            }
        });
        assert!(res.is_ok());
        assert_eq!(attempts, 3);
    }
}
