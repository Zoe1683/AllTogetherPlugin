//! Out-of-process VST3/CLAP plugin scanning.
//!
//! The host never loads an unknown plugin DLL itself while scanning: it enumerates plugin files in
//! the standard (and user-configured) folders, then spawns the separate `together-plugin-scan`
//! binary once per plugin with a maximum delay. A plugin that crashes or hangs only kills its own
//! scanner child process and is recorded as failed in the JSON cache; the scan continues with the
//! next plugin.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use host_core::i18n::tr;
use host_core::tr_fmt;
use host_core::{plugin_format_from_path, PluginFormat};
use serde::{Deserialize, Serialize};

/// File name of the standalone scanner binary copied next to the host plugin bundle.
#[cfg(windows)]
pub const SCANNER_EXE_NAME: &str = "together-plugin-scan.exe";
/// File name of the standalone scanner binary copied next to the host plugin bundle.
#[cfg(not(windows))]
pub const SCANNER_EXE_NAME: &str = "together-plugin-scan";

/// Version of the JSON cache format.
pub const CACHE_FORMAT_VERSION: u32 = 1;
/// Version of the JSON scan configuration format.
pub const CONFIG_FORMAT_VERSION: u32 = 1;
/// Maximum delay allowed for scanning one plugin in its child process.
///
/// Heavy modules (for example Native Instruments plugins whose binary is 100+ MB and that
/// initialize licensing services on first load) can need more than the former 20 s limit on a
/// cold cache, so the first attempt gets 60 s.
pub const DEFAULT_SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// Multiplier applied to the timeout when the first scan attempt times out. The timed-out plugin is
/// retried once in a fresh child process with this larger budget: the first attempt warms the OS
/// file cache and any vendor service the plugin starts, so the retry usually finishes quickly.
const TIMEOUT_RETRY_MULTIPLIER: u32 = 2;

/// Windows `CREATE_NO_WINDOW` process creation flag, so scanning does not flash console windows.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Category of a scanned plugin (instrument or effect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PluginCategory {
    Instrument,
    Effect,
    #[default]
    Unknown,
}

impl PluginCategory {
    /// Human-readable French label for the host UI.
    pub fn label(self) -> &'static str {
        match self {
            PluginCategory::Instrument => "Instrument",
            PluginCategory::Effect => tr("Effect", "Effet"),
            PluginCategory::Unknown => tr("Unknown", "Inconnu"),
        }
    }
}

/// Metadata extracted from one plugin class by the scanner child process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedPlugin {
    pub name: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub version: String,
    /// Human-readable format: `VST3` or `CLAP`.
    pub format: String,
    /// Path of the scanned plugin module (bundle directory for VST3, `.clap` file for CLAP).
    pub path: String,
    /// VST3 class id (hex) or CLAP plugin id (`com.vendor.plugin`).
    pub plugin_id: String,
    #[serde(default)]
    pub category: PluginCategory,
}

/// Result status of a plugin file in the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    #[default]
    Ok,
    Failed,
}

/// One entry in the JSON plugin cache (either a successfully scanned plugin class or a failure).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    /// Path of the scanned plugin module (bundle directory for VST3, `.clap` file for CLAP).
    pub path: String,
    pub format: String,
    #[serde(default)]
    pub status: ScanStatus,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub plugin_id: String,
    #[serde(default)]
    pub category: PluginCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CacheEntry {
    /// Whether this entry represents a plugin that failed to scan (crash, timeout, invalid file).
    pub fn is_failed(&self) -> bool {
        self.status == ScanStatus::Failed
    }

    /// Builds a successful entry from scanner metadata, using the discovered module path.
    pub fn from_scanned(plugin: &ScannedPlugin, discovered_path: &Path) -> Self {
        let fallback_name = discovered_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| discovered_path.display().to_string());
        let name = if plugin.name.trim().is_empty() {
            fallback_name
        } else {
            plugin.name.clone()
        };
        Self {
            path: discovered_path.to_string_lossy().into_owned(),
            format: plugin.format.clone(),
            status: ScanStatus::Ok,
            name,
            vendor: plugin.vendor.clone(),
            version: plugin.version.clone(),
            plugin_id: plugin.plugin_id.clone(),
            category: plugin.category,
            error: None,
        }
    }

    /// Builds a failed entry for a plugin module that could not be scanned.
    pub fn failed(plugin: &DiscoveredPlugin, error: impl Into<String>) -> Self {
        let name = plugin
            .path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| plugin.path.display().to_string());
        Self {
            path: plugin.path.to_string_lossy().into_owned(),
            format: plugin.format.as_str().to_string(),
            status: ScanStatus::Failed,
            name,
            vendor: String::new(),
            version: String::new(),
            plugin_id: String::new(),
            category: PluginCategory::Unknown,
            error: Some(error.into()),
        }
    }
}

