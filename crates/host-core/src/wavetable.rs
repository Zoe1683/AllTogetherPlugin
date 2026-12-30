//! Wavetable loading (`.wt` vawt and `.wav` RIFF), sampling and catalog scanning.
//!
//! Wavetable files are only read on loader/UI threads (module creation, catalog scan, 3D
//! preview). The audio thread only reads immutable [`Wavetable`] buffers owned by the module
//! processor and never allocates or locks.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Relative key of the default built-in wavetable (`Basic/Sine.wt` in `assets/wavetables`).
pub const DEFAULT_WAVETABLE_KEY: &str = "Basic/Sine.wt";
/// Maximum wave length accepted from a wavetable file.
pub const WAVETABLE_MAX_WAVE_SIZE: usize = 4096;
/// Maximum number of frames accepted from a wavetable file.
pub const WAVETABLE_MAX_WAVE_COUNT: usize = 512;

/// Immutable wavetable frames normalized to roughly `-1..=1`.
#[derive(Debug, Clone, PartialEq)]
pub struct Wavetable {
    frames: Vec<f32>,
    wave_size: usize,
    wave_count: usize,
}

impl Wavetable {
    /// Creates a wavetable from `wave_count` contiguous frames of `wave_size` samples.
    pub fn from_frames(frames: Vec<f32>, wave_size: usize, wave_count: usize) -> Option<Self> {
        if !(2..=WAVETABLE_MAX_WAVE_SIZE).contains(&wave_size)
            || !wave_size.is_power_of_two()
            || !(1..=WAVETABLE_MAX_WAVE_COUNT).contains(&wave_count)
            || frames.len() != wave_size.checked_mul(wave_count)?
        {
            return None;
        }
        let mut frames = frames;
        let mut peak = 0.0f32;
        for sample in &mut frames {
            if !sample.is_finite() {
                *sample = 0.0;
            }
            peak = peak.max(sample.abs());
        }
        if peak > 1e-6 {
            let scale = 1.0 / peak;
            for sample in &mut frames {
                *sample *= scale;
            }
        }
        Some(Self {
            frames,
            wave_size,
            wave_count,
        })
    }

    /// A single-frame sine fallback used when a wavetable file cannot be read.
    pub fn fallback_sine() -> Self {
        let wave_size = 2048usize;
        let frames = (0..wave_size)
            .map(|index| {
                (std::f32::consts::TAU * index as f32 / wave_size as f32).sin()
            })
            .collect();
        Self {
            frames,
            wave_size,
            wave_count: 1,
        }
    }

    pub fn wave_size(&self) -> usize {
        self.wave_size
    }

    pub fn wave_count(&self) -> usize {
        self.wave_count
    }

    /// Samples of one frame (`0..wave_count`).
    pub fn frame(&self, index: usize) -> &[f32] {
        let index = index.min(self.wave_count.saturating_sub(1));
        let start = index * self.wave_size;
        &self.frames[start..start + self.wave_size]
    }

    /// Linearly interpolates the wavetable at `phase` (`0..=1`) and frame `position` (`0..=1`).
    pub fn sample(&self, phase: f32, position: f32) -> f32 {
        if self.wave_size < 2 || self.wave_count == 0 {
            return 0.0;
        }
        let phase = if phase.is_finite() {
            phase - phase.floor()
        } else {
            0.0
        };
        let position = if position.is_finite() {
            position.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let frame_pos = position * (self.wave_count.saturating_sub(1)) as f32;
        let frame0 = (frame_pos.floor() as usize).min(self.wave_count - 1);
        let frame1 = (frame0 + 1).min(self.wave_count - 1);
        let frame_mix = frame_pos - frame0 as f32;
        let sample_pos = phase * self.wave_size as f32;
        let index0 = (sample_pos.floor() as usize) % self.wave_size;
        let index1 = (index0 + 1) % self.wave_size;
        let sample_mix = sample_pos - sample_pos.floor();
        let read = |frame: usize| -> f32 {
            let base = frame * self.wave_size;
            let a = self.frames[base + index0];
            let b = self.frames[base + index1];
            a + (b - a) * sample_mix
        };
        let a = read(frame0);
        let b = read(frame1);
        a + (b - a) * frame_mix
    }
}

/// Loads a `.wt` or `.wav` wavetable from disk (never called from the audio thread).
pub fn load_wavetable(path: &Path) -> Result<Wavetable, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("could not read '{}': {err}", path.display()))?;
    load_wavetable_bytes(&bytes)
}

