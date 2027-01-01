//! Audio sample loading/writing (WAV) and the lock-free recording buffer used by the Sampler and
//! Granular built-in modules.
//!
//! File I/O only ever happens on loader/UI threads. The audio thread writes recorded frames into
//! a preallocated [`RecorderBuffer`] using atomics only (no allocation, lock or I/O).

use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// Maximum recording length kept by a Sampler/Granular module (`RecorderBuffer`).
pub const MAX_RECORD_SECONDS: f32 = 12.0;
/// Maximum number of frames accepted from a loaded sample file (5 minutes at 192 kHz).
pub const MAX_SAMPLE_FRAMES: usize = 192_000 * 300;

/// Immutable stereo audio sample stored as two non-interleaved channels.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleBuffer {
    sample_rate: f64,
    left: Vec<f32>,
    right: Vec<f32>,
    source_name: String,
}

impl SampleBuffer {
    /// Creates a stereo sample from non-interleaved left/right channels.
    pub fn from_stereo(left: Vec<f32>, right: Vec<f32>, sample_rate: f64, name: &str) -> Self {
        let mut left = left;
        let mut right = right;
        let len = left.len().min(right.len()).min(MAX_SAMPLE_FRAMES);
        left.truncate(len);
        right.truncate(len);
        for value in left.iter_mut().chain(right.iter_mut()) {
            if !value.is_finite() {
                *value = 0.0;
            }
        }
        let sample_rate = if sample_rate.is_finite() && sample_rate >= 1_000.0 {
            sample_rate.clamp(1_000.0, 384_000.0)
        } else {
            48_000.0
        };
        Self {
            sample_rate,
            left,
            right,
            source_name: name.to_string(),
        }
    }

    /// Creates an empty silence sample (no frames).
    pub fn empty(name: &str) -> Self {
        Self::from_stereo(Vec::new(), Vec::new(), 48_000.0, name)
    }

    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    pub fn frames(&self) -> usize {
        self.left.len()
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }

    pub fn duration_seconds(&self) -> f64 {
        self.left.len() as f64 / self.sample_rate.max(1.0)
    }

    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    pub fn left(&self) -> &[f32] {
        &self.left
    }

    pub fn right(&self) -> &[f32] {
        &self.right
    }

    /// Channel slice by index (0 = left, others = right).
    pub fn channel(&self, channel: usize) -> &[f32] {
        if channel == 0 {
            &self.left
        } else {
            &self.right
        }
    }

    /// Linearly interpolated sample at fractional frame `frame` (clamped to the sample bounds).
    pub fn sample_linear(&self, channel: usize, frame: f32) -> f32 {
        let frames = self.frames();
        if frames == 0 || !frame.is_finite() {
            return 0.0;
        }
        let clamped = frame.clamp(0.0, (frames - 1) as f32);
        // For very long samples (> 2^24 frames) `(frames - 1) as f32` can round up to
        // `frames`, so clamp the integer index as well to avoid an out-of-bounds read.
        let index0 = (clamped.floor() as usize).min(frames - 1);
        let index1 = (index0 + 1).min(frames - 1);
        let mix = clamped - index0 as f32;
        let data = self.channel(channel);
        data[index0] + (data[index1] - data[index0]) * mix
    }

    /// Linearly interpolated sample at fractional frame `frame` using f64 math (avoids
    /// single-precision frame quantization on long samples).
    pub fn sample_linear_f64(&self, channel: usize, frame: f64) -> f32 {
        let frames = self.frames();
        if frames == 0 || !frame.is_finite() {
            return 0.0;
        }
        let clamped = frame.clamp(0.0, (frames - 1) as f64);
        let index0 = (clamped.floor() as usize).min(frames - 1);
        let index1 = (index0 + 1).min(frames - 1);
        let mix = (clamped - index0 as f64) as f32;
        let data = self.channel(channel);
        data[index0] + (data[index1] - data[index0]) * mix
    }