/// Persistent JSON cache of scan results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCache {
    pub version: u32,
    /// Unix timestamp (seconds) of the last completed scan.
    #[serde(default)]
    pub scanned_at: Option<u64>,
    #[serde(default)]
    pub entries: Vec<CacheEntry>,
}

impl Default for PluginCache {
    fn default() -> Self {
        Self {
            version: CACHE_FORMAT_VERSION,
            scanned_at: None,
            entries: Vec::new(),
        }
    }
}

impl PluginCache {
    /// Number of successfully scanned plugin entries.
    pub fn ok_count(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.is_failed()).count()
    }

    /// Number of failed plugin entries.
    pub fn failed_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_failed()).count()
    }
}

/// User scan configuration: additional folders to scan besides the standard VST3/CLAP folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanConfig {
    pub version: u32,
    #[serde(default)]
    pub user_folders: Vec<PathBuf>,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_FORMAT_VERSION,
            user_folders: Vec::new(),
        }
    }
}

/// A plugin module discovered on disk (before spawning the scanner child).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    /// VST3 bundle directory (or direct binary) / CLAP `.clap` file.
    pub path: PathBuf,
    pub format: PluginFormat,
}

/// Internal outcome of one scan attempt, keeping timeouts distinct from other failures so the
/// caller can retry them with a larger timeout.
enum ScanAttempt {
    Success(Vec<ScannedPlugin>),
    Failed(String),
    TimedOut(Duration),
    Cancelled,
}

fn timeout_message(timeout: Duration) -> String {
    tr_fmt!(
        "timeout exceeded ({} s)",
        "délai maximal dépassé ({} s)",
        timeout.as_secs_f64()
    )
}

fn appdata_root() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|profile| PathBuf::from(profile).join("AppData").join("Roaming"))
            })
            .unwrap_or_else(std::env::temp_dir)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
            })
            .unwrap_or_else(std::env::temp_dir)
    }
}

/// Copies files and directories from `source` into `destination` without ever overwriting an
/// existing destination file (so newer settings in an already-created current folder win).
fn copy_missing_recursive(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            if target.exists() && !target.is_dir() {
                continue;
            }
            copy_missing_recursive(&entry.path(), &target)?;
        } else if file_type.is_file() && !target.exists() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Migrates a legacy `<root>/TogetherPlugin` folder into `<root>/AllTogetherPlugin`, merging
/// missing files even when the destination folder already exists (for example created by the
/// standalone settings before the first plugin-scan call). Never overwrites existing files and
/// writes a marker only after a complete copy so a partial failure retries on the next launch.
fn migrate_legacy_appdata(root: &Path) -> std::io::Result<()> {
    let current = root.join("AllTogetherPlugin");
    let legacy = root.join("TogetherPlugin");
    if !legacy.is_dir() {
        return Ok(());
    }
    if !current.exists() && fs::rename(&legacy, &current).is_ok() {
        return Ok(());
    }
    let marker = current.join(".legacy-migrated");
    if marker.exists() {
        return Ok(());
    }
    copy_missing_recursive(&legacy, &current)?;
    fs::write(marker, b"1")?;
    Ok(())
}