/// Parses a wavetable from raw file bytes (`.wt` `vawt` or `.wav` RIFF).
pub fn load_wavetable_bytes(bytes: &[u8]) -> Result<Wavetable, String> {
    if bytes.len() >= 4 && &bytes[..4] == b"vawt" {
        parse_wt(bytes)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        parse_wav(bytes)
    } else {
        Err("unsupported wavetable format (expected .wt vawt or .wav RIFF)".to_string())
    }
}

fn parse_wt(bytes: &[u8]) -> Result<Wavetable, String> {
    if bytes.len() < 12 {
        return Err("truncated .wt header".to_string());
    }
    let wave_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let wave_count = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
    let flags = u16::from_le_bytes([bytes[10], bytes[11]]);
    if !(2..=WAVETABLE_MAX_WAVE_SIZE).contains(&wave_size)
        || !wave_size.is_power_of_two()
        || !(1..=WAVETABLE_MAX_WAVE_COUNT).contains(&wave_count)
    {
        return Err("invalid .wt wave size or frame count".to_string());
    }
    let int16 = flags & 0x0004 != 0;
    let full_range = flags & 0x0008 != 0;
    let sample_count = wave_size * wave_count;
    let bytes_needed = if int16 { sample_count * 2 } else { sample_count * 4 };
    if bytes.len() < 12 + bytes_needed {
        return Err("truncated .wt wave data".to_string());
    }
    let data = &bytes[12..12 + bytes_needed];
    let mut frames = Vec::with_capacity(sample_count);
    if int16 {
        let scale = if full_range { 32768.0f32 } else { 16384.0f32 };
        let (chunks, _) = data.as_chunks::<2>();
        for chunk in chunks {
            let value = i16::from_le_bytes(*chunk) as f32 / scale;
            frames.push(value);
        }
    } else {
        let (chunks, _) = data.as_chunks::<4>();
        for chunk in chunks {
            let value = f32::from_le_bytes(*chunk);
            frames.push(value);
        }
    }
    Wavetable::from_frames(frames, wave_size, wave_count)
        .ok_or_else(|| "invalid .wt wavetable dimensions".to_string())
}

