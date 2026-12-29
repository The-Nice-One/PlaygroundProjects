use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kira::sound::PlaybackState;
use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle};
use kira::sound::streaming::{
    Decoder as KiraDecoder, StreamingSoundData, StreamingSoundHandle,
};
use kira::{AudioManager, Decibels, DefaultBackend, Frame, Tween, Value};
use lofty::file::AudioFile;
use lofty::probe::Probe;
use symphonia::core::audio::{AudioBuffer, AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder as SymphoniaCodecDecoder, DecoderOptions};
use symphonia::core::conv::{FromSample, IntoSample};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::sample::Sample;
use symphonia::core::units::{Time, TimeBase};

/// Unified handle wrapping either a buffered static track or a Symphonia-backed stream.
pub enum PlaybackHandle {
    Static(StaticSoundHandle),
    Streaming(StreamingSoundHandle<anyhow::Error>),
}

impl PlaybackHandle {
    pub fn state(&self) -> PlaybackState {
        match self {
            Self::Static(h) => h.state(),
            Self::Streaming(h) => h.state(),
        }
    }

    pub fn position(&self) -> f64 {
        match self {
            Self::Static(h) => h.position(),
            Self::Streaming(h) => h.position(),
        }
    }

    pub fn set_volume(&mut self, volume: impl Into<Value<Decibels>>, tween: Tween) {
        match self {
            Self::Static(h) => h.set_volume(volume, tween),
            Self::Streaming(h) => h.set_volume(volume, tween),
        }
    }

    pub fn pause(&mut self, tween: Tween) {
        match self {
            Self::Static(h) => h.pause(tween),
            Self::Streaming(h) => h.pause(tween),
        }
    }

    pub fn resume(&mut self, tween: Tween) {
        match self {
            Self::Static(h) => h.resume(tween),
            Self::Streaming(h) => h.resume(tween),
        }
    }

    pub fn stop(&mut self, tween: Tween) {
        match self {
            Self::Static(h) => h.stop(tween),
            Self::Streaming(h) => h.stop(tween),
        }
    }

    pub fn seek_to(&mut self, position: f64) {
        match self {
            Self::Static(h) => h.seek_to(position),
            Self::Streaming(h) => h.seek_to(position),
        }
    }
}

/// Probes `path` with Symphonia and returns `true` if a playable audio track and codec exist.
pub fn is_symphonia_audio_supported(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let Ok(probed) = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return false;
    };
    let Some(track) = probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
    else {
        return false;
    };
    symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .is_ok()
}

/// Streaming Kira decoder backed by Symphonia that selects the first valid audio track.
pub struct SymphoniaStreamDecoder {
    path: PathBuf,
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn SymphoniaCodecDecoder>,
    sample_rate: u32,
    num_frames: usize,
    track_id: u32,
    time_base: Option<TimeBase>,
    current_frame: usize,
}

impl SymphoniaStreamDecoder {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?;
        let format_reader = probed.format;
        let track = format_reader
            .tracks()
            .iter()
            .find(|t| {
                t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some()
            })
            .ok_or_else(|| anyhow::anyhow!("no playable audio track found in {:?}", path))?;
        let track_id = track.id;
        let codec_params = track.codec_params.clone();
        let sample_rate = codec_params
            .sample_rate
            .ok_or_else(|| anyhow::anyhow!("missing audio sample rate in {:?}", path))?;
        let time_base = codec_params.time_base;

        let num_frames = if let Some(n_frames) = codec_params.n_frames {
            if let Some(tb) = time_base {
                let dur = tb.calc_time(n_frames);
                ((dur.seconds as f64 + dur.frac) * sample_rate as f64).round() as usize
            } else {
                n_frames as usize
            }
        } else if let Ok(tagged) = Probe::open(path).and_then(|p| p.read()) {
            let secs = tagged.properties().duration().as_secs_f64();
            (secs * sample_rate as f64).round() as usize
        } else {
            anyhow::bail!("unable to determine audio frame count for {:?}", path);
        };

        let decoder =
            symphonia::default::get_codecs().make(&codec_params, &DecoderOptions::default())?;