    /// Wrap-around sample read at fractional frame `frame` using f64 math (Granular / loops).
    pub fn sample_wrapped_f64(&self, channel: usize, frame: f64) -> f32 {
        let frames = self.frames();
        if frames == 0 || !frame.is_finite() {
            return 0.0;
        }
        let frames_f64 = frames as f64;
        let mut wrapped = frame.rem_euclid(frames_f64);
        if wrapped >= frames_f64 {
            wrapped = 0.0;
        }
        let index0 = (wrapped.floor() as usize).min(frames - 1);
        let index1 = (index0 + 1) % frames;
        let mix = (wrapped - wrapped.floor()) as f32;
        let data = self.channel(channel);
        data[index0] + (data[index1] - data[index0]) * mix
    }

    /// Linearly interpolated read inside the frame region `[region_start, region_start +
    /// region_frames)`, wrapping around at the region boundaries (not the full sample).
    pub fn sample_region_wrapped(
        &self,
        channel: usize,
        region_start: usize,
        region_frames: usize,
        frame: f64,
    ) -> f32 {
        let frames = self.frames();
        if frames == 0 || region_frames == 0 || !frame.is_finite() {
            return 0.0;
        }
        let start = region_start.min(frames - 1);
        let region_frames = region_frames.min(frames - start);
        if region_frames == 0 {
            return 0.0;
        }
        let region_f64 = region_frames as f64;
        let mut local = frame.rem_euclid(region_f64);
        if local >= region_f64 {
            local = 0.0;
        }
        let index0 = (local.floor() as usize).min(region_frames - 1);
        let index1 = (index0 + 1) % region_frames;
        let mix = (local - local.floor()) as f32;
        let data = self.channel(channel);
        let a = data[start + index0];
        let b = data[start + index1];
        a + (b - a) * mix
    }

    /// Linearly interpolated sample with wrap-around (granular reading, seamless loops).
    pub fn sample_wrapped(&self, channel: usize, frame: f32) -> f32 {
        let frames = self.frames();
        if frames == 0 || !frame.is_finite() {
            return 0.0;
        }
        let frames_f32 = frames as f32;
        let mut wrapped = frame.rem_euclid(frames_f32);
        // A tiny negative frame can round to `frames` in f32 after `rem_euclid`; wrap it
        // back to 0 instead of reading the last sample with a zero mix.
        if wrapped >= frames_f32 {
            wrapped = 0.0;
        }
        let index0 = (wrapped.floor() as usize).min(frames - 1);
        let index1 = (index0 + 1) % frames;
        let mix = wrapped - wrapped.floor();
        let data = self.channel(channel);
        data[index0] + (data[index1] - data[index0]) * mix
    }
}

/// Summary extracted from a RIFF WAVE file header, used to validate files before decoding.
struct WavFormat {
    format_tag: u16,
    channels: usize,
    sample_rate: u32,
    bits: u16,
    block_align: usize,
    data_offset: usize,
    data_len: usize,
}

fn parse_wav(bytes: &[u8]) -> Result<WavFormat, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF WAVE file".to_string());
    }
    let mut offset = 12usize;
    let mut format: Option<(u16, usize, u32, u16)> = None;
    let mut data: Option<(usize, usize)> = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let body = offset + 8;
        let available = bytes.len().saturating_sub(body).min(size);
        if id == b"fmt " && available >= 16 {
            let mut format_tag = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]) as usize;
            let sample_rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            if format_tag == 0xFFFE && available >= 26 {
                // WAVE_FORMAT_EXTENSIBLE: the first 2 bytes of the SubFormat GUID give the tag.
                format_tag = u16::from_le_bytes([bytes[body + 24], bytes[body + 25]]);
            }
            format = Some((format_tag, channels, sample_rate, bits));
        } else if id == b"data" {
            data = Some((body, available));
        }
        let padded = size + (size & 1);
        offset = body.saturating_add(padded);
    }
    let (format_tag, channels, sample_rate, bits) = format.ok_or("missing fmt chunk")?;
    let (data_offset, data_len) = data.ok_or("missing data chunk")?;
    if channels == 0 || channels > 16 {
        return Err("unsupported channel count".to_string());
    }
    if sample_rate == 0 {
        return Err("invalid sample rate".to_string());
    }
    let block_align = channels * (usize::from(bits) / 8).max(1);
    Ok(WavFormat {
        format_tag,
        channels,
        sample_rate,
        bits,
        block_align,
        data_offset,
        data_len,
    })
}