/// Converts an IEEE-754 binary16 (half-float) bit pattern to `f32`.
fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = u32::from((bits >> 10) & 0x1F);
    let mantissa = u32::from(bits & 0x03FF);
    match exponent {
        0 if mantissa == 0 => f32::from_bits(sign),
        0 => {
            // Subnormal half: normalize into a normal f32.
            let mut mantissa = mantissa;
            let mut exponent = -14i32;
            while mantissa & 0x0400 == 0 {
                mantissa <<= 1;
                exponent -= 1;
            }
            mantissa &= 0x03FF;
            let exponent_bits = ((exponent + 127) as u32) << 23;
            f32::from_bits(sign | exponent_bits | (mantissa << 13))
        }
        0x1F => {
            // Infinity or NaN.
            let mantissa_bits = if mantissa == 0 { 0 } else { 0x0040_0000 };
            f32::from_bits(sign | 0x7F80_0000 | mantissa_bits)
        }
        _ => {
            let exponent_bits = (exponent + 127 - 15) << 23;
            f32::from_bits(sign | exponent_bits | (mantissa << 13))
        }
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_wav(bytes: &[u8]) -> Result<Wavetable, String> {
    let mut offset = 12usize;
    let mut format_tag = 0u16;
    let mut channels = 1usize;
    let mut bits = 0u16;
    let mut data: Option<&[u8]> = None;
    let mut loop_size: Option<usize> = None;
    let mut srge_size: Option<usize> = None;
    let mut clm_size: Option<usize> = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = read_u32(bytes, offset + 4).unwrap_or(0) as usize;
        let body_start = offset + 8;
        let body_end = body_start.saturating_add(size).min(bytes.len());
        let body = &bytes[body_start..body_end];
        match id {
            b"fmt " if body.len() >= 16 => {
                format_tag = read_u16(body, 0).unwrap_or(0);
                channels = u16::from_le_bytes([body[2], body[3]]) as usize;
                bits = read_u16(body, 14).unwrap_or(0);
                if format_tag == 0xFFFE && body.len() >= 26 {
                    format_tag = read_u16(body, 24).unwrap_or(format_tag);
                }
            }
            b"data" => data = Some(body),
            b"smpl" if body.len() >= 48 => {
                let start = read_u32(body, 44).unwrap_or(0) as usize;
                let end = read_u32(body, 48).unwrap_or(0) as usize;
                if end >= start {
                    let length = end - start + 1;
                    if (2..=WAVETABLE_MAX_WAVE_SIZE).contains(&length)
                        && length.is_power_of_two()
                    {
                        loop_size = Some(length);
                    }
                }
            }
            b"srge" if body.len() >= 8 => {
                let value = read_u32(body, 4).unwrap_or(0) as usize;
                if (2..=WAVETABLE_MAX_WAVE_SIZE).contains(&value) && value.is_power_of_two() {
                    srge_size = Some(value);
                }
            }
            b"clm " => {
                let text = String::from_utf8_lossy(body);
                if let Some(pos) = text.find("<!>") {
                    let digits: String = text[pos + 3..]
                        .chars()
                        .take_while(|ch| ch.is_ascii_digit())
                        .collect();
                    if let Ok(value) = digits.parse::<usize>() {
                        if (2..=WAVETABLE_MAX_WAVE_SIZE).contains(&value)
                            && value.is_power_of_two()
                        {
                            clm_size = Some(value);
                        }
                    }
                }
            }
            _ => {}
        }
        offset = body_start.saturating_add(size + (size & 1));
    }
    let data = data.ok_or_else(|| "WAV file has no data chunk".to_string())?;
    if channels == 0 || channels > 32 {
        return Err("unsupported WAV channel count".to_string());
    }
    let bytes_per_sample = match (format_tag, bits) {
        (1, 16) | (3, 16) => 2usize,
        (1, 24) => 3,
        (1, 32) | (3, 32) => 4,
        (3, 64) => 8,
        _ => return Err(format!("unsupported WAV format ({format_tag}, {bits} bits)")),
    };
    let frame_bytes = bytes_per_sample * channels;
    if frame_bytes == 0 {
        return Err("invalid WAV frame size".to_string());
    }
    let sample_frames = data.len() / frame_bytes;
    if sample_frames < 2 {
        return Err("WAV data too short".to_string());
    }
    let mut samples = Vec::with_capacity(sample_frames);
    for frame in 0..sample_frames {
        let start = frame * frame_bytes;
        let chunk = &data[start..start + bytes_per_sample];
        let value = match (format_tag, bits) {
            (1, 16) => i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0,
            (1, 24) => {
                let raw = i32::from_le_bytes([0, chunk[0], chunk[1], chunk[2]]) >> 8;
                raw as f32 / 8_388_608.0
            }
            (1, 32) => i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f32
                / 2_147_483_648.0,
            (3, 16) => half_to_f32(u16::from_le_bytes([chunk[0], chunk[1]])),
            (3, 32) => f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
            (3, 64) => {
                let value = f64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6],
                    chunk[7],
                ]);
                value as f32
            }
            _ => 0.0,
        };
        samples.push(value);
    }
    let total = samples.len();
    let wave_size = loop_size
        .or(srge_size)
        .or(clm_size)
        .unwrap_or_else(|| infer_wavetable_frame_size(total));
    if !(2..=WAVETABLE_MAX_WAVE_SIZE).contains(&wave_size)
        || !wave_size.is_power_of_two()
        || total < wave_size
    {
        return Err("could not determine WAV wavetable frame size".to_string());
    }
    let wave_count = (total / wave_size).min(WAVETABLE_MAX_WAVE_COUNT);
    if wave_count == 0 {
        return Err("WAV wavetable has no complete frame".to_string());
    }
    samples.truncate(wave_size * wave_count);
    Wavetable::from_frames(samples, wave_size, wave_count)
        .ok_or_else(|| "invalid WAV wavetable dimensions".to_string())
}