/// Directory containing AllTogetherPlugin's application data (`%APPDATA%\AllTogetherPlugin` on
/// Windows, `$XDG_CONFIG_HOME/AllTogetherPlugin` or `~/.config/AllTogetherPlugin` on Linux).
///
/// Older builds stored this data in `%APPDATA%\TogetherPlugin`; on first use the legacy folder is
/// migrated (renamed, or copied recursively if renaming fails) so presets, favorites, browser
/// settings and the scan cache survive the rename.
pub fn appdata_dir() -> PathBuf {
    let root = appdata_root();
    let current = root.join("AllTogetherPlugin");
    static MIGRATION: OnceLock<()> = OnceLock::new();
    MIGRATION.get_or_init(|| {
        let _ = migrate_legacy_appdata(&root);
    });
    current
}

/// Path of the plugin cache JSON file inside `base`.
pub fn cache_path_in(base: &Path) -> PathBuf {
    base.join("plugin-scan-cache.json")
}

/// Path of the scan configuration JSON file inside `base`.
pub fn config_path_in(base: &Path) -> PathBuf {
    base.join("plugin-scan-config.json")
}

/// Standard plugin folders scanned by default.
#[cfg(windows)]
pub fn standard_plugin_folders() -> Vec<PathBuf> {
    let common = std::env::var_os("CommonProgramFiles")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("ProgramFiles").map(|program_files| {
                PathBuf::from(program_files)
                    .join("Common Files")
            })
        })
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
    vec![common.join("VST3"), common.join("CLAP")]
}

/// Standard Linux plugin folders scanned by default: user and system VST3/CLAP directories.
#[cfg(not(windows))]
pub fn standard_plugin_folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        folders.push(home.join(".vst3"));
        folders.push(home.join(".clap"));
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        });
    if let Some(data_home) = data_home {
        folders.push(data_home.join("vst3"));
        folders.push(data_home.join("clap"));
    }
    folders.push(PathBuf::from("/usr/local/lib/vst3"));
    folders.push(PathBuf::from("/usr/local/lib/clap"));
    folders.push(PathBuf::from("/usr/lib/vst3"));
    folders.push(PathBuf::from("/usr/lib/clap"));
    folders.push(PathBuf::from("/usr/lib/x86_64-linux-gnu/vst3"));
    folders
}

/// Enumerates plugin modules in `folders` (recursively, ignoring non-plugin files).
///
/// VST3 bundles (`*.vst3` directories or direct `*.vst3` binaries) are not descended into; CLAP
/// files (`*.clap`) are collected as files. Results are deduplicated and sorted by path for a
/// stable scan order.
pub fn discover_plugins(folders: &[PathBuf]) -> Vec<DiscoveredPlugin> {
    let mut found = Vec::new();
    for folder in folders {
        collect_plugins_in(folder, 0, &mut found);
    }
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for plugin in found {
        let canonical = fs::canonicalize(&plugin.path).unwrap_or_else(|_| plugin.path.clone());
        // Windows filesystems are case-insensitive; Linux/macOS paths may contain distinct
        // files that differ only by case.
        let key = {
            let text = canonical.to_string_lossy();
            if cfg!(windows) {
                text.to_lowercase()
            } else {
                text.into_owned()
            }
        };
        if seen.insert(key) {
            unique.push(plugin);
        }
    }
    let mut keyed: Vec<(DiscoveredPlugin, String)> = unique
        .into_iter()
        .map(|plugin| {
            let key = plugin.path.to_string_lossy().to_lowercase();
            (plugin, key)
        })
        .collect();
    keyed.sort_by(|(left, left_key), (right, right_key)| {
        left_key
            .cmp(right_key)
            .then_with(|| left.path.cmp(&right.path))
    });
    keyed.into_iter().map(|(plugin, _)| plugin).collect()
}

