use std::f32::consts::PI;
use std::path::Path;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

use super::AlignError;
use super::audio::{
    ACOUSTIC_SAMPLE_RATE, MDX_SAMPLE_RATE, decode_stereo_44_1khz, downmix_mono, resample_channels,
};
use super::backend::InferenceBackend;

pub const MDX_N_FFT: usize = 6144;
pub const MDX_HOP: usize = 1024;
pub const MDX_DIM_F: usize = 2048;
pub const MDX_DIM_T: usize = 256;
pub const MDX_OVERLAP: f32 = 0.25;
pub const MDX_COMPENSATE: f32 = 1.035;

fn hann_periodic(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / n as f32).cos()))
        .collect()
}

pub(crate) fn extract_vocals_stereo_with_params(
    stereo_44k: &[Vec<f32>; 2],
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
    overlap: f32,
    compensate: f32,
) -> Result<[Vec<f32>; 2], AlignError> {
    let orig_len = stereo_44k[0].len().min(stereo_44k[1].len());
    if orig_len == 0 {
        return Err(AlignError::AudioDecode(
            "empty stereo input for vocal extraction".into(),
        ));
    }

    let peak = stereo_44k[0]
        .iter()
        .chain(stereo_44k[1].iter())
        .fold(0.0_f32, |m, &x| m.max(x.abs()))
        .max(1.0e-6);
    let inv_peak = 1.0 / peak;

    let trim = MDX_N_FFT / 2;
    let chunk_size = MDX_HOP * (MDX_DIM_T - 1);
    let gen_size = chunk_size.saturating_sub(2 * trim).max(MDX_HOP);
    let pad = gen_size + trim - (orig_len % gen_size);
    let padded_len = trim + orig_len + pad;

    let mut mixture = [vec![0.0_f32; padded_len], vec![0.0_f32; padded_len]];
    for i in 0..orig_len {
        mixture[0][trim + i] = stereo_44k[0][i] * inv_peak;
        mixture[1][trim + i] = stereo_44k[1][i] * inv_peak;
    }

    let step = (((1.0 - overlap.clamp(0.0, 0.9)) * chunk_size as f32) as usize).max(1);
    let mut result = [vec![0.0_f32; padded_len], vec![0.0_f32; padded_len]];
    let mut divider = vec![0.0_f32; padded_len];

    let hann_stft = hann_periodic(MDX_N_FFT);
    let mut planner = FftPlanner::<f32>::new();
    let fft_fwd = planner.plan_fft_forward(MDX_N_FFT);
    let fft_inv = planner.plan_fft_inverse(MDX_N_FFT);
    let mut work = vec![Complex::new(0.0, 0.0); MDX_N_FFT];

    let stft_chunk_len = chunk_size + 2 * trim;
    let mut chunk_padded = vec![0.0_f32; stft_chunk_len];
    let tensor_len = 4 * MDX_DIM_F * MDX_DIM_T;
    let mut tensor = vec![0.0_f32; tensor_len];
    let mut inv_norm = vec![0.0_f32; stft_chunk_len];
    let mut inv_buf = vec![0.0_f32; stft_chunk_len];
    let inv_scale = 1.0 / MDX_N_FFT as f32;

    let mut pos = 0usize;
    loop {
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }
        let end = (pos + chunk_size).min(padded_len);
        let actual_len = end - pos;

        tensor.fill(0.0);
        for ch in 0..2 {
            chunk_padded.fill(0.0);
            chunk_padded[trim..trim + actual_len]
                .copy_from_slice(&mixture[ch][pos..pos + actual_len]);
            for t in 0..MDX_DIM_T {
                let st = t * MDX_HOP;
                for i in 0..MDX_N_FFT {
                    work[i] = Complex::new(chunk_padded[st + i] * hann_stft[i], 0.0);
                }
                fft_fwd.process(&mut work);
                for freq in 3..MDX_DIM_F {
                    let base = freq * MDX_DIM_T + t;
                    tensor[(ch * 2) * MDX_DIM_F * MDX_DIM_T + base] = work[freq].re;
                    tensor[(ch * 2 + 1) * MDX_DIM_F * MDX_DIM_T + base] = work[freq].im;
                }
            }
        }

        let pred = backend.run_mdxnet(&tensor)?;
        if pred.len() != tensor_len {
            return Err(AlignError::Inference(format!(
                "MDX-Net returned {} elements, expected {}",
                pred.len(),
                tensor_len
            )));
        }

        let win_ola: Option<Vec<f32>> = if overlap > 0.0 && actual_len > 1 {
            Some(
                (0..actual_len)
                    .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (actual_len - 1) as f32).cos()))
                    .collect(),
            )
        } else {
            None
        };

        for ch in 0..2 {
            inv_buf.fill(0.0);
            if ch == 0 {
                inv_norm.fill(0.0);
            }
            for t in 0..MDX_DIM_T {
                work.fill(Complex::new(0.0, 0.0));
                work[0] = Complex::new(pred[(ch * 2) * MDX_DIM_F * MDX_DIM_T + t], 0.0);
                for freq in 1..MDX_DIM_F {
                    let base = freq * MDX_DIM_T + t;
                    let c = Complex::new(
                        pred[(ch * 2) * MDX_DIM_F * MDX_DIM_T + base],
                        pred[(ch * 2 + 1) * MDX_DIM_F * MDX_DIM_T + base],
                    );
                    work[freq] = c;
                    work[MDX_N_FFT - freq] = c.conj();
                }
                fft_inv.process(&mut work);
                let st = t * MDX_HOP;
                for i in 0..MDX_N_FFT {
                    inv_buf[st + i] += work[i].re * inv_scale * hann_stft[i];
                    if ch == 0 {
                        inv_norm[st + i] += hann_stft[i] * hann_stft[i];
                    }
                }
            }
            for i in 0..actual_len {
                let d = inv_norm[trim + i];
                let sample = if d > 1.0e-8 {
                    inv_buf[trim + i] / d
                } else {
                    0.0
                };
                let w = win_ola.as_ref().map_or(1.0, |win| win[i]);
                result[ch][pos + i] += sample * w;
                if ch == 0 {
                    divider[pos + i] += w;
                }
            }
        }

        if end >= padded_len {
            break;
        }
        pos += step;
    }

    let mut out_stereo = [vec![0.0_f32; orig_len], vec![0.0_f32; orig_len]];
    for ch in 0..2 {
        for i in 0..orig_len {
            let d = divider[trim + i].max(1.0e-8);
            out_stereo[ch][i] = (result[ch][trim + i] / d) * peak * compensate;
        }
    }
    Ok(out_stereo)
}

