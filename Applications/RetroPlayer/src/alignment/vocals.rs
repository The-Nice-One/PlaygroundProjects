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

fn hann_periodic(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / n as f32).cos()))
        .collect()
}

pub fn extract_vocals_stereo_via_backend(
    stereo_44k: &[Vec<f32>; 2],
    backend: &mut dyn InferenceBackend,
    cancel_check: &dyn Fn() -> bool,
) -> Result<[Vec<f32>; 2], AlignError> {
    let orig_len = stereo_44k[0].len().min(stereo_44k[1].len());
    if orig_len == 0 {
        return Err(AlignError::AudioDecode("empty stereo input for vocal extraction".into()));
    }

    let pad = MDX_N_FFT / 2;
    let min_padded = orig_len + 2 * pad;
    let padded_len = if min_padded < MDX_N_FFT {
        MDX_N_FFT
    } else {
        let rem = (min_padded - MDX_N_FFT) % MDX_HOP;
        if rem == 0 { min_padded } else { min_padded + (MDX_HOP - rem) }
    };
    let n_frames = (padded_len - MDX_N_FFT) / MDX_HOP + 1;

    let win = hann_periodic(MDX_N_FFT);
    let mut planner = FftPlanner::<f32>::new();
    let fft_fwd = planner.plan_fft_forward(MDX_N_FFT);
    let fft_inv = planner.plan_fft_inverse(MDX_N_FFT);

    let mut stft_bins: [Vec<Complex<f32>>; 2] = [
        vec![Complex::new(0.0, 0.0); n_frames * MDX_DIM_F],
        vec![Complex::new(0.0, 0.0); n_frames * MDX_DIM_F],
    ];
    let mut work = vec![Complex::new(0.0, 0.0); MDX_N_FFT];

    for ch in 0..2 {
        let mut padded = vec![0.0_f32; padded_len];
        padded[pad..pad + orig_len].copy_from_slice(&stereo_44k[ch][..orig_len]);

        for f_idx in 0..n_frames {
            let start = f_idx * MDX_HOP;
            for i in 0..MDX_N_FFT {
                work[i] = Complex::new(padded[start + i] * win[i], 0.0);
            }
            fft_fwd.process(&mut work);
            let dst = &mut stft_bins[ch][f_idx * MDX_DIM_F..(f_idx + 1) * MDX_DIM_F];
            dst.copy_from_slice(&work[..MDX_DIM_F]);
        }
    }

    let mut acc_bins: [Vec<Complex<f32>>; 2] = [
        vec![Complex::new(0.0, 0.0); n_frames * MDX_DIM_F],
        vec![Complex::new(0.0, 0.0); n_frames * MDX_DIM_F],
    ];
    let mut frame_hits = vec![0.0_f32; n_frames];

    let step_t = (MDX_DIM_T / 2).max(1);
    let mut chunk_start = 0usize;
    let tensor_len = 4 * MDX_DIM_F * MDX_DIM_T;
    let mut tensor = vec![0.0_f32; tensor_len];

    loop {
        if cancel_check() {
            return Err(AlignError::Cancelled);
        }
        let valid_t = (n_frames - chunk_start).min(MDX_DIM_T);
        tensor.fill(0.0);

        for t in 0..valid_t {
            let f_idx = chunk_start + t;
            for freq in 0..MDX_DIM_F {
                let l = stft_bins[0][f_idx * MDX_DIM_F + freq];
                let r = stft_bins[1][f_idx * MDX_DIM_F + freq];
                let base = freq * MDX_DIM_T + t;
                tensor[base] = l.re;
                tensor[MDX_DIM_F * MDX_DIM_T + base] = l.im;
                tensor[2 * MDX_DIM_F * MDX_DIM_T + base] = r.re;
                tensor[3 * MDX_DIM_F * MDX_DIM_T + base] = r.im;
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

        for t in 0..valid_t {
            let f_idx = chunk_start + t;
            frame_hits[f_idx] += 1.0;
            for freq in 0..MDX_DIM_F {
                let base = freq * MDX_DIM_T + t;
                acc_bins[0][f_idx * MDX_DIM_F + freq] += Complex::new(
                    pred[base],
                    pred[MDX_DIM_F * MDX_DIM_T + base],
                );
                acc_bins[1][f_idx * MDX_DIM_F + freq] += Complex::new(
                    pred[2 * MDX_DIM_F * MDX_DIM_T + base],
                    pred[3 * MDX_DIM_F * MDX_DIM_T + base],
                );
            }
        }

        if chunk_start + valid_t >= n_frames {
            break;
        }
        chunk_start = (chunk_start + step_t).min(n_frames.saturating_sub(MDX_DIM_T));
        if chunk_start + valid_t >= n_frames {
            // Avoid infinite loop on trailing tail when remaining frames <= MDX_DIM_T
            if frame_hits[n_frames - 1] > 0.0 {
                break;
            }
        }
    }

    let inv_scale = 1.0 / MDX_N_FFT as f32;
    let mut out_stereo: [Vec<f32>; 2] = [Vec::new(), Vec::new()];
    let mut norm = vec![0.0_f32; padded_len];

    for ch in 0..2 {
        let mut out_padded = vec![0.0_f32; padded_len];
        if ch == 0 {
            norm.fill(0.0);
        }

        for f_idx in 0..n_frames {
            let hit_inv = if frame_hits[f_idx] > 0.0 {
                1.0 / frame_hits[f_idx]
            } else {
                0.0
            };
            work.fill(Complex::new(0.0, 0.0));
            let slice = &acc_bins[ch][f_idx * MDX_DIM_F..(f_idx + 1) * MDX_DIM_F];
            work[0] = Complex::new(slice[0].re * hit_inv, 0.0);
            for freq in 1..MDX_DIM_F {
                let val = slice[freq] * hit_inv;
                work[freq] = val;
                work[MDX_N_FFT - freq] = val.conj();
            }

            fft_inv.process(&mut work);
            let start = f_idx * MDX_HOP;
            for i in 0..MDX_N_FFT {
                let sample = work[i].re * inv_scale;
                out_padded[start + i] += sample * win[i];
                if ch == 0 {
                    norm[start + i] += win[i] * win[i];
                }
            }
        }

        let mut trimmed = vec![0.0_f32; orig_len];
        for i in 0..orig_len {
            let d = norm[pad + i];
            trimmed[i] = if d > 1.0e-8 { out_padded[pad + i] / d } else { 0.0 };
        }
        out_stereo[ch] = trimmed;
    }

    Ok(out_stereo)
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
        let out = extract_vocals_stereo_via_backend(
            &[left.clone(), right.clone()],
            &mut backend,
            &|| false,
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
}
