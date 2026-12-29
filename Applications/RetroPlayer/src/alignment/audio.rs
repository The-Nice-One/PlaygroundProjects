use std::path::Path;

use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use super::AlignError;

pub const ACOUSTIC_SAMPLE_RATE: usize = 16_000;
pub const ACOUSTIC_FRAME_SAMPLES: usize = 320;
pub const ACOUSTIC_TAIL_PAD_SAMPLES: usize = 80;
pub const MDX_SAMPLE_RATE: usize = 44_100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkWindow {
    pub start_sample: usize,
    pub end_sample: usize,
    pub left_trim_frames: usize,
    pub keep_frames: usize,
}

pub fn wav2vec2_conv_out_len(in_samples: usize) -> usize {
    const LAYERS: [(usize, usize); 7] = [
        (10, 5),
        (3, 2),
        (3, 2),
        (3, 2),
        (3, 2),
        (2, 2),
        (2, 2),
    ];
    let mut len = in_samples;
    for (k, s) in LAYERS {
        if len < k {
            return 0;
        }
        len = (len - k) / s + 1;
    }
    len
}

pub fn build_acoustic_chunk_schedule(total_samples: usize) -> Vec<ChunkWindow> {
    if total_samples == 0 {
        return Vec::new();
    }
    let interior_samples = 24 * ACOUSTIC_SAMPLE_RATE;
    let context_left_frames = 100usize; // 2.0 s at 50 Hz
    let context_left_samples = context_left_frames * ACOUSTIC_FRAME_SAMPLES;
    let context_right_samples = 2 * ACOUSTIC_SAMPLE_RATE + ACOUSTIC_TAIL_PAD_SAMPLES;

    let mut windows = Vec::new();
    let mut pos = 0usize;
    while pos < total_samples {
        let start_sample = pos.saturating_sub(context_left_samples);
        let left_trim_frames = (pos - start_sample) / ACOUSTIC_FRAME_SAMPLES;
        let interior_end = (pos + interior_samples).min(total_samples);
        let keep_frames = (interior_end - pos).div_ceil(ACOUSTIC_FRAME_SAMPLES);
        let end_sample = if interior_end == total_samples {
            let min_end = pos + keep_frames * ACOUSTIC_FRAME_SAMPLES + ACOUSTIC_TAIL_PAD_SAMPLES;
            min_end.max(start_sample + 400)
        } else {
            interior_end + context_right_samples
        };
        windows.push(ChunkWindow {
            start_sample,
            end_sample,
            left_trim_frames,
            keep_frames,
        });
        pos = interior_end;
    }
    windows
}

pub fn normalize_zero_mean_unit_var(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let n = samples.len() as f64;
    let mean = samples.iter().map(|&v| v as f64).sum::<f64>() / n;
    let var = samples
        .iter()
        .map(|&v| {
            let d = v as f64 - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let inv_std = if var > 1.0e-12 {
        (1.0 / (var + 1.0e-7).sqrt()) as f32
    } else {
        0.0
    };
    let mean_f = mean as f32;
    samples.iter().map(|&v| (v - mean_f) * inv_std).collect()
}

pub fn decode_raw_planar(audio_path: &Path) -> Result<(Vec<Vec<f32>>, u32), AlignError> {
    let file = std::fs::File::open(audio_path)
        .map_err(|e| AlignError::AudioDecode(format!("open {:?}: {}", audio_path, e)))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = audio_path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AlignError::AudioDecode(format!("probe {:?}: {}", audio_path, e)))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
        .ok_or_else(|| AlignError::AudioDecode("no playable audio track found".into()))?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let sample_rate = codec_params
        .sample_rate
        .ok_or_else(|| AlignError::AudioDecode("missing sample rate".into()))?;
    let channels_hint = codec_params.channels.map(|c| c.count()).unwrap_or(1).max(1);

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|e| AlignError::AudioDecode(format!("decoder init: {}", e)))?;

    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels_hint];
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(pkt) => pkt,
            Err(SymphoniaError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(AlignError::AudioDecode(format!("packet read: {}", e))),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let ch_count = spec.channels.count().max(1);
                if planar.len() != ch_count {
                    planar.resize_with(ch_count, Vec::new);
                }
                let capacity = decoded.capacity() as u64;
                let sbuf = sample_buf.get_or_insert_with(|| SampleBuffer::new(capacity, spec));
                if sbuf.capacity() < decoded.capacity() * ch_count {
                    *sbuf = SampleBuffer::new(capacity, spec);
                }
                sbuf.copy_interleaved_ref(decoded);
                let interleaved = sbuf.samples();
                for frame in interleaved.chunks_exact(ch_count) {
                    for (c, &sample) in frame.iter().enumerate() {
                        planar[c].push(sample);
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => return Err(AlignError::AudioDecode(format!("decode: {}", e))),
        }
    }

    if planar.is_empty() || planar[0].is_empty() {
        return Err(AlignError::AudioDecode("empty decoded audio".into()));
    }
    Ok((planar, sample_rate))
}

