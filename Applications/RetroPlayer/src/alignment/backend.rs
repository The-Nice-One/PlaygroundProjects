use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ort::session::Session;
use ort::value::Tensor;

use super::models::{ModelArtifact, ensure_model_ready};
use super::text::VocabSpec;
use super::{AlignError, ModelKind};

pub trait InferenceBackend: Send {
    fn run_acoustic(&mut self, norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError>;
    fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError>;
}

pub trait BackendFactory {
    fn load_acoustic(
        &mut self,
        kind: ModelKind,
    ) -> Result<(Box<dyn InferenceBackend>, VocabSpec), AlignError>;
    fn load_mdxnet(&mut self) -> Result<Box<dyn InferenceBackend>, AlignError>;
}

#[cfg(target_os = "windows")]
const ORT_DYLIB_NAME: &str = "onnxruntime.dll";
#[cfg(any(target_os = "macos", target_os = "ios"))]
const ORT_DYLIB_NAME: &str = "libonnxruntime.dylib";
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]
const ORT_DYLIB_NAME: &str = "libonnxruntime.so";

static ORT_ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();

pub fn find_ort_dylib(
    models_dir: Option<&Path>,
    check_env_and_exe: bool,
) -> Result<PathBuf, AlignError> {
    if check_env_and_exe {
        if let Ok(env_path) = std::env::var("ORT_DYLIB_PATH") {
            let p = PathBuf::from(env_path.trim());
            if p.is_file() {
                return Ok(p);
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let cand = dir.join(ORT_DYLIB_NAME);
                if cand.is_file() {
                    return Ok(cand);
                }
                let lib_cand = dir.join("lib").join(ORT_DYLIB_NAME);
                if lib_cand.is_file() {
                    return Ok(lib_cand);
                }
            }
        }
    }

    if let Some(dir) = models_dir {
        let cand = dir.join(ORT_DYLIB_NAME);
        if cand.is_file() {
            return Ok(cand);
        }
    }

    Err(AlignError::RuntimeUnavailable(format!(
        "{} not found (set ORT_DYLIB_PATH or place {} in alignment_models or beside executable)",
        ORT_DYLIB_NAME, ORT_DYLIB_NAME
    )))
}

pub fn probe_missing_ort_runtime_error(explicit_dir: Option<&Path>) -> Result<PathBuf, AlignError> {
    find_ort_dylib(explicit_dir, false)
}

fn get_or_init_environment(models_dir: &Path) -> Result<ort::environment::Environment, AlignError> {
    let res = ORT_ENV.get_or_init(|| {
        let dylib = find_ort_dylib(Some(models_dir), true).map_err(|e| e.to_string())?;
        let builder = ort::init_from(&dylib)
            .map_err(|e| format!("failed loading {}: {}", dylib.display(), e))?;
        let builder = builder.with_execution_providers([
            #[cfg(feature = "alignment-directml")]
            ort::ep::DirectML::default().build(),
            #[cfg(feature = "alignment-coreml")]
            ort::ep::CoreML::default().build(),
            #[cfg(feature = "alignment-nnapi")]
            ort::ep::NNAPI::default().build(),
            #[cfg(feature = "alignment-xnnpack")]
            ort::ep::XNNPACK::default().build(),
        ]);
        builder
            .build()
            .map_err(|e| format!("failed building ORT environment: {}", e))
    });

    match res {
        Ok(env) => Ok(env.clone()),
        Err(msg) => Err(AlignError::RuntimeUnavailable(msg.clone())),
    }
}

struct OrtAcousticBackend {
    session: Session,
}

impl InferenceBackend for OrtAcousticBackend {
    fn run_acoustic(&mut self, norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
        let tensor = Tensor::from_array(([1_usize, norm_samples.len()], norm_samples.to_vec()))
            .map_err(|e| AlignError::Inference(format!("acoustic input tensor: {}", e)))?;
        let outputs = self
            .session
            .run(ort::inputs![tensor])
            .map_err(|e| AlignError::Inference(format!("acoustic session run: {}", e)))?;
        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| AlignError::Inference(format!("acoustic extract tensor: {}", e)))?;
        if shape.len() != 3 || shape[0] != 1 {
            return Err(AlignError::Inference(format!(
                "unexpected acoustic logits shape: {:?}",
                &**shape
            )));
        }
        let frames = shape[1].max(0) as usize;
        let vocab_len = shape[2].max(0) as usize;
        if vocab_len == 0 || data.len() < frames * vocab_len {
            return Err(AlignError::Inference(
                "acoustic output tensor truncated".into(),
            ));
        }
        Ok(data[..frames * vocab_len]
            .chunks_exact(vocab_len)
            .map(|c| c.to_vec())
            .collect())
    }

    fn run_mdxnet(&mut self, _stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
        Err(AlignError::Inference(
            "run_mdxnet called on acoustic session".into(),
        ))
    }
}