fn collect_plugins_in(dir: &Path, depth: usize, out: &mut Vec<DiscoveredPlugin>) {
    if depth > 8 {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Accept symlinked plugin files/bundles, but never recurse into directory symlinks
        // (avoids symlink loops and duplicate scans).
        let (is_file, is_dir, is_symlink) = if file_type.is_symlink() {
            let Ok(target) = fs::metadata(&path) else {
                continue;
            };
            (target.is_file(), target.is_dir(), true)
        } else {
            (file_type.is_file(), file_type.is_dir(), false)
        };
        if let Some(format) = plugin_format_from_path(&path) {
            match format {
                PluginFormat::Vst3 => {
                    if is_dir || is_file {
                        out.push(DiscoveredPlugin { path, format });
                    }
                    // A VST3 bundle is scanned as a whole; never descend into Contents/.
                    continue;
                }
                PluginFormat::Clap => {
                    if is_file {
                        out.push(DiscoveredPlugin { path, format });
                    }
                    continue;
                }
            }
        }
        if is_dir && !is_symlink {
            collect_plugins_in(&path, depth + 1, out);
        }
    }
}

/// Classifies a VST3 class as an instrument or an effect from its `subCategories` string.
pub fn classify_vst3_subcategories(sub_categories: &str) -> PluginCategory {
    let is_instrument = sub_categories.split('|').any(|token| {
        matches!(
            token.trim().to_ascii_lowercase().as_str(),
            "instrument" | "synth" | "sampler" | "drum" | "drum set" | "drumset" | "piano"
        )
    });
    if is_instrument {
        PluginCategory::Instrument
    } else {
        PluginCategory::Effect
    }
}

/// Classifies a CLAP descriptor as an instrument or an effect from its feature strings.
pub fn classify_clap_features(features: &[String]) -> PluginCategory {
    let is_instrument = features.iter().any(|feature| {
        matches!(
            feature.trim().to_ascii_lowercase().as_str(),
            "instrument" | "synthesizer" | "sampler" | "drum" | "drum-machine"
        )
    });
    if is_instrument {
        PluginCategory::Instrument
    } else {
        PluginCategory::Effect
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            tr_fmt!(
                "could not create folder '{}': {err}", "création du dossier '{}' impossible : {err}",
                parent.display()
            )
        })?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|err| tr_fmt!("JSON serialization failed: {err}", "sérialisation JSON impossible : {err}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "data".to_string());
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = path.with_file_name(format!(
        "{file_name}.tmp-{}-{unique}",
        std::process::id()
    ));
    fs::write(&temp_path, json)
        .map_err(|err| tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", temp_path.display()))?;
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", path.display()));
    }
    Ok(())
}

/// Writes the plugin cache JSON file atomically (creating parent directories as needed).
pub fn save_cache(path: &Path, cache: &PluginCache) -> Result<(), String> {
    write_json_atomic(path, cache)
}

/// Reads a plugin cache file (missing file → error).
pub fn load_cache(path: &Path) -> Result<PluginCache, String> {
    let bytes =
        fs::read(path).map_err(|err| tr_fmt!("could not read '{}': {err}", "lecture de '{}' impossible : {err}", path.display()))?;
    let cache: PluginCache = serde_json::from_slice(&bytes)
        .map_err(|err| tr_fmt!("invalid plugin cache '{}': {err}", "cache de plugins invalide '{}' : {err}", path.display()))?;
    if cache.version != CACHE_FORMAT_VERSION {
        return Err(tr_fmt!(
            "plugin cache '{}': unsupported version {} (expected {CACHE_FORMAT_VERSION})", "cache de plugins '{}' : version {} non prise en charge (attendu {CACHE_FORMAT_VERSION})",
            path.display(),
            cache.version
        ));
    }
    Ok(cache)
}