pub fn resample_channels(
    channels: &[Vec<f32>],
    in_rate: u32,
    out_rate: u32,
) -> Result<Vec<Vec<f32>>, AlignError> {
    if in_rate == out_rate {
        return Ok(channels.to_vec());
    }
    let ch_count = channels.len();
    let input_len = channels.first().map(|c| c.len()).unwrap_or(0);
    if ch_count == 0 || input_len == 0 {
        return Ok(channels.to_vec());
    }

    let input = SequentialSliceOfVecs::new(channels, ch_count, input_len)
        .map_err(|e| AlignError::AudioDecode(format!("resample input adapter: {:?}", e)))?;

    if let Ok(mut fft) =
        Fft::<f32>::new(in_rate as usize, out_rate as usize, 1024, ch_count, FixedSync::Input)
    {
        let needed = fft.process_all_needed_output_len(input_len);
        let mut out_vecs = vec![vec![0.0_f32; needed]; ch_count];
        let mut output = SequentialSliceOfVecs::new_mut(&mut out_vecs, ch_count, needed)
            .map_err(|e| AlignError::AudioDecode(format!("resample output adapter: {:?}", e)))?;
        let (_nbr_in, nbr_out) = fft
            .process_all_into_buffer(&input, &mut output, input_len, None)
            .map_err(|e| AlignError::AudioDecode(format!("fft resample: {}", e)))?;
        for ch in &mut out_vecs {
            ch.truncate(nbr_out);
        }
        return Ok(out_vecs);
    }

    let ratio = out_rate as f64 / in_rate as f64;
    let params = SincInterpolationParameters {
        sinc_len: 64,
        f_cutoff: Some(0.95),
        interpolation: SincInterpolationType::Cubic,
        oversampling_factor: 16,
        window: WindowFunction::BlackmanHarris2,
    };
    let mut sinc = Async::<f32>::new_sinc(ratio, 1.1, &params, 1024, ch_count, FixedAsync::Input)
        .map_err(|e| AlignError::AudioDecode(format!("sinc resampler init: {}", e)))?;
    let needed = sinc.process_all_needed_output_len(input_len);
    let mut out_vecs = vec![vec![0.0_f32; needed]; ch_count];
    let mut output = SequentialSliceOfVecs::new_mut(&mut out_vecs, ch_count, needed)
        .map_err(|e| AlignError::AudioDecode(format!("sinc output adapter: {:?}", e)))?;
    let (_nbr_in, nbr_out) = sinc
        .process_all_into_buffer(&input, &mut output, input_len, None)
        .map_err(|e| AlignError::AudioDecode(format!("sinc resample: {}", e)))?;
    for ch in &mut out_vecs {
        ch.truncate(nbr_out);
    }
    Ok(out_vecs)
}

pub fn downmix_mono(channels: &[Vec<f32>]) -> Vec<f32> {
    if channels.is_empty() {
        return Vec::new();
    }
    if channels.len() == 1 {
        return channels[0].clone();
    }
    let len = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let inv = 1.0 / channels.len() as f32;
    (0..len)
        .map(|i| channels.iter().map(|c| c[i]).sum::<f32>() * inv)
        .collect()
}

