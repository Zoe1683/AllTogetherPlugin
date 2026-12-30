//! Patch preset storage and file import/export.
//!
//! A preset is a JSON file using the same versioned [`SavedPatch`] format as project persistence
//! (title, nodes, plugin state blobs in base64, mixer settings, connections and generic host
//! parameter values). Presets live in `%APPDATA%\AllTogetherPlugin\presets` and can also be exported
//! to / imported from any file chosen with a native file dialog.
//!
//! All functions here only touch the filesystem on non-audio threads.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use host_core::tr_fmt;

use crate::patch::SavedPatch;

/// Extension of preset files.
pub const PRESET_EXTENSION: &str = "json";

/// Directory containing the user's saved presets (`%APPDATA%\AllTogetherPlugin\presets`).
pub fn presets_dir() -> PathBuf {
    plugin_scan::appdata_dir().join("presets")
}

/// Path of the standalone executable's automatic session file
/// (`%APPDATA%\AllTogetherPlugin\standalone-autosave.json`). Kept outside the presets folder so it
/// does not show up in the preset browser.
pub fn standalone_autosave_path() -> PathBuf {
    presets_dir()
        .parent()
        .map(|base| base.join("standalone-autosave.json"))
        .unwrap_or_else(|| PathBuf::from("standalone-autosave.json"))
}

/// Turns a user-entered preset name into a safe Windows file name (without extension).
pub fn sanitize_preset_name(name: &str) -> String {
    let mut cleaned = String::new();
    for ch in name.trim().chars().take(80) {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let mut cleaned = cleaned.trim().trim_end_matches([' ', '.']).to_string();
    if cleaned.is_empty() {
        cleaned = "Preset".to_string();
    }
    // Windows reserved device names cannot be used as file stems. The name is reserved even
    // when followed by an extension (e.g. "CON.foo.json"), so check the part before the first dot
    // and suffix that part with an underscore.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem_len = cleaned.split('.').next().map_or(0, str::len);
    if RESERVED
        .iter()
        .any(|reserved| cleaned[..stem_len].eq_ignore_ascii_case(reserved))
    {
        cleaned.insert(stem_len, '_');
    }
    cleaned
}

/// Ensures a path chosen in a save dialog ends with `.json` (unless it already has an extension).
pub fn ensure_preset_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_none() {
        path.with_extension(PRESET_EXTENSION)
    } else {
        path
    }
}

/// Path of the preset named `name` inside `dir`.
pub fn preset_path_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.{PRESET_EXTENSION}", sanitize_preset_name(name)))
}

/// Metadata of one preset file for the preset browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetEntry {
    /// File stem (the preset name).
    pub name: String,
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
    pub size: u64,
}

/// Lists the preset files in `dir`, sorted by name (case-insensitive). Missing directory → empty.
pub fn list_presets_in(dir: &Path) -> Vec<PresetEntry> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<PresetEntry> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(PRESET_EXTENSION));
        if !is_json {
            continue;
        }
        let Some(stem) = path.file_stem() else {
            continue;
        };
        let name = stem.to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let metadata = entry.metadata().ok();
        let modified = metadata.as_ref().and_then(|meta| meta.modified().ok());
        let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
        entries.push(PresetEntry {
            name,
            path,
            modified,
            size,
        });
    }
    entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.name.clone()));
    entries
}

/// Lists presets in the default presets directory.
pub fn list_presets() -> Vec<PresetEntry> {
    list_presets_in(&presets_dir())
}

/// Writes `patch` as a JSON preset file (creating parent directories as needed).
pub fn write_preset_file(path: &Path, patch: &SavedPatch) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            tr_fmt!(
                "could not create folder '{}': {err}", "création du dossier '{}' impossible : {err}",
                parent.display()
            )
        })?;
    }
    let json = serde_json::to_string_pretty(patch)
        .map_err(|err| tr_fmt!("could not serialize preset: {err}", "sérialisation du preset impossible : {err}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "preset".to_string());
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_path = path.with_file_name(format!(
        "{file_name}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::write(&temp_path, json).map_err(|err| {
        tr_fmt!(
            "could not write '{}': {err}",
            "écriture de '{}' impossible : {err}",
            temp_path.display()
        )
    })?;
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(tr_fmt!(
            "could not write '{}': {err}",
            "écriture de '{}' impossible : {err}",
            path.display()
        ));
    }
    Ok(())
}