/// Loads the cache, returning an empty cache and an optional warning when the file is missing,
/// unreadable or from an unsupported version.
pub fn load_cache_or_default(path: &Path) -> (PluginCache, Option<String>) {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<PluginCache>(&bytes) {
            Ok(cache) if cache.version == CACHE_FORMAT_VERSION => (cache, None),
            Ok(cache) => (
                PluginCache::default(),
                Some(tr_fmt!(
                    "plugin cache ignored: unsupported version {}", "cache de plugins ignoré : version {} non prise en charge",
                    cache.version
                )),
            ),
            Err(err) => (
                PluginCache::default(),
                Some(host_core::tr_fmt!(
                    "unreadable plugin cache: {err}",
                    "cache de plugins illisible : {err}"
                )),
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (PluginCache::default(), None),
        Err(err) => (
            PluginCache::default(),
            Some(host_core::tr_fmt!(
                "could not read plugin cache: {err}",
                "lecture du cache de plugins impossible : {err}"
            )),
        ),
    }
}

/// Writes the scan configuration JSON file atomically.
pub fn save_config(path: &Path, config: &ScanConfig) -> Result<(), String> {
    write_json_atomic(path, config)
}

/// Reads a scan configuration file (missing file → error).
pub fn load_config(path: &Path) -> Result<ScanConfig, String> {
    let bytes = fs::read(path)
        .map_err(|err| tr_fmt!("could not read '{}': {err}", "lecture de '{}' impossible : {err}", path.display()))?;
    let config: ScanConfig = serde_json::from_slice(&bytes)
        .map_err(|err| tr_fmt!("invalid scan configuration '{}': {err}", "configuration de scan invalide '{}' : {err}", path.display()))?;
    if config.version != CONFIG_FORMAT_VERSION {
        return Err(tr_fmt!(
            "scan configuration '{}': unsupported version {} (expected {CONFIG_FORMAT_VERSION})", "configuration de scan '{}' : version {} non prise en charge (attendu {CONFIG_FORMAT_VERSION})",
            path.display(),
            config.version
        ));
    }
    Ok(config)
}

/// Loads the scan configuration, returning the default configuration and an optional warning when
/// the file is missing or invalid.
pub fn load_config_or_default(path: &Path) -> (ScanConfig, Option<String>) {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<ScanConfig>(&bytes) {
            Ok(config) if config.version == CONFIG_FORMAT_VERSION => (config, None),
            Ok(config) => (
                ScanConfig::default(),
                Some(tr_fmt!(
                    "scan configuration ignored: unsupported version {}", "configuration de scan ignorée : version {} non prise en charge",
                    config.version
                )),
            ),
            Err(err) => (
                ScanConfig::default(),
                Some(host_core::tr_fmt!(
                    "unreadable scan configuration: {err}",
                    "configuration de scan illisible : {err}"
                )),
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            (ScanConfig::default(), None)
        }
        Err(err) => (
            ScanConfig::default(),
            Some(host_core::tr_fmt!(
                "could not read scan configuration: {err}",
                "lecture de la configuration de scan impossible : {err}"
            )),
        ),
    }
}

/// Returns the current Unix timestamp in seconds (for cache metadata).
pub fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn scan_temp_paths() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join("TogetherPlugin").join("scan");
    let _ = fs::create_dir_all(&dir);
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = format!("{}-{counter}", std::process::id());
    (
        dir.join(format!("{stem}.json")),
        dir.join(format!("{stem}.err")),
    )
}

/// Kills a scanner child process and waits briefly for it, never blocking indefinitely if the
/// kill fails.
fn terminate_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn truncate_message(message: &str, max_chars: usize) -> String {
    let collapsed: String = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut truncated: String = collapsed.chars().take(max_chars).collect();
        truncated.push('…');
        truncated
    }
}

fn failure_with_stderr(reason: String, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        reason
    } else {
        format!("{reason} — {}", truncate_message(stderr, 240))
    }
}