fn infer_wavetable_frame_size(total_samples: usize) -> usize {
    for size in [2048usize, 1024, 512, 256, 128, 64, 32] {
        if total_samples >= size && total_samples.is_multiple_of(size) {
            let count = total_samples / size;
            if (1..=WAVETABLE_MAX_WAVE_COUNT).contains(&count) {
                return size;
            }
        }
    }
    let mut size = 2usize;
    while size * 2 <= total_samples && size * 2 <= WAVETABLE_MAX_WAVE_SIZE {
        size *= 2;
    }
    size
}

static BUILTIN_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

/// Registers the built-in wavetable root discovered by the host plugin (next to its module).
pub fn set_builtin_wavetable_dir(dir: PathBuf) {
    if dir.is_dir() {
        let slot = BUILTIN_DIR.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(dir);
        }
    }
}

/// Locates the built-in `assets/wavetables` directory (environment override, registered module
/// directory, workspace candidate, executable ancestors and current directory).
pub fn builtin_wavetable_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TOGETHER_WAVETABLES_DIR").map(PathBuf::from) {
        if path.is_dir() {
            return Some(path);
        }
    }
    if let Some(slot) = BUILTIN_DIR.get() {
        if let Ok(guard) = slot.lock() {
            if let Some(path) = guard.as_ref() {
                if path.is_dir() {
                    return Some(path.clone());
                }
            }
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest.parent().and_then(Path::parent) {
        candidates.push(root.join("assets").join("wavetables"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent().map(Path::to_path_buf);
        for _ in 0..5 {
            let Some(dir) = cursor else { break };
            candidates.push(dir.join("assets").join("wavetables"));
            cursor = dir.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("assets").join("wavetables"));
    }
    candidates.into_iter().find(|path| path.is_dir())
}

/// Resolves a stored wavetable key (built-in relative path or user absolute path) to a file.
pub fn resolve_wavetable_path(key: &str) -> Option<PathBuf> {
    if key.trim().is_empty() {
        return None;
    }
    let candidate = Path::new(key);
    if candidate.is_absolute() {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let root = builtin_wavetable_dir()?;
    let relative = key.replace('\\', "/");
    let path = root.join(relative);
    path.is_file().then_some(path)
}

/// One wavetable listed in the generator selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavetableEntry {
    /// Stable persistence key: relative path for built-ins, absolute path for user files.
    pub key: String,
    /// File stem shown in the selector and on the node.
    pub name: String,
    /// Folder/group name (for example `Basic`, `Generated` or the user folder name).
    pub folder: String,
    /// Whether the file belongs to the bundled built-in library.
    pub builtin: bool,
}

fn is_wavetable_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("wt") || extension.eq_ignore_ascii_case("wav")
        })
}

fn collect_wavetable_files(
    dir: &Path,
    root: &Path,
    folder_label: &str,
    builtin: bool,
    depth: usize,
    out: &mut Vec<WavetableEntry>,
) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_wavetable_files(&path, root, folder_label, builtin, depth + 1, out);
        } else if path.is_file() && is_wavetable_file(&path) {
            let name = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Wavetable".to_string());
            let key = if builtin {
                path.strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/")
            } else {
                path.to_string_lossy().into_owned()
            };
            out.push(WavetableEntry {
                key,
                name,
                folder: folder_label.to_string(),
                builtin,
            });
        }
    }
}