/// Reads and parses a preset file.
pub fn read_preset_file(path: &Path) -> Result<SavedPatch, String> {
    let bytes =
        fs::read(path).map_err(|err| tr_fmt!("could not read '{}': {err}", "lecture de '{}' impossible : {err}", path.display()))?;
    serde_json::from_slice::<SavedPatch>(&bytes)
        .map_err(|err| tr_fmt!("invalid preset file '{}': {err}", "fichier preset invalide '{}' : {err}", path.display()))
}

/// Deletes a preset file.
pub fn delete_preset_file(path: &Path) -> Result<(), String> {
    fs::remove_file(path)
        .map_err(|err| tr_fmt!("could not delete '{}': {err}", "suppression de '{}' impossible : {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::PATCH_FORMAT_VERSION;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn preset_names_are_sanitized_for_windows_files() {
        assert_eq!(sanitize_preset_name("  Mon super preset  "), "Mon super preset");
        assert_eq!(sanitize_preset_name("a/b\\c:d*e?f\"g<h>i|j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_preset_name("..."), "Preset");
        assert_eq!(sanitize_preset_name("   "), "Preset");
        assert_eq!(sanitize_preset_name("con"), "con_");
        assert_eq!(sanitize_preset_name("LPT1"), "LPT1_");
        assert_eq!(sanitize_preset_name("CON.foo"), "CON_.foo");
        let long = "a".repeat(120);
        assert_eq!(sanitize_preset_name(&long).chars().count(), 80);
        assert_eq!(ensure_preset_extension(PathBuf::from("a")), PathBuf::from("a.json"));
        assert_eq!(
            ensure_preset_extension(PathBuf::from("a.preset")),
            PathBuf::from("a.preset")
        );
    }

    #[test]
    fn presets_round_trip_through_files_and_list_ignores_other_files() {
        let dir = temp_dir("presets");
        let mut patch = SavedPatch {
            version: PATCH_FORMAT_VERSION,
            title: "Mon preset".to_string(),
            nodes: Vec::new(),
            connections: Vec::new(),
            host_params_touched: 0b11,
            host_params_values: vec![0.25, 0.75],
            macros: Vec::new(),
            macro_assignments: Vec::new(),
            next_macro_id: 0,
            next_macro_assignment_id: 0,
        };
        let path = preset_path_in(&dir, "Mon preset");
        assert_eq!(path.file_name().unwrap(), "Mon preset.json");
        write_preset_file(&path, &patch).expect("write preset");
        // Second preset to check sorting.
        patch.title = "Autre".to_string();
        write_preset_file(&preset_path_in(&dir, "Autre"), &patch).expect("write second preset");
        fs::write(dir.join("notes.txt"), "pas un preset").expect("write ignored file");

        let entries = list_presets_in(&dir);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["Autre", "Mon preset"]);
        let loaded = read_preset_file(&path).expect("read preset");
        assert_eq!(loaded.title, "Mon preset");
        assert_eq!(loaded.version, PATCH_FORMAT_VERSION);
        assert_eq!(loaded.host_params_touched, 0b11);
        assert_eq!(loaded.host_params_values, vec![0.25, 0.75]);

        // Invalid JSON reports a readable error; deleting removes the file.
        fs::write(dir.join("bad.json"), "{not json").expect("write bad preset");
        assert!(read_preset_file(&dir.join("bad.json")).is_err());
        delete_preset_file(&path).expect("delete preset");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_a_missing_directory_returns_empty() {
        let dir = temp_dir("missing").join("nested-absent");
        assert!(list_presets_in(&dir).is_empty());
    }

    #[test]
    fn standalone_autosave_is_kept_outside_the_presets_folder() {
        let path = standalone_autosave_path();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("standalone-autosave.json")
        );
        assert_eq!(path.parent(), presets_dir().parent());
        assert_ne!(path.parent(), Some(presets_dir().as_path()));
    }
}