fn decode_i16(bytes: &[u8]) -> f32 {
    i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32_768.0
}

fn decode_i24(bytes: &[u8]) -> f32 {
    let value = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
    value as f32 / 8_388_608.0
}

fn decode_i32(bytes: &[u8]) -> f32 {
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 2_147_483_648.0
}

fn decode_f32(bytes: &[u8]) -> f32 {
    f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn decode_f64(bytes: &[u8]) -> f32 {
    f64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]) as f32
}

/// Decodes raw WAV bytes into a stereo [`SampleBuffer`] (mono is duplicated, extra channels are
/// ignored, PCM 8/16/24/32-bit and IEEE float 32/64-bit are supported).
pub fn load_wav_bytes(bytes: &[u8], name: &str) -> Result<SampleBuffer, String> {
    let format = parse_wav(bytes)?;
    let bytes_per_sample = usize::from(format.bits) / 8;
    if bytes_per_sample == 0 || bytes_per_sample > 8 {
        return Err(format!("unsupported bit depth {}", format.bits));
    }
    if format.block_align == 0 {
        return Err("invalid block alignment".to_string());
    }
    let supported = matches!(
        (format.format_tag, format.bits),
        (1, 8 | 16 | 24 | 32) | (3, 32 | 64)
    );
    if !supported {
        return Err(format!(
            "unsupported WAV encoding (format {}, {} bits)",
            format.format_tag, format.bits
        ));
    }
    let available_frames = format.data_len / format.block_align;
    let frames = available_frames.min(MAX_SAMPLE_FRAMES);
    let data = &bytes[format.data_offset..format.data_offset + format.data_len];
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for frame in 0..frames {
        let base = frame * format.block_align;
        let read = |channel: usize| -> f32 {
            let start = base + channel * bytes_per_sample;
            let slice = &data[start..start + bytes_per_sample];
            match (format.format_tag, format.bits) {
                (1, 8) => (slice[0] as f32 - 128.0) / 128.0,
                (1, 16) => decode_i16(slice),
                (1, 24) => decode_i24(slice),
                (1, 32) => decode_i32(slice),
                (3, 32) => decode_f32(slice),
                (3, 64) => decode_f64(slice),
                _ => 0.0,
            }
        };
        let l = read(0);
        let r = if format.channels >= 2 { read(1) } else { l };
        left.push(l);
        right.push(r);
    }
    Ok(SampleBuffer::from_stereo(
        left,
        right,
        f64::from(format.sample_rate),
        name,
    ))
}

/// Loads a WAV file from disk (loader/UI thread only).
pub fn load_wav_file(path: &Path) -> Result<SampleBuffer, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("could not read '{}': {err}", path.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    load_wav_bytes(&bytes, &name)
}