/// Scans one plugin module in a fresh scanner child process, with a hard timeout.
///
/// The scanner binary is invoked as `together-plugin-scan --plugin <path> --output <file>`; writing
/// the JSON result to a temp file keeps plugin stdout/stderr noise from corrupting the output. On
/// timeout or cancellation the child is killed. Any crash of the child process is reported as
/// [`ScanAttempt::Failed`] and never propagates to this process.
fn scan_plugin_attempt(
    scanner_exe: &Path,
    plugin: &DiscoveredPlugin,
    timeout: Duration,
    cancel: &(dyn Fn() -> bool + Sync),
) -> ScanAttempt {
    let (output_path, error_path) = scan_temp_paths();
    let _ = fs::remove_file(&output_path);
    let _ = fs::remove_file(&error_path);

    let error_file = fs::File::create(&error_path).ok();
    let mut command = Command::new(scanner_exe);
    command
        .arg("--plugin")
        .arg(&plugin.path)
        .arg("--output")
        .arg(&output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(file) = error_file {
        command.stderr(Stdio::from(file));
    } else {
        command.stderr(Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(&output_path);
            let _ = fs::remove_file(&error_path);
            return ScanAttempt::Failed(tr_fmt!(
                "could not start scanner binary '{}': {err}", "impossible de lancer le binaire de scan '{}' : {err}",
                scanner_exe.display()
            ));
        }
    };

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if cancel() {
                    terminate_child(&mut child);
                    let _ = fs::remove_file(&output_path);
                    let _ = fs::remove_file(&error_path);
                    return ScanAttempt::Cancelled;
                }
                if started.elapsed() >= timeout {
                    terminate_child(&mut child);
                    let _ = fs::remove_file(&output_path);
                    let _ = fs::remove_file(&error_path);
                    return ScanAttempt::TimedOut(timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                terminate_child(&mut child);
                let _ = fs::remove_file(&output_path);
                let _ = fs::remove_file(&error_path);
                return ScanAttempt::Failed(host_core::tr_fmt!(
                    "error waiting for scan process: {err}",
                    "erreur en attendant le processus de scan : {err}"
                ));
            }
        }
    };

    let stderr_text = fs::read_to_string(&error_path).unwrap_or_default();
    let outcome = if status.success() {
        match fs::read(&output_path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<ScannedPlugin>>(&bytes) {
                // A module exposing no plugin class (empty shell) contributes no cache entry
                // instead of being reported as a scan failure.
                Ok(plugins) => ScanAttempt::Success(plugins),
                Err(err) => ScanAttempt::Failed(failure_with_stderr(
                    host_core::tr_fmt!(
                        "unreadable scan output: {err}",
                        "sortie du scan illisible : {err}"
                    ),
                    &stderr_text,
                )),
            },
            Err(err) => ScanAttempt::Failed(failure_with_stderr(
                tr_fmt!("scan result not found: {err}", "résultat du scan introuvable : {err}"),
                &stderr_text,
            )),
        }
    } else {
        ScanAttempt::Failed(failure_with_stderr(
            tr_fmt!("scan process failed ({status})", "le processus de scan a échoué ({status})"),
            &stderr_text,
        ))
    };
    let _ = fs::remove_file(&output_path);
    let _ = fs::remove_file(&error_path);
    outcome
}