struct OrtMdxBackend {
    session: Session,
}

impl InferenceBackend for OrtMdxBackend {
    fn run_acoustic(&mut self, _norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
        Err(AlignError::Inference(
            "run_acoustic called on MDX-Net session".into(),
        ))
    }

    fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
        use super::vocals::{MDX_DIM_F, MDX_DIM_T};
        let tensor = Tensor::from_array(([1_usize, 4, MDX_DIM_F, MDX_DIM_T], stft_tensor.to_vec()))
            .map_err(|e| AlignError::Inference(format!("mdx input tensor: {}", e)))?;
        let outputs = self
            .session
            .run(ort::inputs![tensor])
            .map_err(|e| AlignError::Inference(format!("mdx session run: {}", e)))?;
        let (_shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| AlignError::Inference(format!("mdx extract tensor: {}", e)))?;
        Ok(data.to_vec())
    }
}

pub struct OrtBackendFactory {
    models_dir: PathBuf,
    auto_download: bool,
}

impl OrtBackendFactory {
    pub fn new(models_dir: PathBuf, auto_download: bool) -> Self {
        Self {
            models_dir,
            auto_download,
        }
    }
}

impl BackendFactory for OrtBackendFactory {
    fn load_acoustic(
        &mut self,
        kind: ModelKind,
    ) -> Result<(Box<dyn InferenceBackend>, VocabSpec), AlignError> {
        let env = get_or_init_environment(&self.models_dir)?;
        let artifact = match kind {
            ModelKind::EnWav2Vec2 => ModelArtifact::AcousticEnInt8,
            ModelKind::MmsMultilingual => ModelArtifact::AcousticMmsInt8,
        };
        let paths = ensure_model_ready(&self.models_dir, artifact, self.auto_download)?;
        let vocab_path = paths
            .vocab_path
            .ok_or_else(|| AlignError::ModelUnavailable("missing vocab.json path".into()))?;
        let mut vocab_str = String::new();
        File::open(&vocab_path)
            .and_then(|mut f| f.read_to_string(&mut vocab_str))
            .map_err(|e| AlignError::ModelUnavailable(format!("read vocab.json: {}", e)))?;
        let vocab = VocabSpec::from_json_str(&vocab_str).map_err(AlignError::ModelUnavailable)?;

        let builder = Session::builder(&env)
            .map_err(|e| AlignError::RuntimeUnavailable(format!("session builder: {}", e)))?;
        let mut builder = builder
            .with_intra_threads(4)
            .map_err(|e| AlignError::RuntimeUnavailable(format!("session threads: {}", e)))?;
        let session = builder
            .commit_from_file(&paths.onnx_path)
            .map_err(|e| AlignError::ModelUnavailable(format!("load model {:?}: {}", paths.onnx_path, e)))?;

        Ok((Box::new(OrtAcousticBackend { session }), vocab))
    }

    fn load_mdxnet(&mut self) -> Result<Box<dyn InferenceBackend>, AlignError> {
        let env = get_or_init_environment(&self.models_dir)?;
        let paths = ensure_model_ready(
            &self.models_dir,
            ModelArtifact::VocalsMdxNet,
            self.auto_download,
        )?;
        let builder = Session::builder(&env)
            .map_err(|e| AlignError::RuntimeUnavailable(format!("mdx session builder: {}", e)))?;
        let mut builder = builder
            .with_intra_threads(4)
            .map_err(|e| AlignError::RuntimeUnavailable(format!("mdx session threads: {}", e)))?;
        let session = builder
            .commit_from_file(&paths.onnx_path)
            .map_err(|e| AlignError::ModelUnavailable(format!("load mdx {:?}: {}", paths.onnx_path, e)))?;
        Ok(Box::new(OrtMdxBackend { session }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_missing_ort_dylib_returns_runtime_unavailable() {
        let bogus_dir = std::env::temp_dir().join("retro_nonexistent_ort_dir_xyz");
        let err = probe_missing_ort_runtime_error(Some(&bogus_dir)).unwrap_err();
        assert!(matches!(err, AlignError::RuntimeUnavailable(_)));
    }
}