/// Decodes MP3, FLAC, Ogg Vorbis, AIFF and WAV files with Symphonia (loader/UI thread only).
fn decode_with_symphonia(path: &Path, name: &str) -> Result<SampleBuffer, String> {
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;

    let file = std::fs::File::open(path)
        .map_err(|err| format!("could not read '{}': {err}", path.display()))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(&extension.to_ascii_lowercase());
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| format!("could not decode '{}': {err}", path.display()))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| format!("no audio track in '{}'", path.display()))?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .cloned()
        .ok_or_else(|| format!("unsupported audio codec in '{}'", path.display()))?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|err| format!("unsupported audio codec in '{}': {err}", path.display()))?;
    let mut left: Vec<f32> = Vec::new();
    let mut right: Vec<f32> = Vec::new();
    let mut interleaved: Vec<f32> = Vec::new();
    let mut sample_rate = 0u32;
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(err) => return Err(format!("could not decode '{}': {err}", path.display())),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::ResetRequired) => continue,
            Err(err) => return Err(format!("could not decode '{}': {err}", path.display())),
        };
        let spec = decoded.spec();
        let channels = spec.channels().count();
        if channels == 0 {
            continue;
        }
        sample_rate = spec.rate();
        interleaved.resize(decoded.samples_interleaved(), 0.0);
        decoded.copy_to_slice_interleaved(&mut interleaved);
        let frames = interleaved.len() / channels;
        for frame in 0..frames {
            if left.len() >= MAX_SAMPLE_FRAMES {
                break;
            }
            let base = frame * channels;
            let l = interleaved[base];
            let r = if channels >= 2 { interleaved[base + 1] } else { l };
            left.push(l);
            right.push(r);
        }
        if left.len() >= MAX_SAMPLE_FRAMES {
            break;
        }
    }
    if left.is_empty() {
        return Err(format!("no decodable audio frames in '{}'", path.display()));
    }
    Ok(SampleBuffer::from_stereo(
        left,
        right,
        f64::from(sample_rate.max(1)),
        name,
    ))
}

/// Loads a sample file by path; supports WAV, MP3, FLAC, Ogg Vorbis and AIFF (case-insensitive
/// extension).
pub fn load_sample_file(path: &Path) -> Result<SampleBuffer, String> {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "wav" | "wave" => load_wav_file(path),
        "mp3" | "flac" | "ogg" | "oga" | "aiff" | "aif" | "aifc" => {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            decode_with_symphonia(path, &name)
        }
        other => Err(format!(
            "unsupported sample format '.{other}' (supported: WAV, MP3, FLAC, OGG, AIFF)"
        )),
    }
}

/// Encodes stereo channels as a 16-bit PCM RIFF WAVE file.
pub fn encode_wav_16(left: &[f32], right: &[f32], sample_rate: u32) -> Vec<u8> {
    let frames = left.len().min(right.len());
    let data_len = frames * 4;
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for frame in 0..frames {
        for value in [left[frame], right[frame]] {
            let sample = if value.is_finite() {
                (value.clamp(-1.0, 1.0) * 32_767.0).round() as i16
            } else {
                0
            };
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    out
}

/// Writes a 16-bit PCM WAV file (UI/loader thread only).
pub fn write_wav_file(path: &Path, sample: &SampleBuffer) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("could not create '{}': {err}", parent.display()))?;
        }
    }
    let bytes = encode_wav_16(
        sample.left(),
        sample.right(),
        sample.sample_rate().round().max(1.0) as u32,
    );
    std::fs::write(path, bytes)
        .map_err(|err| format!("could not write '{}': {err}", path.display()))
}

/// Lock-free stereo recording buffer shared between the audio thread (writer) and the UI thread
/// (reader). Capacity is fixed at creation so the audio thread never allocates or locks.
pub struct RecorderBuffer {
    capacity_frames: usize,
    samples: Vec<AtomicU32>,
    write_index: AtomicUsize,
    sample_rate: f64,
}