pub fn decode_mono_16khz(audio_path: &Path) -> Result<Vec<f32>, AlignError> {
    let (planar, rate) = decode_raw_planar(audio_path)?;
    let mono = vec![downmix_mono(&planar)];
    let mut resampled = resample_channels(&mono, rate, ACOUSTIC_SAMPLE_RATE as u32)?;
    Ok(resampled.swap_remove(0))
}

pub fn decode_stereo_44_1khz(audio_path: &Path) -> Result<[Vec<f32>; 2], AlignError> {
    let (mut planar, rate) = decode_raw_planar(audio_path)?;
    if planar.len() == 1 {
        let dup = planar[0].clone();
        planar.push(dup);
    } else if planar.len() > 2 {
        planar.truncate(2);
    }
    let mut resampled = resample_channels(&planar, rate, MDX_SAMPLE_RATE as u32)?;
    let right = resampled.pop().unwrap_or_default();
    let left = resampled.pop().unwrap_or_default();
    Ok([left, right])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_wav(path: &Path, sample_rate: u32, channels: u16, frames: usize) {
        use std::io::Write;
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = channels * (bits_per_sample / 8);
        let data_bytes = (frames * block_align as usize) as u32;
        let riff_size = 36 + data_bytes;

        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16_u32.to_le_bytes());
        buf.extend_from_slice(&1_u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * i as f32 / sample_rate as f32).sin()
                * 12000.0) as i16;
            for _ in 0..channels {
                buf.extend_from_slice(&sample.to_le_bytes());
            }
        }
        std::fs::File::create(path).unwrap().write_all(&buf).unwrap();
    }

    #[test]
    fn test_wav_decode_mono_and_stereo_resampling() {
        let tmp = std::env::temp_dir().join(format!("retro_align_wav_{}.wav", std::process::id()));
        write_test_wav(&tmp, 44_100, 2, 44_100);
        let mono = decode_mono_16khz(&tmp).unwrap();
        assert!((mono.len() as isize - 16_000).abs() < 400, "got {} samples", mono.len());
        let stereo = decode_stereo_44_1khz(&tmp).unwrap();
        assert_eq!(stereo[0].len(), 44_100);
        assert_eq!(stereo[1].len(), 44_100);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_zero_mean_unit_variance_normalization() {
        let norm = normalize_zero_mean_unit_var(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        let mean: f32 = norm.iter().sum::<f32>() / norm.len() as f32;
        let var: f32 = norm.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / norm.len() as f32;
        assert!(mean.abs() < 1.0e-5);
        assert!((var - 1.0).abs() < 1.0e-4);

        let silence = normalize_zero_mean_unit_var(&[0.0; 16]);
        assert!(silence.iter().all(|v| v.is_finite() && v.abs() < 1.0e-6));
    }

    #[test]
    fn test_chunk_schedule_zero_drift_arbitrary_length() {
        let total = 195 * ACOUSTIC_SAMPLE_RATE + 173;
        let expected_frames = total.div_ceil(ACOUSTIC_FRAME_SAMPLES);
        let chunks = build_acoustic_chunk_schedule(total);
        let kept: usize = chunks.iter().map(|c| c.keep_frames).sum();
        assert_eq!(kept, expected_frames);
        for c in &chunks {
            let len = c.end_sample - c.start_sample;
            assert!(wav2vec2_conv_out_len(len) >= c.left_trim_frames + c.keep_frames);
        }
    }

    #[test]
    fn test_decode_mono_16khz_accepts_video_first_mp4() {
        let tmp = std::env::temp_dir().join(format!(
            "retro_align_mp4_{}.mp4",
            std::process::id()
        ));
        crate::playback::write_minimal_mp4(&tmp).unwrap();
        let mono = decode_mono_16khz(&tmp).unwrap();
        assert!(!mono.is_empty());
        let _ = std::fs::remove_file(&tmp);
    }
}