        Ok(Self {
            path: path.to_path_buf(),
            format_reader,
            decoder,
            sample_rate,
            num_frames: num_frames.max(1),
            track_id,
            time_base,
            current_frame: 0,
        })
    }

    fn frames_from_buffer_ref(buffer: &AudioBufferRef) -> anyhow::Result<Vec<Frame>> {
        match buffer {
            AudioBufferRef::U8(b) => Self::frames_from_buffer(b),
            AudioBufferRef::U16(b) => Self::frames_from_buffer(b),
            AudioBufferRef::U24(b) => Self::frames_from_buffer(b),
            AudioBufferRef::U32(b) => Self::frames_from_buffer(b),
            AudioBufferRef::S8(b) => Self::frames_from_buffer(b),
            AudioBufferRef::S16(b) => Self::frames_from_buffer(b),
            AudioBufferRef::S24(b) => Self::frames_from_buffer(b),
            AudioBufferRef::S32(b) => Self::frames_from_buffer(b),
            AudioBufferRef::F32(b) => Self::frames_from_buffer(b),
            AudioBufferRef::F64(b) => Self::frames_from_buffer(b),
        }
    }

    fn frames_from_buffer<S: Sample>(buffer: &AudioBuffer<S>) -> anyhow::Result<Vec<Frame>>
    where
        f32: FromSample<S>,
    {
        match buffer.spec().channels.count() {
            0 => Ok(Vec::new()),
            1 => Ok(buffer
                .chan(0)
                .iter()
                .map(|s| Frame::from_mono((*s).into_sample()))
                .collect()),
            _ => Ok(buffer
                .chan(0)
                .iter()
                .zip(buffer.chan(1).iter())
                .map(|(l, r)| Frame::new((*l).into_sample(), (*r).into_sample()))
                .collect()),
        }
    }
}

impl KiraDecoder for SymphoniaStreamDecoder {
    type Error = anyhow::Error;

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn num_frames(&self) -> usize {
        self.num_frames
    }

    fn decode(&mut self) -> Result<Vec<Frame>, Self::Error> {
        loop {
            let packet = match self.format_reader.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    let remaining = self.num_frames.saturating_sub(self.current_frame);
                    let pad = remaining.min(1024).max(1);
                    self.current_frame += pad;
                    return Ok(vec![Frame::ZERO; pad]);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let frames = Self::frames_from_buffer_ref(&decoded)?;
                    if frames.is_empty() {
                        continue;
                    }
                    self.current_frame += frames.len();
                    return Ok(frames);
                }
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn seek(&mut self, index: usize) -> Result<usize, Self::Error> {
        let clamped = index.min(self.num_frames);
        if clamped == 0 && self.current_frame == 0 {
            return Ok(0);
        }
        let secs_f = clamped as f64 / self.sample_rate as f64;
        let whole = secs_f.trunc() as u64;
        let frac = secs_f.fract();
        match self.format_reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(whole, frac),
                track_id: Some(self.track_id),
            },
        ) {
            Ok(seeked_to) => {
                self.decoder.reset();
                let actual_frame = if let Some(tb) = self.time_base {
                    let dur = tb.calc_time(seeked_to.actual_ts);
                    ((dur.seconds as f64 + dur.frac) * self.sample_rate as f64).round() as usize
                } else {
                    seeked_to.actual_ts as usize
                };
                self.current_frame = actual_frame;
                Ok(actual_frame)
            }
            Err(err) if clamped == 0 => {
                // Fallback for containers whose auxiliary tracks prevent seeking back to 0.
                let reopened = Self::open(&self.path).map_err(|_| err)?;
                *self = reopened;
                Ok(0)
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// Loads `path` into Kira using `StaticSoundData` for standard audio or streaming for `.mp4`.
pub fn play_track(
    manager: &mut AudioManager<DefaultBackend>,
    path: &Path,
    volume_db: Decibels,
) -> anyhow::Result<(PlaybackHandle, Duration)> {
    let is_mp4 = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));

    if !is_mp4 && let Ok(sound_data) = StaticSoundData::from_file(path) {
        let duration = sound_data.unsliced_duration();
        let mut handle = manager
            .play(sound_data)
            .map_err(|e| anyhow::anyhow!("audio play error: {}", e))?;
        handle.set_volume(volume_db, Tween::default());
        return Ok((PlaybackHandle::Static(handle), duration));
    }

    let decoder = SymphoniaStreamDecoder::open(path)?;
    let streaming_data = StreamingSoundData::from_decoder(decoder);
    let duration = streaming_data.duration();
    let mut handle = manager
        .play(streaming_data)
        .map_err(|e| anyhow::anyhow!("streaming audio play error: {}", e))?;
    handle.set_volume(volume_db, Tween::default());
    Ok((PlaybackHandle::Streaming(handle), duration))
}

#[cfg(test)]
fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: [u8; 3], payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags);
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