/// Scans every discovered plugin module sequentially, one child process per plugin.
///
/// `on_progress(done, total, plugin)` is called before each plugin; `on_batch` receives the new
/// cache entries produced by each plugin so a host can update its live progress. Failures never
/// stop the scan. The returned entries contain either successful entries or a failed entry per
/// module; entries already scanned are kept when `cancel` becomes true.
pub fn scan_plugins(
    scanner_exe: &Path,
    plugins: &[DiscoveredPlugin],
    timeout: Duration,
    cancel: &(dyn Fn() -> bool + Sync),
    on_progress: &mut dyn FnMut(usize, usize, &DiscoveredPlugin),
    on_batch: &mut dyn FnMut(&[CacheEntry]),
) -> Vec<CacheEntry> {
    let total = plugins.len();
    let mut all_entries = Vec::new();
    for (index, plugin) in plugins.iter().enumerate() {
        if cancel() {
            break;
        }
        on_progress(index, total, plugin);
        let attempt = scan_plugin_attempt(scanner_exe, plugin, timeout, cancel);
        // Slow plugins (large binaries, licensing services starting on first load) can exceed the
        // first budget on a cold cache; give a timed-out plugin one retry with a larger timeout
        // instead of recording a false failure.
        let attempt = match attempt {
            ScanAttempt::TimedOut(_) if !cancel() => {
                let retry_timeout = timeout.saturating_mul(TIMEOUT_RETRY_MULTIPLIER);
                scan_plugin_attempt(scanner_exe, plugin, retry_timeout, cancel)
            }
            other => other,
        };
        let batch: Vec<CacheEntry> = match attempt {
            ScanAttempt::Success(scanned) => scanned
                .iter()
                .map(|entry| CacheEntry::from_scanned(entry, &plugin.path))
                .collect(),
            ScanAttempt::Failed(reason) => vec![CacheEntry::failed(plugin, reason)],
            ScanAttempt::TimedOut(timed_out) => {
                vec![CacheEntry::failed(plugin, timeout_message(timed_out))]
            }
            ScanAttempt::Cancelled => break,
        };
        if !batch.is_empty() {
            on_batch(&batch);
            all_entries.extend(batch);
        }
    }
    all_entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("TogetherPluginTests")
            .join(format!("plugin-scan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn discovers_vst3_bundles_and_clap_files_recursively_without_duplicates() {
        let dir = temp_dir("discover");
        let bundle = dir.join("Vendor").join("Test.vst3");
        let arch_dir = bundle.join("Contents").join(if cfg!(windows) {
            "x86_64-win"
        } else {
            "x86_64-linux"
        });
        fs::create_dir_all(&arch_dir).unwrap();
        fs::write(arch_dir.join(if cfg!(windows) { "Test.vst3" } else { "Test.so" }), b"dll").unwrap();
        let direct = dir.join("Direct.vst3");
        fs::write(&direct, b"dll").unwrap();
        let clap_dir = dir.join("Clap");
        fs::create_dir_all(&clap_dir).unwrap();
        fs::write(clap_dir.join("Effect.clap"), b"dll").unwrap();
        fs::write(clap_dir.join("notes.txt"), b"ignore").unwrap();

        let found = discover_plugins(&[dir.clone(), dir.clone()]);
        let paths: Vec<PathBuf> = found.iter().map(|plugin| plugin.path.clone()).collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(paths.contains(&bundle));
        assert!(paths.contains(&direct));
        assert!(paths.contains(&clap_dir.join("Effect.clap")));
        assert_eq!(
            found
                .iter()
                .find(|plugin| plugin.path == bundle)
                .map(|plugin| plugin.format),
            Some(PluginFormat::Vst3)
        );
        assert_eq!(
            found
                .iter()
                .find(|plugin| plugin.path.ends_with("Effect.clap"))
                .map(|plugin| plugin.format),
            Some(PluginFormat::Clap)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_vst3_subcategories_and_clap_features() {
        assert_eq!(
            classify_vst3_subcategories("Instrument|Synth|Stereo"),
            PluginCategory::Instrument
        );
        assert_eq!(
            classify_vst3_subcategories("Fx|Tools"),
            PluginCategory::Effect
        );
        assert_eq!(classify_vst3_subcategories(""), PluginCategory::Effect);
        assert_eq!(
            classify_clap_features(&["instrument".to_string(), "stereo".to_string()]),
            PluginCategory::Instrument
        );
        assert_eq!(
            classify_clap_features(&["audio-effect".to_string()]),
            PluginCategory::Effect
        );
        assert_eq!(classify_clap_features(&[]), PluginCategory::Effect);
    }

    #[test]
    fn cache_and_config_round_trip_and_failed_entries_are_preserved() {
        let dir = temp_dir("json");
        let cache_path = cache_path_in(&dir);
        let config_path = config_path_in(&dir);

        // Missing files return defaults without warnings.
        let (missing_cache, warning) = load_cache_or_default(&cache_path);
        assert!(warning.is_none());
        assert!(missing_cache.entries.is_empty());
        let (missing_config, warning) = load_config_or_default(&config_path);
        assert!(warning.is_none());
        assert!(missing_config.user_folders.is_empty());

        let discovered = DiscoveredPlugin {
            path: dir.join("Crash.vst3"),
            format: PluginFormat::Vst3,
        };
        let cache = PluginCache {
            version: CACHE_FORMAT_VERSION,
            scanned_at: Some(42),
            entries: vec![
                CacheEntry {
                    path: dir.join("Gain.vst3").to_string_lossy().into_owned(),
                    format: "VST3".to_string(),
                    status: ScanStatus::Ok,
                    name: "Gain".to_string(),
                    vendor: "Vendor".to_string(),
                    version: "1.0".to_string(),
                    plugin_id: "0123456789abcdef0123456789abcdef".to_string(),
                    category: PluginCategory::Effect,
                    error: None,
                },
                CacheEntry::failed(&discovered, "plantage"),
            ],
        };
        assert_eq!(cache.ok_count(), 1);
        assert_eq!(cache.failed_count(), 1);
        save_cache(&cache_path, &cache).expect("save cache");
        let loaded = load_cache(&cache_path).expect("load cache");
        assert_eq!(loaded, cache);
        let failed = loaded.entries.iter().find(|entry| entry.is_failed()).unwrap();
        assert_eq!(failed.status, ScanStatus::Failed);
        assert_eq!(failed.error.as_deref(), Some("plantage"));
        let json = fs::read_to_string(&cache_path).unwrap();
        assert!(json.contains("\"failed\""));

        let config = ScanConfig {
            version: CONFIG_FORMAT_VERSION,
            user_folders: vec![dir.join("Mes plugins")],
        };
        save_config(&config_path, &config).expect("save config");
        assert_eq!(load_config(&config_path).expect("load config"), config);

        // Corrupt files fall back to defaults with a warning.
        fs::write(&cache_path, "{not json").unwrap();
        let (fallback, warning) = load_cache_or_default(&cache_path);
        assert!(fallback.entries.is_empty());
        assert!(warning.is_some());
        fs::write(&config_path, "{not json").unwrap();
        let (fallback, warning) = load_config_or_default(&config_path);
        assert!(fallback.user_folders.is_empty());
        assert!(warning.is_some());

        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn legacy_appdata_is_merged_without_overwriting_existing_files() {
        let root = std::env::temp_dir().join(format!(
            "AllTogetherPluginTests-legacy-migration-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join("TogetherPlugin");
        let current = root.join("AllTogetherPlugin");
        fs::create_dir_all(legacy.join("presets")).unwrap();
        fs::write(legacy.join("presets/old.json"), b"old").unwrap();
        fs::write(legacy.join("shared.json"), b"legacy").unwrap();
        fs::create_dir_all(&current).unwrap();
        fs::write(current.join("shared.json"), b"current").unwrap();

        migrate_legacy_appdata(&root).expect("migrate");
        assert_eq!(fs::read(current.join("presets/old.json")).unwrap(), b"old");
        assert_eq!(
            fs::read(current.join("shared.json")).unwrap(),
            b"current",
            "existing current files must never be overwritten"
        );
        // Idempotent: running again after the marker does not restore deleted files.
        fs::remove_file(current.join("presets/old.json")).unwrap();
        migrate_legacy_appdata(&root).expect("migrate again");
        assert!(!current.join("presets/old.json").exists());

        // Legacy only: renamed (or copied) into the current folder.
        let root2 = std::env::temp_dir().join(format!(
            "AllTogetherPluginTests-legacy-rename-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root2);
        fs::create_dir_all(root2.join("TogetherPlugin/presets")).unwrap();
        fs::write(root2.join("TogetherPlugin/presets/a.json"), b"a").unwrap();
        migrate_legacy_appdata(&root2).expect("migrate legacy only");
        assert_eq!(
            fs::read(root2.join("AllTogetherPlugin/presets/a.json")).unwrap(),
            b"a"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }

    #[test]
    fn truncates_long_error_messages() {
        let long = "a".repeat(100);
        let truncated = truncate_message(&long, 10);
        assert_eq!(truncated.chars().count(), 11);
        assert!(truncated.ends_with('…'));
    }
}