impl RecorderBuffer {
    /// Allocates a recorder able to hold up to [`MAX_RECORD_SECONDS`] of stereo audio.
    pub fn new(sample_rate: f64) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate >= 1_000.0 {
            sample_rate.clamp(1_000.0, 384_000.0)
        } else {
            48_000.0
        };
        let capacity_frames = ((sample_rate as f32 * MAX_RECORD_SECONDS).ceil() as usize).max(1);
        let mut samples = Vec::with_capacity(capacity_frames * 2);
        samples.resize_with(capacity_frames * 2, || AtomicU32::new(0));
        Self {
            capacity_frames,
            samples,
            write_index: AtomicUsize::new(0),
            sample_rate,
        }
    }

    /// Clears the recorder (UI thread; call while not recording). Only the write index is
    /// reset: every visible frame (below `frames_written()`) is overwritten before the index is
    /// advanced, so zeroing the storage is unnecessary and would race with an in-flight
    /// `push_block` on the audio thread.
    pub fn reset(&self) {
        self.write_index.store(0, Ordering::Release);
    }

    /// Number of frames recorded since the last reset.
    pub fn frames_written(&self) -> usize {
        self.write_index
            .load(Ordering::Acquire)
            .min(self.capacity_frames)
    }

    pub fn capacity_frames(&self) -> usize {
        self.capacity_frames
    }

    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Audio thread: appends one block of incoming audio. Missing channels are treated as
    /// silence; frames beyond the fixed capacity are dropped.
    pub fn push_block(&self, left: Option<&[f32]>, right: Option<&[f32]>, num_frames: usize) {
        let start = self.write_index.load(Ordering::Acquire);
        let count = num_frames.min(self.capacity_frames.saturating_sub(start));
        for frame in 0..count {
            let l = left.and_then(|data| data.get(frame)).copied().unwrap_or(0.0);
            let r = right
                .and_then(|data| data.get(frame))
                .copied()
                .unwrap_or(l);
            let slot = start + frame;
            if slot >= self.capacity_frames {
                break;
            }
            self.samples[slot * 2].store(l.to_bits(), Ordering::Relaxed);
            self.samples[slot * 2 + 1].store(r.to_bits(), Ordering::Relaxed);
        }
        let end = start.saturating_add(count).min(self.capacity_frames);
        // Compare-and-exchange: if reset() put the index back to 0 while this block was being
        // written, the exchange fails and the in-flight block does not resurrect the old index
        // (its samples are overwritten by the new take before becoming visible).
        let _ = self
            .write_index
            .compare_exchange(start, end, Ordering::Release, Ordering::Relaxed);
    }

    /// UI thread: copies the recorded frames into an immutable [`SampleBuffer`].
    pub fn snapshot(&self, name: &str) -> SampleBuffer {
        let frames = self.frames_written();
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        for frame in 0..frames {
            let l = f32::from_bits(self.samples[frame * 2].load(Ordering::Relaxed));
            let r = f32::from_bits(self.samples[frame * 2 + 1].load(Ordering::Relaxed));
            left.push(l);
            right.push(r);
        }
        SampleBuffer::from_stereo(left, right, self.sample_rate, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trip_preserves_audio_and_sample_rate() {
        let left: Vec<f32> = (0..64)
            .map(|index| (index as f32 * 0.17).sin() * 0.8)
            .collect();
        let right: Vec<f32> = left.iter().map(|value| -value * 0.5).collect();
        let bytes = encode_wav_16(&left, &right, 44_100);
        let decoded = load_wav_bytes(&bytes, "roundtrip.wav").expect("decode");
        assert_eq!(decoded.frames(), 64);
        assert!((decoded.sample_rate() - 44_100.0).abs() < 0.01);
        assert_eq!(decoded.source_name(), "roundtrip.wav");
        for index in 0..64 {
            assert!((decoded.left()[index] - left[index]).abs() < 0.001);
            assert!((decoded.right()[index] - right[index]).abs() < 0.001);
        }
    }

    #[test]
    fn mono_float_and_24_bit_wavs_decode_to_stereo() {
        // 32-bit float mono WAV.
        let mut float = Vec::new();
        float.extend_from_slice(b"RIFF");
        float.extend_from_slice(&0u32.to_le_bytes());
        float.extend_from_slice(b"WAVEfmt ");
        float.extend_from_slice(&16u32.to_le_bytes());
        float.extend_from_slice(&3u16.to_le_bytes());
        float.extend_from_slice(&1u16.to_le_bytes());
        float.extend_from_slice(&48_000u32.to_le_bytes());
        float.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        float.extend_from_slice(&4u16.to_le_bytes());
        float.extend_from_slice(&32u16.to_le_bytes());
        float.extend_from_slice(b"data");
        float.extend_from_slice(&12u32.to_le_bytes());
        for value in [0.25f32, -0.5, 1.0] {
            float.extend_from_slice(&value.to_le_bytes());
        }
        let decoded = load_wav_bytes(&float, "mono.wav").expect("float wav");
        assert_eq!(decoded.frames(), 3);
        assert_eq!(decoded.left(), &[0.25, -0.5, 1.0]);
        assert_eq!(decoded.right(), &[0.25, -0.5, 1.0]);

        // 24-bit PCM stereo WAV.
        let mut pcm = Vec::new();
        pcm.extend_from_slice(b"RIFF");
        pcm.extend_from_slice(&0u32.to_le_bytes());
        pcm.extend_from_slice(b"WAVEfmt ");
        pcm.extend_from_slice(&16u32.to_le_bytes());
        pcm.extend_from_slice(&1u16.to_le_bytes());
        pcm.extend_from_slice(&2u16.to_le_bytes());
        pcm.extend_from_slice(&44_100u32.to_le_bytes());
        pcm.extend_from_slice(&(44_100u32 * 6).to_le_bytes());
        pcm.extend_from_slice(&6u16.to_le_bytes());
        pcm.extend_from_slice(&24u16.to_le_bytes());
        pcm.extend_from_slice(b"data");
        pcm.extend_from_slice(&12u32.to_le_bytes());
        // +0.5 full-scale = 0x400000; -0.5 = 0xC00000.
        pcm.extend_from_slice(&[0x00, 0x00, 0x40, 0x00, 0x00, 0xC0]);
        pcm.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x00, 0xE0]);
        let decoded = load_wav_bytes(&pcm, "pcm24.wav").expect("24-bit wav");
        assert_eq!(decoded.frames(), 2);
        assert!((decoded.left()[0] - 0.5).abs() < 1e-5);
        assert!((decoded.right()[0] + 0.5).abs() < 1e-5);
        assert!((decoded.left()[1] - 0.25).abs() < 1e-5);
        assert!((decoded.right()[1] + 0.25).abs() < 1e-5);
    }

    #[test]
    fn mp3_flac_ogg_and_aiff_files_decode_like_wav() {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("sample-formats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let fixtures: [(&str, &[u8]); 4] = [
            ("tone.mp3", include_bytes!("../tests/fixtures/tone.mp3")),
            ("tone.flac", include_bytes!("../tests/fixtures/tone.flac")),
            ("tone.ogg", include_bytes!("../tests/fixtures/tone.ogg")),
            ("tone.aiff", include_bytes!("../tests/fixtures/tone.aiff")),
        ];
        for (file_name, bytes) in fixtures {
            let path = dir.join(file_name);
            std::fs::write(&path, bytes).expect("write fixture");
            let sample = load_sample_file(&path)
                .unwrap_or_else(|err| panic!("{file_name} should decode: {err}"));
            assert_eq!(
                sample.source_name(),
                file_name,
                "{file_name}: source name should be the file name"
            );
            assert!(
                (sample.sample_rate() - 44_100.0).abs() < 1.0,
                "{file_name}: sample rate {}",
                sample.sample_rate()
            );
            assert!(
                sample.frames() >= 4_000,
                "{file_name}: expected about 0.25 s, got {} frames",
                sample.frames()
            );
            let peak = sample
                .left()
                .iter()
                .chain(sample.right().iter())
                .fold(0.0f32, |peak, value| peak.max(value.abs()));
            assert!(peak > 0.2, "{file_name}: decoded audio should not be silent ({peak})");
            assert!(
                sample.left().iter().zip(sample.right().iter()).any(|(l, r)| (l - r).abs() > 1e-4),
                "{file_name}: stereo channels should be preserved"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_wav_and_unsupported_format_are_rejected() {
        assert!(load_wav_bytes(b"not a wav", "bad.wav").is_err());
        let path = std::env::temp_dir().join("together-sample-test.mp3");
        assert!(load_sample_file(&path).is_err());
    }

    #[test]
    fn recorder_buffer_accumulates_blocks_without_locks() {
        let recorder = RecorderBuffer::new(1_000.0);
        assert_eq!(recorder.capacity_frames(), 12_000);
        recorder.push_block(Some(&[0.1, 0.2, 0.3]), Some(&[-0.1, -0.2, -0.3]), 3);
        recorder.push_block(Some(&[0.4]), None, 1);
        assert_eq!(recorder.frames_written(), 4);
        let snapshot = recorder.snapshot("take.wav");
        assert_eq!(snapshot.frames(), 4);
        assert!((snapshot.left()[0] - 0.1).abs() < 1e-6);
        assert!((snapshot.left()[2] - 0.3).abs() < 1e-6);
        assert!((snapshot.right()[1] + 0.2).abs() < 1e-6);
        // A missing right channel mirrors the left one.
        assert!((snapshot.right()[3] - 0.4).abs() < 1e-6);
        recorder.reset();
        assert_eq!(recorder.frames_written(), 0);
    }

    #[test]
    fn recorder_reset_during_audio_push_never_resurrects_old_index() {
        let recorder = std::sync::Arc::new(RecorderBuffer::new(48_000.0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let recorder = std::sync::Arc::clone(&recorder);
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let block = [0.25f32; 64];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    recorder.push_block(Some(&block), Some(&block), 64);
                }
            })
        };
        for _ in 0..2000 {
            recorder.reset();
            let _ = recorder.frames_written();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().expect("writer thread");
        // A final reset after the audio thread stopped must leave an empty take.
        recorder.reset();
        assert_eq!(recorder.frames_written(), 0);
        recorder.push_block(Some(&[0.5, 0.5]), Some(&[0.5, 0.5]), 2);
        assert_eq!(recorder.frames_written(), 2);
    }

    #[test]
    fn sample_linear_and_wrapped_interpolation() {
        let sample = SampleBuffer::from_stereo(vec![0.0, 1.0, 0.0, -1.0], vec![0.0; 4], 48_000.0, "s");
        assert!((sample.sample_linear(0, 0.5) - 0.5).abs() < 1e-6);
        assert!((sample.sample_linear(0, 2.5) + 0.5).abs() < 1e-6);
        assert!((sample.sample_wrapped(0, 3.5) + 0.5).abs() < 1e-6);
        assert!((sample.sample_wrapped(0, -0.5) + 0.5).abs() < 1e-6);
        assert!((sample.sample_linear(0, 99.0) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn region_wrapped_read_wraps_inside_the_region_only() {
        let sample = SampleBuffer::from_stereo(
            vec![0.0, 0.0, 1.0, 0.0, 0.0],
            vec![0.0; 5],
            48_000.0,
            "region",
        );
        // Region [2, 4): frames 2 (=1.0) and 3 (=0.0).
        assert!((sample.sample_region_wrapped(0, 2, 2, 0.0) - 1.0).abs() < 1e-6);
        assert!((sample.sample_region_wrapped(0, 2, 2, 1.0) - 0.0).abs() < 1e-6);
        // 1.5 is halfway between the last region frame and the wrapped first region frame.
        assert!((sample.sample_region_wrapped(0, 2, 2, 1.5) - 0.5).abs() < 1e-6);
        // Position 2 wraps to the region start (not to full-sample frame 0).
        assert!((sample.sample_region_wrapped(0, 2, 2, 2.0) - 1.0).abs() < 1e-6);
        // Negative positions wrap inside the region as well.
        assert!((sample.sample_region_wrapped(0, 2, 2, -0.5) - 0.5).abs() < 1e-6);
    }
}