/// Builds a minimal valid `+faststart` ISOMP4 (`ftyp` + `moov` + `mdat`) with:
/// - Track 1: `vide` (`avc1`, 1 dummy 4-byte sample) mimicking video-first YouTube MP4s
/// - Track 2: `soun` (`mp4a` AAC-LC 44.1 kHz stereo, 2 silent frames = 2048 samples)
#[cfg(test)]
pub fn write_minimal_mp4(path: &Path) -> std::io::Result<()> {
    let aac_frame: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
    let frame_len = aac_frame.len() as u32;
    let timescale: u32 = 44_100;
    let duration: u32 = 2048;

    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");

    let mut mvhd_p = vec![0u8; 96];
    mvhd_p[8..12].copy_from_slice(&timescale.to_be_bytes());
    mvhd_p[12..16].copy_from_slice(&duration.to_be_bytes());
    mvhd_p[16..20].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    mvhd_p[20..22].copy_from_slice(&0x0100_u16.to_be_bytes());
    mvhd_p[32..36].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    mvhd_p[48..52].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    mvhd_p[64..68].copy_from_slice(&0x4000_0000_u32.to_be_bytes());
    mvhd_p[92..96].copy_from_slice(&3_u32.to_be_bytes());
    let mvhd = mp4_full_box(b"mvhd", 0, [0; 3], &mvhd_p);

    let mut tkhd_v = vec![0u8; 80];
    tkhd_v[8..12].copy_from_slice(&1_u32.to_be_bytes());
    tkhd_v[16..20].copy_from_slice(&duration.to_be_bytes());
    tkhd_v[36..40].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    tkhd_v[52..56].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    tkhd_v[68..72].copy_from_slice(&0x4000_0000_u32.to_be_bytes());
    tkhd_v[72..76].copy_from_slice(&(320_u32 << 16).to_be_bytes());
    tkhd_v[76..80].copy_from_slice(&(240_u32 << 16).to_be_bytes());
    let tkhd_v = mp4_full_box(b"tkhd", 0, [0, 0, 3], &tkhd_v);

    let mut mdhd_v = vec![0u8; 20];
    mdhd_v[8..12].copy_from_slice(&1000_u32.to_be_bytes());
    mdhd_v[12..16].copy_from_slice(&46_u32.to_be_bytes());
    let mdhd_v = mp4_full_box(b"mdhd", 0, [0; 3], &mdhd_v);

    let mut hdlr_v = vec![0u8; 21];
    hdlr_v[4..8].copy_from_slice(b"vide");
    let hdlr_v = mp4_full_box(b"hdlr", 0, [0; 3], &hdlr_v);

    let vmhd = mp4_full_box(b"vmhd", 0, [0, 0, 1], &[0u8; 8]);
    let url_box = mp4_full_box(b"url ", 0, [0, 0, 1], &[]);
    let mut dref_p = 1_u32.to_be_bytes().to_vec();
    dref_p.extend_from_slice(&url_box);
    let dref = mp4_full_box(b"dref", 0, [0; 3], &dref_p);
    let dinf = mp4_box(b"dinf", &dref);

    let mut avc1_p = vec![0u8; 78];
    avc1_p[6..8].copy_from_slice(&1_u16.to_be_bytes());
    avc1_p[24..26].copy_from_slice(&320_u16.to_be_bytes());
    avc1_p[26..28].copy_from_slice(&240_u16.to_be_bytes());
    avc1_p[28..32].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    avc1_p[32..36].copy_from_slice(&0x0048_0000_u32.to_be_bytes());
    avc1_p[40..42].copy_from_slice(&1_u16.to_be_bytes());
    avc1_p[74..76].copy_from_slice(&24_u16.to_be_bytes());
    avc1_p[76..78].copy_from_slice(&0xFFFF_u16.to_be_bytes());
    let avc1 = mp4_box(b"avc1", &avc1_p);
    let mut stsd_v_p = 1_u32.to_be_bytes().to_vec();
    stsd_v_p.extend_from_slice(&avc1);
    let stsd_v = mp4_full_box(b"stsd", 0, [0; 3], &stsd_v_p);
    let mut stts_v_p = Vec::new();
    stts_v_p.extend_from_slice(&1_u32.to_be_bytes());
    stts_v_p.extend_from_slice(&1_u32.to_be_bytes());
    stts_v_p.extend_from_slice(&46_u32.to_be_bytes());
    let stts_v = mp4_full_box(b"stts", 0, [0; 3], &stts_v_p);
    let mut stsc_v_p = Vec::new();
    stsc_v_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_v_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_v_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_v_p.extend_from_slice(&1_u32.to_be_bytes());
    let stsc_v = mp4_full_box(b"stsc", 0, [0; 3], &stsc_v_p);
    let mut stsz_v_p = Vec::new();
    stsz_v_p.extend_from_slice(&4_u32.to_be_bytes());
    stsz_v_p.extend_from_slice(&1_u32.to_be_bytes());
    let stsz_v = mp4_full_box(b"stsz", 0, [0; 3], &stsz_v_p);
    let make_trak_v = |video_offset: u32| {
        let mut stco_v_p = Vec::new();
        stco_v_p.extend_from_slice(&1_u32.to_be_bytes());
        stco_v_p.extend_from_slice(&video_offset.to_be_bytes());
        let stco_v = mp4_full_box(b"stco", 0, [0; 3], &stco_v_p);
        let stbl_v = mp4_box(
            b"stbl",
            &[
                stsd_v.clone(),
                stts_v.clone(),
                stsc_v.clone(),
                stsz_v.clone(),
                stco_v,
            ]
            .concat(),
        );
        let minf_v = mp4_box(b"minf", &[vmhd.clone(), dinf.clone(), stbl_v].concat());
        let mdia_v = mp4_box(b"mdia", &[mdhd_v.clone(), hdlr_v.clone(), minf_v].concat());
        mp4_box(b"trak", &[tkhd_v.clone(), mdia_v].concat())
    };

    let mut tkhd_a = vec![0u8; 80];
    tkhd_a[8..12].copy_from_slice(&2_u32.to_be_bytes());
    tkhd_a[16..20].copy_from_slice(&duration.to_be_bytes());
    tkhd_a[32..34].copy_from_slice(&0x0100_u16.to_be_bytes());
    tkhd_a[36..40].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    tkhd_a[52..56].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    tkhd_a[68..72].copy_from_slice(&0x4000_0000_u32.to_be_bytes());
    let tkhd_a = mp4_full_box(b"tkhd", 0, [0, 0, 3], &tkhd_a);

    let mut mdhd_a = vec![0u8; 20];
    mdhd_a[8..12].copy_from_slice(&timescale.to_be_bytes());
    mdhd_a[12..16].copy_from_slice(&duration.to_be_bytes());
    let mdhd_a = mp4_full_box(b"mdhd", 0, [0; 3], &mdhd_a);

    let mut hdlr_a = vec![0u8; 21];
    hdlr_a[4..8].copy_from_slice(b"soun");
    let hdlr_a = mp4_full_box(b"hdlr", 0, [0; 3], &hdlr_a);

    let smhd = mp4_full_box(b"smhd", 0, [0; 3], &[0u8; 4]);
    let esds_payload: [u8; 27] = [
        0x03, 25, 0x00, 0x02, 0x00, 0x04, 17, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01, 0xF4, 0x00,
        0x00, 0x01, 0xF4, 0x00, 0x05, 2, 0x12, 0x10, 0x06, 1, 0x02,
    ];
    let esds = mp4_full_box(b"esds", 0, [0; 3], &esds_payload);

    let mut mp4a_p = vec![0u8; 28];
    mp4a_p[6..8].copy_from_slice(&1_u16.to_be_bytes());
    mp4a_p[16..18].copy_from_slice(&2_u16.to_be_bytes());
    mp4a_p[18..20].copy_from_slice(&16_u16.to_be_bytes());
    mp4a_p[24..28].copy_from_slice(&(timescale << 16).to_be_bytes());
    mp4a_p.extend_from_slice(&esds);
    let mp4a = mp4_box(b"mp4a", &mp4a_p);

    let mut stsd_a_p = 1_u32.to_be_bytes().to_vec();
    stsd_a_p.extend_from_slice(&mp4a);
    let stsd_a = mp4_full_box(b"stsd", 0, [0; 3], &stsd_a_p);

    let mut stts_a_p = Vec::new();
    stts_a_p.extend_from_slice(&1_u32.to_be_bytes());
    stts_a_p.extend_from_slice(&2_u32.to_be_bytes());
    stts_a_p.extend_from_slice(&1024_u32.to_be_bytes());
    let stts_a = mp4_full_box(b"stts", 0, [0; 3], &stts_a_p);

    let mut stsc_a_p = Vec::new();
    stsc_a_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_a_p.extend_from_slice(&1_u32.to_be_bytes());
    stsc_a_p.extend_from_slice(&2_u32.to_be_bytes());
    stsc_a_p.extend_from_slice(&1_u32.to_be_bytes());
    let stsc_a = mp4_full_box(b"stsc", 0, [0; 3], &stsc_a_p);

    let mut stsz_a_p = Vec::new();
    stsz_a_p.extend_from_slice(&frame_len.to_be_bytes());
    stsz_a_p.extend_from_slice(&2_u32.to_be_bytes());
    let stsz_a = mp4_full_box(b"stsz", 0, [0; 3], &stsz_a_p);

    let make_trak_a = |chunk_offset: u32| {
        let mut stco_a_p = Vec::new();
        stco_a_p.extend_from_slice(&1_u32.to_be_bytes());
        stco_a_p.extend_from_slice(&chunk_offset.to_be_bytes());
        let stco_a = mp4_full_box(b"stco", 0, [0; 3], &stco_a_p);
        let stbl_a = mp4_box(
            b"stbl",
            &[
                stsd_a.clone(),
                stts_a.clone(),
                stsc_a.clone(),
                stsz_a.clone(),
                stco_a,
            ]
            .concat(),
        );
        let minf_a = mp4_box(b"minf", &[smhd.clone(), dinf.clone(), stbl_a].concat());
        let mdia_a = mp4_box(b"mdia", &[mdhd_a.clone(), hdlr_a.clone(), minf_a].concat());
        mp4_box(b"trak", &[tkhd_a.clone(), mdia_a].concat())
    };

    let dummy_moov = mp4_box(
        b"moov",
        &[mvhd.clone(), make_trak_v(0), make_trak_a(0)].concat(),
    );
    let video_offset = (ftyp.len() + dummy_moov.len() + 8) as u32;
    let audio_offset = video_offset + 4;
    let real_moov = mp4_box(
        b"moov",
        &[mvhd, make_trak_v(video_offset), make_trak_a(audio_offset)].concat(),
    );

    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&[0u8; 4]);
    mdat_payload.extend_from_slice(&aac_frame);
    mdat_payload.extend_from_slice(&aac_frame);
    let mdat = mp4_box(b"mdat", &mdat_payload);

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&real_moov);
    file_bytes.extend_from_slice(&mdat);
    std::fs::write(path, file_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_symphonia_stream_decoder_handles_video_first_mp4_decode_eof_and_seek() {
        let temp_root = std::env::temp_dir().join(format!(
            "retro_test_playback_mp4_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        std::fs::create_dir_all(&temp_root).unwrap();

        let mp4_path = temp_root.join("video_first.mp4");
        write_minimal_mp4(&mp4_path).unwrap();

        assert!(is_symphonia_audio_supported(&mp4_path));
        // StaticSoundData::from_file defaults to track 0 (video) and fails, whereas streaming succeeds.
        assert!(StaticSoundData::from_file(&mp4_path).is_err());

        let mut dec = SymphoniaStreamDecoder::open(&mp4_path).unwrap();
        assert_eq!(dec.sample_rate(), 44_100);
        assert_eq!(dec.num_frames(), 2048);

        let mut decoded = 0usize;
        while decoded < dec.num_frames() {
            let chunk = dec.decode().unwrap();
            assert!(!chunk.is_empty());
            decoded += chunk.len();
        }
        assert_eq!(decoded, 2048);

        // Extra decode beyond EOF emits zero-padding rather than failing with UnexpectedEof.
        let eof_pad = dec.decode().unwrap();
        assert!(!eof_pad.is_empty());

        // Seek back to start works cleanly.
        assert_eq!(dec.seek(0).unwrap(), 0);
        let redecoded = dec.decode().unwrap();
        assert_eq!(redecoded.len(), 1024);

        let streaming =
            StreamingSoundData::from_decoder(SymphoniaStreamDecoder::open(&mp4_path).unwrap());
        assert_eq!(streaming.num_frames(), 2048);

        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_is_symphonia_audio_supported_rejects_corrupt_or_missing() {
        let temp_root = std::env::temp_dir().join(format!(
            "retro_test_playback_invalid_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        std::fs::create_dir_all(&temp_root).unwrap();

        let missing = temp_root.join("missing.mp4");
        assert!(!is_symphonia_audio_supported(&missing));

        let corrupt = temp_root.join("corrupt.mp4");
        std::fs::write(&corrupt, b"not an mp4 file").unwrap();
        assert!(!is_symphonia_audio_supported(&corrupt));

        let _ = std::fs::remove_dir_all(&temp_root);
    }
}