pub fn extract_vocals_stereo_via_backend(
    stereo_44k: &[Vec<f32>; 2],
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
) -> Result<[Vec<f32>; 2], AlignError> {
    extract_vocals_stereo_with_params(stereo_44k, backend, cancel_check, MDX_OVERLAP, MDX_COMPENSATE)
}

pub fn extract_vocals_16khz_mono(
    audio_path: &Path,
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
) -> Result<Vec<f32>, AlignError> {
    let stereo_44k = decode_stereo_44_1khz(audio_path)?;
    let vocals_stereo = extract_vocals_stereo_via_backend(&stereo_44k, backend, cancel_check)?;
    let mono = vec![downmix_mono(&vocals_stereo)];
    let mut resampled = resample_channels(&mono, MDX_SAMPLE_RATE as u32, ACOUSTIC_SAMPLE_RATE as u32)?;
    Ok(resampled.swap_remove(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct IdentityMdxBackend {
        calls: usize,
        saw_expected_len: bool,
    }

    impl InferenceBackend for IdentityMdxBackend {
        fn run_acoustic(&mut self, _norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
            unreachable!()
        }

        fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
            self.calls += 1;
            self.saw_expected_len = stft_tensor.len() == 4 * MDX_DIM_F * MDX_DIM_T;
            Ok(stft_tensor.to_vec())
        }
    }

    #[test]
    fn test_mdx_stft_istft_identity_roundtrip_and_tensor_shape() {
        let len = 44_100 + 8_000;
        let left: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / 44_100.0;
                0.5 * (2.0 * std::f32::consts::PI * 330.0 * t).sin()
                    + 0.3 * (2.0 * std::f32::consts::PI * 1760.0 * t).cos()
            })
            .collect();
        let right: Vec<f32> = (0..len)
            .map(|i| 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin())
            .collect();

        let mut backend = IdentityMdxBackend {
            calls: 0,
            saw_expected_len: false,
        };
        let out = extract_vocals_stereo_with_params(
            &[left.clone(), right.clone()],
            &mut backend,
            &|| false,
            MDX_OVERLAP,
            1.0,
        )
        .unwrap();

        assert!(backend.calls >= 1);
        assert!(backend.saw_expected_len);
        assert_eq!(out[0].len(), len);
        assert_eq!(out[1].len(), len);

        let margin = MDX_N_FFT;
        let max_err_l = left[margin..len - margin]
            .iter()
            .zip(&out[0][margin..len - margin])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        let max_err_r = right[margin..len - margin]
            .iter()
            .zip(&out[1][margin..len - margin])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(max_err_l < 1.0e-3, "left max err {}", max_err_l);
        assert!(max_err_r < 1.0e-3, "right max err {}", max_err_r);
    }

    struct CapturingMdxBackend {
        zeroed_low_bins: bool,
        calls: usize,
    }

    impl InferenceBackend for CapturingMdxBackend {
        fn run_acoustic(&mut self, _norm_samples: &[f32]) -> Result<Vec<Vec<f32>>, AlignError> {
            unreachable!()
        }

        fn run_mdxnet(&mut self, stft_tensor: &[f32]) -> Result<Vec<f32>, AlignError> {
            self.calls += 1;
            let mut max_low = 0.0_f32;
            for ch in 0..4 {
                for freq in 0..3 {
                    for t in 0..MDX_DIM_T {
                        let idx = (ch * MDX_DIM_F + freq) * MDX_DIM_T + t;
                        max_low = max_low.max(stft_tensor[idx].abs());
                    }
                }
            }
            self.zeroed_low_bins = max_low < 1.0e-7;
            Ok(stft_tensor.to_vec())
        }
    }

    #[test]
    fn test_mdx_zeros_subbass_bins_and_applies_compensate() {
        let len = 44_100 + 8_000;
        let left: Vec<f32> = (0..len)
            .map(|i| {
                0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44_100.0).sin() + 0.2
            })
            .collect();
        let right: Vec<f32> = (0..len)
            .map(|i| {
                0.4 * (2.0 * std::f32::consts::PI * 660.0 * i as f32 / 44_100.0).sin() - 0.1
            })
            .collect();
        let mut backend = CapturingMdxBackend {
            zeroed_low_bins: false,
            calls: 0,
        };
        let out = extract_vocals_stereo_via_backend(
            &[left.clone(), right.clone()],
            &mut backend,
            &|| false,
        )
        .unwrap();
        assert!(backend.calls >= 1);
        assert!(backend.zeroed_low_bins, "bins 0..3 were not zeroed");
        let mid_idx = len / 2;
        let ac_expected = (0.4
            * (2.0 * std::f32::consts::PI * 440.0 * mid_idx as f32 / 44_100.0).sin())
            * MDX_COMPENSATE;
        assert!(
            (out[0][mid_idx] - ac_expected).abs() < 0.02,
            "got {}, expected {}",
            out[0][mid_idx],
            ac_expected
        );
    }
}