/// Scans the bundled library and every user wavetable folder for `.wt` and `.wav` files.
pub fn scan_wavetables(user_folders: &[String]) -> Vec<WavetableEntry> {
    let mut entries = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    let mut seen_user_roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = builtin_wavetable_dir() {
        // A missing/unreadable built-in folder must not skip the configured user folders.
        if let Ok(dirs) = std::fs::read_dir(&root) {
            let mut folders: Vec<PathBuf> = dirs
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.is_dir())
                .collect();
            folders.sort();
            for folder in folders {
                let label = folder
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut found = Vec::new();
                collect_wavetable_files(&folder, &root, &label, true, 0, &mut found);
                for entry in found {
                    if seen_keys.insert(entry.key.clone()) {
                        entries.push(entry);
                    }
                }
            }
        }
    }
    for folder in user_folders {
        let root = PathBuf::from(folder);
        if !root.is_dir() {
            continue;
        }
        if let Ok(canonical) = std::fs::canonicalize(&root) {
            if seen_user_roots.contains(&canonical) {
                continue;
            }
            seen_user_roots.push(canonical);
        }
        let label = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| folder.clone());
        let mut found = Vec::new();
        collect_wavetable_files(&root, &root, &label, false, 0, &mut found);
        for entry in found {
            if seen_keys.insert(entry.key.clone()) {
                entries.push(entry);
            }
        }
    }
    entries.sort_by_cached_key(|entry| {
        (
            entry.folder.to_lowercase(),
            entry.name.to_lowercase(),
            entry.key.clone(),
        )
    });
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::AudioOutputBus;
    use crate::midi::MidiEvent;
    use crate::modules::{
        create_builtin_module, ModuleControl, ModuleKind, ModulePorts,
        ModuleProcessContext, ModuleState, TransportState,
    };
    use std::path::PathBuf;
    use std::sync::Arc;

    fn builtin_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("wavetables")
    }

    #[test]
    fn parses_vawt_and_wav_wavetable_formats() {
        let root = builtin_dir();
        let sine = load_wavetable(&root.join("Basic").join("Sine.wt")).expect("Sine.wt");
        assert_eq!(sine.wave_size(), 64);
        assert_eq!(sine.wave_count(), 16);
        assert!((sine.sample(0.25, 0.0) - 1.0).abs() < 0.05);

        let saw = load_wavetable(&root.join("Basic").join("Sine To Sawtooth HQ.wav"))
            .expect("Sine To Sawtooth HQ.wav");
        assert_eq!(saw.wave_size(), 2048);
        assert_eq!(saw.wave_count(), 256);

        let triangle_nes = load_wavetable(&root.join("Basic").join("Triangle NES.wav"))
            .expect("Triangle NES.wav");
        assert_eq!(triangle_nes.wave_size(), 32);
        assert_eq!(triangle_nes.wave_count(), 1);

        let atc = load_wavetable(&root.join("Generated").join("Saw ATC.wav"))
            .expect("Saw ATC.wav");
        assert_eq!(atc.wave_size(), 512);
        assert_eq!(atc.wave_count(), 6);
    }

    #[test]
    fn scans_builtin_and_user_wavetable_folders() {
        let entries = scan_wavetables(&[]);
        assert!(entries
            .iter()
            .any(|entry| entry.builtin && entry.key == "Basic/Sine.wt"));
        assert!(entries.iter().all(|entry| entry.builtin));
        assert!(entries
            .iter()
            .any(|entry| entry.folder == "Generated" && entry.name == "PWM"));

        let temp = std::env::temp_dir().join(format!(
            "together-wavetable-user-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp folder");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"vawt");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // float32 data
        for index in 0..4 {
            let value = (std::f32::consts::TAU * index as f32 / 4.0).sin();
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(temp.join("Custom.wt"), bytes).expect("write custom wavetable");
        let scanned = scan_wavetables(&[temp.to_string_lossy().into_owned()]);
        assert!(scanned
            .iter()
            .any(|entry| !entry.builtin && entry.name == "Custom"));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn wavetable_module_ports_and_non_silent_rendering() {
        assert_eq!(
            ModuleKind::Wavetable.ports(),
            ModulePorts {
                audio_inputs: &[],
                audio_outputs: &[2],
                midi_inputs: 1,
                midi_outputs: 0,
            }
        );
        let state = ModuleState::default_for(ModuleKind::Wavetable);
        assert_eq!(state.wavetable, DEFAULT_WAVETABLE_KEY);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::Wavetable, Arc::clone(&control));
        module.configure(48_000.0, 256).expect("configure");
        let params = state.params.clone();
        let note_on = MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.8,
            note_id: None,
        };
        let midi_in = vec![vec![note_on]];
        let mut left = vec![0.0f32; 256];
        let mut right = vec![0.0f32; 256];
        let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
        let mut output_buses = [AudioOutputBus {
            channels: &mut channels,
        }];
        let mut midi_out: [Vec<MidiEvent>; 0] = [];
        let mut context = ModuleProcessContext {
            transport: TransportState::default(),
            sample_rate: 48_000.0,
            num_samples: 256,
            parameters: &params,
            inputs: &[],
            outputs: &mut output_buses,
            midi_in: &midi_in,
            midi_out: &mut midi_out,
        };
        assert!(module.process(&mut context));
        assert!(left.iter().any(|sample| sample.abs() > 0.001));
        assert!(right.iter().any(|sample| sample.abs() > 0.001));

        // Note off fades the voice to silence.
        let note_off = MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.0,
            note_id: None,
        };
        let midi_off = vec![vec![note_off]];
        for _ in 0..80 {
            for slot in left.iter_mut() {
                *slot = 0.0;
            }
            for slot in right.iter_mut() {
                *slot = 0.0;
            }
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut output_buses = [AudioOutputBus {
                channels: &mut channels,
            }];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 256,
                parameters: &params,
                inputs: &[],
                outputs: &mut output_buses,
                midi_in: &midi_off,
                midi_out: &mut midi_out,
            };
            assert!(module.process(&mut context));
        }
        assert!(left.iter().all(|sample| sample.abs() < 1e-5));
        assert!(right.iter().all(|sample| sample.abs() < 1e-5));
    }

    fn count_upward_zero_crossings(pitch_normalized: f32) -> usize {
        let state = ModuleState::default_for(ModuleKind::Wavetable);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::Wavetable, Arc::clone(&control));
        module.configure(48_000.0, 256).expect("configure");
        let mut params = state.params.clone();
        params[0] = pitch_normalized;
        let note_on = MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 1.0,
            note_id: None,
        };
        let mut midi_in = vec![vec![note_on]];
        let mut midi_out: [Vec<MidiEvent>; 0] = [];
        let block = 128usize;
        let mut crossings = 0usize;
        let mut previous = 0.0f32;
        let mut rendered = 0usize;
        while rendered < 48_000 {
            let mut left = vec![0.0f32; block];
            let mut right = vec![0.0f32; block];
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut output_buses = [AudioOutputBus {
                channels: &mut channels,
            }];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: block,
                parameters: &params,
                inputs: &[],
                outputs: &mut output_buses,
                midi_in: &midi_in,
                midi_out: &mut midi_out,
            };
            assert!(module.process(&mut context));
            for (index, &sample) in left.iter().enumerate() {
                if rendered + index >= 4_800 && previous < 0.0 && sample >= 0.0 {
                    crossings += 1;
                }
                previous = sample;
            }
            rendered += block;
            midi_in = vec![Vec::new()];
        }
        crossings
    }

    #[test]
    fn wavetable_pitch_parameter_doubles_frequency_at_plus_one_octave() {
        let base = count_upward_zero_crossings(0.5); // 0 semitones
        let octave_up = count_upward_zero_crossings(0.75); // +12 semitones (range -24..+24)
        assert!(base > 300, "expected ~440 Hz, got {base} crossings in 0.9 s");
        let ratio = octave_up as f32 / base.max(1) as f32;
        assert!(
            (ratio - 2.0).abs() < 0.03,
            "expected pitch +12 to double the frequency, ratio = {ratio}"
        );
    }
}
