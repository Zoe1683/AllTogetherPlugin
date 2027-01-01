//! Plugin browser data model and persistent favorites.
//!
//! Pure filtering/grouping helpers are unit-tested; the favorites store loads and saves
//! `%APPDATA%\AllTogetherPlugin\browser-favorites.json` on a dedicated background thread so the
//! host editor UI and the audio thread never wait on disk I/O.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use host_core::i18n::{tr, Language};
use host_core::tr_fmt;
use plugin_scan::{CacheEntry, PluginCategory};
use serde::{Deserialize, Serialize};

/// Version of the favorites JSON file.
pub const FAVORITES_FORMAT_VERSION: u32 = 1;
/// Version of the browser settings JSON file.
pub const BROWSER_SETTINGS_FORMAT_VERSION: u32 = 1;

/// Unique suffix source for atomic JSON writes (avoids collisions between concurrent instances
/// or threads of the same process writing the same file).
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(path: &Path, file_name: &str) -> PathBuf {
    let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        "{file_name}.tmp-{}-{counter}",
        std::process::id()
    ))
}

/// Path of the favorites JSON file inside `base`.
pub fn favorites_path_in(base: &Path) -> PathBuf {
    base.join("browser-favorites.json")
}

/// Default favorites file path (`%APPDATA%\AllTogetherPlugin\browser-favorites.json`).
pub fn favorites_path() -> PathBuf {
    favorites_path_in(&plugin_scan::appdata_dir())
}

/// Path of the browser settings JSON file inside `base`.
pub fn browser_settings_path_in(base: &Path) -> PathBuf {
    base.join("browser-settings.json")
}

/// Default browser settings file path (`%APPDATA%\AllTogetherPlugin\browser-settings.json`).
pub fn browser_settings_path() -> PathBuf {
    browser_settings_path_in(&plugin_scan::appdata_dir())
}

/// Policy used to hide one of two entries sharing the same plugin name in VST3 and CLAP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DuplicatePolicy {
    /// Hide the CLAP entry when a VST3 entry has the same name (keep VST3).
    #[default]
    HideClapDuplicates,
    /// Hide the VST3 entry when a CLAP entry has the same name (keep CLAP).
    HideVst3Duplicates,
    /// Show VST3 and CLAP entries even when their names match.
    ShowAll,
}

impl DuplicatePolicy {
    /// Human-readable label for the settings tab in the active language.
    pub fn label(self) -> &'static str {
        match self {
            DuplicatePolicy::HideClapDuplicates => {
                tr("Hide duplicate CLAP", "Masquer les CLAP en double")
            }
            DuplicatePolicy::HideVst3Duplicates => {
                tr("Hide duplicate VST3", "Masquer les VST3 en double")
            }
            DuplicatePolicy::ShowAll => tr("Show both formats", "Afficher les deux formats"),
        }
    }
}

/// How the browser groups the plugin list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BrowserGroupMode {
    /// Group plugins by their declared vendor (fabricant).
    #[default]
    Vendors,
    /// Group plugins into user-created organizer folders.
    Folders,
}

/// One user-created folder used to organize plugins in the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserFolder {
    /// Stable identifier (referenced by `BrowserSettings::assignments`).
    pub id: String,
    /// Display name.
    pub name: String,
}

/// Display label of the synthetic group containing plugins not assigned to any folder.
pub fn unclassified_folder_label() -> &'static str {
    tr("Unclassified", "Non classés")
}

/// Complete persisted browser settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BrowserSettings {
    #[serde(default)]
    pub duplicate_policy: DuplicatePolicy,
    #[serde(default)]
    pub group_mode: BrowserGroupMode,
    #[serde(default)]
    pub folders: Vec<BrowserFolder>,
    /// Plugin key (`favorite_key`) -> folder id.
    #[serde(default)]
    pub assignments: HashMap<String, String>,
    /// Preferred left panel width in logical pixels (`None` = automatic fraction).
    #[serde(default)]
    pub panel_width: Option<f32>,
    /// Plugin user-interface language (English by default).
    #[serde(default)]
    pub language: Language,
    /// Additional user folders scanned for wavetable generator presets (`.wt` and `.wav`).
    #[serde(default)]
    pub wavetable_folders: Vec<String>,
    /// Favorite patch preset names (lowercase keys).
    #[serde(default)]
    pub favorite_presets: Vec<String>,
    /// Favorite wavetable preset keys (lowercase keys).
    #[serde(default)]
    pub favorite_wavetables: Vec<String>,
}

/// Normalizes a plugin name for duplicate detection (trimmed, whitespace collapsed, lowercase).
pub fn normalize_plugin_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Stable case-insensitive key of a saved patch preset used for favorites.
pub fn preset_favorite_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Stable case-insensitive key of a wavetable entry used for favorites.
pub fn wavetable_favorite_key(key: &str) -> String {
    key.trim().replace('\\', "/").to_lowercase()
}

/// Stable, case-insensitive key identifying a scanned plugin across cache rescans/restarts.
pub fn favorite_key(entry: &CacheEntry) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        entry.format.to_lowercase(),
        entry.path.to_lowercase(),
        entry.plugin_id.to_lowercase()
    )
}

/// A plugin browser query: search text (all whitespace-separated tokens must match), category
/// toggles and an optional favorites-only filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserQuery {
    pub text: String,
    pub show_instruments: bool,
    pub show_effects: bool,
    pub favorites_only: bool,
}

impl Default for BrowserQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            show_instruments: true,
            show_effects: true,
            favorites_only: false,
        }
    }
}

impl BrowserQuery {
    /// Whether `entry` passes the category filter.
    fn matches_category(&self, entry: &CacheEntry) -> bool {
        match entry.category {
            PluginCategory::Instrument => self.show_instruments,
            PluginCategory::Effect => self.show_effects,
            PluginCategory::Unknown => self.show_instruments || self.show_effects,
        }
    }

    /// Whether `entry` passes the search query (all tokens must appear in its metadata).
    fn matches_text(&self, entry: &CacheEntry) -> bool {
        let tokens: Vec<String> = self
            .text
            .split_whitespace()
            .map(|token| token.to_lowercase())
            .collect();
        if tokens.is_empty() {
            return true;
        }
        let category_keywords = match entry.category {
            PluginCategory::Instrument => "instrument instruments",
            PluginCategory::Effect => "effect effects effet effets fx",
            PluginCategory::Unknown => "",
        };
        let haystack = format!(
            "{} {} {} {} {} {} {} {}",
            entry.name,
            entry.vendor,
            entry.version,
            entry.format,
            entry.plugin_id,
            entry.path,
            entry.category.label(),
            category_keywords
        )
        .to_lowercase();
        tokens.iter().all(|token| haystack.contains(token))
    }
}

impl BrowserQuery {
    /// Whether `entry` should be listed for this query and favorites set.
    pub fn matches(&self, entry: &CacheEntry, favorites: &HashSet<String>) -> bool {
        if entry.is_failed() {
            return false;
        }
        if !self.matches_category(entry) {
            return false;
        }
        if self.favorites_only && !favorites.contains(&favorite_key(entry)) {
            return false;
        }
        self.matches_text(entry)
    }
}

/// Plugins of one vendor, sorted by display name. Indices refer to the cache entries slice passed
/// to [`filtered_groups_with_organizer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorGroup {
    /// Display name: vendor name in vendor mode, folder name in folder mode ("Non classés" for
    /// plugins not assigned to an organizer folder).
    pub vendor: String,
    pub entries: Vec<usize>,
    /// Stable collapse key (vendor lowercased, `folder:<id>` or `unclassified`).
    pub key: String,
    /// Organizer folder id when grouping by folders (`None` for vendors or unclassified).
    pub folder_id: Option<String>,
}

fn sort_group_entries(group_entries: &mut [usize], entries: &[CacheEntry]) {
    // Lowercase each name once instead of allocating twice per comparison.
    let mut keyed: Vec<(usize, String)> = group_entries
        .iter()
        .map(|&index| (index, entries[index].name.to_lowercase()))
        .collect();
    keyed.sort_by(|(left_index, left_key), (right_index, right_key)| {
        let left = &entries[*left_index];
        let right = &entries[*right_index];
        left_key
            .cmp(right_key)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.plugin_id.cmp(&right.plugin_id))
            .then_with(|| left.path.cmp(&right.path))
    });
    for (slot, (index, _)) in group_entries.iter_mut().zip(keyed) {
        *slot = index;
    }
}

/// Filters cache entries and groups the matching ones by vendor (vendors and plugins sorted
/// alphabetically, case-insensitively). Failed entries are never listed. Depending on
/// `duplicate_policy`, entries whose normalized name exists in both VST3 and CLAP are hidden in
/// one of the two formats.
#[cfg(test)]
pub fn filtered_groups(
    entries: &[CacheEntry],
    query: &BrowserQuery,
    favorites: &HashSet<String>,
    duplicate_policy: DuplicatePolicy,
) -> Vec<VendorGroup> {
    filtered_groups_with_organizer(
        entries,
        query,
        favorites,
        duplicate_policy,
        BrowserGroupMode::Vendors,
        &[],
        &HashMap::new(),
    )
}

/// Filters cache entries and groups them either by vendor or into organizer folders.
pub fn filtered_groups_with_organizer(
    entries: &[CacheEntry],
    query: &BrowserQuery,
    favorites: &HashSet<String>,
    duplicate_policy: DuplicatePolicy,
    group_mode: BrowserGroupMode,
    folders: &[BrowserFolder],
    assignments: &HashMap<String, String>,
) -> Vec<VendorGroup> {
    // Filter by the query first, then compute duplicate sets from the matching entries only.
    // Computing them from the whole cache would hide a matching CLAP entry because an unrelated
    // (filtered-out) VST3 entry happens to share its normalized name.
    let mut matching: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| query.matches(entry, favorites).then_some(index))
        .collect();
    let mut has_vst3: HashSet<String> = HashSet::new();
    let mut has_clap: HashSet<String> = HashSet::new();
    for &index in &matching {
        let entry = &entries[index];
        let name = normalize_plugin_name(&entry.name);
        if name.is_empty() {
            continue;
        }
        if entry.format.eq_ignore_ascii_case("VST3") {
            has_vst3.insert(name);
        } else if entry.format.eq_ignore_ascii_case("CLAP") {
            has_clap.insert(name);
        }
    }
    let is_hidden_duplicate = |entry: &CacheEntry| -> bool {
        let name = normalize_plugin_name(&entry.name);
        if name.is_empty() {
            return false;
        }
        match duplicate_policy {
            DuplicatePolicy::HideClapDuplicates => {
                entry.format.eq_ignore_ascii_case("CLAP") && has_vst3.contains(&name)
            }
            DuplicatePolicy::HideVst3Duplicates => {
                entry.format.eq_ignore_ascii_case("VST3") && has_clap.contains(&name)
            }
            DuplicatePolicy::ShowAll => false,
        }
    };
    matching.retain(|&index| !is_hidden_duplicate(&entries[index]));

    match group_mode {
        BrowserGroupMode::Vendors => {
            let mut groups: Vec<VendorGroup> = Vec::new();
            let mut lookup: HashMap<String, usize> = HashMap::new();
            for index in matching {
                let entry = &entries[index];
                let vendor_trim = entry.vendor.trim();
                let display = if vendor_trim.is_empty() {
                    tr("No vendor", "Sans fabricant").to_string()
                } else {
                    vendor_trim.to_string()
                };
                let key = display.to_lowercase();
                let group_index = match lookup.get(&key) {
                    Some(&group_index) => group_index,
                    None => {
                        let group_index = groups.len();
                        lookup.insert(key.clone(), group_index);
                        groups.push(VendorGroup {
                            vendor: display,
                            entries: Vec::new(),
                            key,
                            folder_id: None,
                        });
                        group_index
                    }
                };
                groups[group_index].entries.push(index);
            }
            for group in &mut groups {
                sort_group_entries(&mut group.entries, entries);
            }
            groups.sort_by(|left, right| {
                // Built-in modules ("Modules" group) come first, before plugin vendors.
                let left_modules = left.key == "modules";
                let right_modules = right.key == "modules";
                right_modules
                    .cmp(&left_modules)
                    // `key` is already the lowercased display name of the vendor.
                    .then_with(|| left.key.cmp(&right.key))
                    .then_with(|| left.vendor.cmp(&right.vendor))
            });
            groups
        }
        BrowserGroupMode::Folders => {
            if matching.is_empty() {
                return Vec::new();
            }
            let mut sorted_folders: Vec<(&BrowserFolder, String)> = folders
                .iter()
                .map(|folder| (folder, folder.name.to_lowercase()))
                .collect();
            sorted_folders.sort_by(|(left, left_key), (right, right_key)| {
                left_key
                    .cmp(right_key)
                    .then_with(|| left.name.cmp(&right.name))
                    .then_with(|| left.id.cmp(&right.id))
            });
            let mut groups: Vec<VendorGroup> = Vec::with_capacity(sorted_folders.len() + 1);
            let mut lookup: HashMap<&str, usize> = HashMap::new();
            for (folder, _) in sorted_folders {
                let group_index = groups.len();
                lookup.insert(folder.id.as_str(), group_index);
                groups.push(VendorGroup {
                    vendor: folder.name.clone(),
                    entries: Vec::new(),
                    key: format!("folder:{}", folder.id),
                    folder_id: Some(folder.id.clone()),
                });
            }
            let mut unclassified: Option<usize> = None;
            for index in matching {
                let plugin_key = favorite_key(&entries[index]);
                let group_index = assignments
                    .get(&plugin_key)
                    .and_then(|folder_id| lookup.get(folder_id.as_str()).copied())
                    .unwrap_or_else(|| {
                        *unclassified.get_or_insert_with(|| {
                            let group_index = groups.len();
                            groups.push(VendorGroup {
                                vendor: unclassified_folder_label().to_string(),
                                entries: Vec::new(),
                                key: "unclassified".to_string(),
                                folder_id: None,
                            });
                            group_index
                        })
                    });
                groups[group_index].entries.push(index);
            }
            for group in &mut groups {
                sort_group_entries(&mut group.entries, entries);
            }
            groups
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FavoritesFile {
    version: u32,
    #[serde(default)]
    favorites: Vec<String>,
}

/// Reads the favorites file. A missing file yields an empty set without warning; invalid files
/// yield an empty set plus a readable warning.
pub fn load_favorites_file(path: &Path) -> (HashSet<String>, Option<String>) {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<FavoritesFile>(&bytes) {
            Ok(file) if file.version == FAVORITES_FORMAT_VERSION => {
                (file.favorites.into_iter().collect(), None)
            }
            Ok(file) => (
                HashSet::new(),
                Some(tr_fmt!(
                    "favorites ignored: unsupported version {}", "favoris ignorés : version {} non prise en charge",
                    file.version
                )),
            ),
            Err(err) => (
                HashSet::new(),
                Some(tr_fmt!("unreadable favorites file: {err}", "fichier de favoris illisible : {err}")),
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (HashSet::new(), None),
        Err(err) => (
            HashSet::new(),
            Some(tr_fmt!("could not read favorites: {err}", "lecture des favoris impossible : {err}")),
        ),
    }
}

/// Writes the favorites file atomically (creating parent directories as needed), sorted for a
/// stable on-disk representation.
pub fn save_favorites_file(path: &Path, favorites: &HashSet<String>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            tr_fmt!(
                "could not create folder '{}': {err}", "création du dossier '{}' impossible : {err}",
                parent.display()
            )
        })?;
    }
    let mut list: Vec<String> = favorites.iter().cloned().collect();
    list.sort();
    let json = serde_json::to_string_pretty(&FavoritesFile {
        version: FAVORITES_FORMAT_VERSION,
        favorites: list,
    })
    .map_err(|err| tr_fmt!("could not serialize favorites: {err}", "sérialisation des favoris impossible : {err}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "favorites".to_string());
    let temp_path = unique_temp_path(path, &file_name);
    fs::write(&temp_path, json)
        .map_err(|err| tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", temp_path.display()))?;
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", path.display()));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct FavoritesSnapshot {
    /// Whether the file has been loaded by the background thread.
    pub loaded: bool,
    pub favorites: HashSet<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BrowserSettingsFile {
    version: u32,
    #[serde(default)]
    duplicate_policy: DuplicatePolicy,
    #[serde(default)]
    group_mode: BrowserGroupMode,
    #[serde(default)]
    folders: Vec<BrowserFolder>,
    #[serde(default)]
    assignments: HashMap<String, String>,
    #[serde(default)]
    panel_width: Option<f32>,
    #[serde(default)]
    language: Language,
    #[serde(default)]
    wavetable_folders: Vec<String>,
    #[serde(default)]
    favorite_presets: Vec<String>,
    #[serde(default)]
    favorite_wavetables: Vec<String>,
}

impl BrowserSettingsFile {
    fn into_settings(self) -> BrowserSettings {
        BrowserSettings {
            duplicate_policy: self.duplicate_policy,
            group_mode: self.group_mode,
            folders: self.folders,
            assignments: self.assignments,
            panel_width: self.panel_width.filter(|width| width.is_finite()),
            language: self.language,
            wavetable_folders: self.wavetable_folders,
            favorite_presets: self.favorite_presets,
            favorite_wavetables: self.favorite_wavetables,
        }
    }
}

/// Reads the browser settings file. Missing file → default settings without warning; invalid file
/// → default settings plus a warning.
pub fn load_browser_settings_file(path: &Path) -> (BrowserSettings, Option<String>) {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<BrowserSettingsFile>(&bytes) {
            Ok(file) if file.version == BROWSER_SETTINGS_FORMAT_VERSION => {
                (file.into_settings(), None)
            }
            Ok(file) => (
                BrowserSettings::default(),
                Some(tr_fmt!(
                    "settings ignored: unsupported version {}", "réglages ignorés : version {} non prise en charge",
                    file.version
                )),
            ),
            Err(err) => (
                BrowserSettings::default(),
                Some(tr_fmt!(
                    "unreadable settings file: {err}",
                    "fichier de réglages illisible : {err}"
                )),
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            (BrowserSettings::default(), None)
        }
        Err(err) => (
            BrowserSettings::default(),
            Some(tr_fmt!(
                "could not read settings: {err}", "lecture des réglages impossible : {err}"
            )),
        ),
    }
}

/// Writes the browser settings file atomically (creating parent directories as needed).
pub fn save_browser_settings_file(path: &Path, settings: &BrowserSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            tr_fmt!(
                "could not create folder '{}': {err}", "création du dossier '{}' impossible : {err}",
                parent.display()
            )
        })?;
    }
    let json = serde_json::to_string_pretty(&BrowserSettingsFile {
        version: BROWSER_SETTINGS_FORMAT_VERSION,
        duplicate_policy: settings.duplicate_policy,
        group_mode: settings.group_mode,
        folders: settings.folders.clone(),
        assignments: settings.assignments.clone(),
        panel_width: settings.panel_width,
        language: settings.language,
        wavetable_folders: settings.wavetable_folders.clone(),
        favorite_presets: settings.favorite_presets.clone(),
        favorite_wavetables: settings.favorite_wavetables.clone(),
    })
    .map_err(|err| tr_fmt!("could not serialize settings: {err}", "sérialisation des réglages impossible : {err}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".to_string());
    let temp_path = unique_temp_path(path, &file_name);
    fs::write(&temp_path, json)
        .map_err(|err| tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", temp_path.display()))?;
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(tr_fmt!("could not write '{}': {err}", "écriture de '{}' impossible : {err}", path.display()));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct BrowserSettingsSnapshot {
    pub loaded: bool,
    pub settings: BrowserSettings,
    pub error: Option<String>,
}

struct BrowserSettingsState {
    loaded: bool,
    settings: BrowserSettings,
    error: Option<String>,
}

struct BrowserSettingsShared {
    state: Mutex<BrowserSettingsState>,
    revision: AtomicU64,
}

enum BrowserSettingsCommand {
    Save(BrowserSettings),
    /// Mutation requested before the initial file load finished: applied by the worker after
    /// loading the real file so early UI actions cannot overwrite saved settings with defaults.
    Update(Box<dyn FnOnce(&mut BrowserSettings) + Send>),
}

fn clamp_browser_settings(settings: &mut BrowserSettings) {
    if let Some(width) = settings.panel_width.as_mut() {
        if width.is_finite() {
            *width = width.clamp(120.0, 800.0);
        } else {
            settings.panel_width = None;
        }
    }
}

/// Background store for browser settings (duplicate policy, grouping mode, organizer folders and
/// panel width), backed by `%APPDATA%\AllTogetherPlugin\browser-settings.json`.
pub struct BrowserSettingsStore {
    shared: Arc<BrowserSettingsShared>,
    sender: Mutex<Option<Sender<BrowserSettingsCommand>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl BrowserSettingsStore {
    pub fn new() -> Self {
        Self::with_path(browser_settings_path())
    }

    pub fn with_path(path: PathBuf) -> Self {
        let shared = Arc::new(BrowserSettingsShared {
            state: Mutex::new(BrowserSettingsState {
                loaded: false,
                settings: BrowserSettings::default(),
                error: None,
            }),
            revision: AtomicU64::new(0),
        });
        let (sender, receiver) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("together-plugin-browser-settings".to_string())
            .spawn(move || browser_settings_worker(worker_shared, path, receiver));
        match spawned {
            Ok(join) => Self {
                shared,
                sender: Mutex::new(Some(sender)),
                join: Mutex::new(Some(join)),
            },
            Err(error) => {
                {
                    let mut state = lock(&shared.state);
                    state.loaded = true;
                    state.error = Some(tr_fmt!(
                        "Could not start the settings thread: {error}", "Impossible de démarrer le thread des réglages : {error}"
                    ));
                    shared.revision.fetch_add(1, Ordering::Release);
                }
                Self {
                    shared,
                    sender: Mutex::new(None),
                    join: Mutex::new(None),
                }
            }
        }
    }

    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> BrowserSettingsSnapshot {
        let state = lock(&self.shared.state);
        BrowserSettingsSnapshot {
            loaded: state.loaded,
            settings: state.settings.clone(),
            error: state.error.clone(),
        }
    }

    fn update_settings(&self, mutate: impl FnOnce(&mut BrowserSettings) + Send + 'static) {
        let settings = {
            let mut state = lock(&self.shared.state);
            if !state.loaded {
                // The worker loads the existing file before handling commands; queue the
                // mutation so it is applied to the real loaded settings instead of defaults.
                drop(state);
                let send_failed = match lock(&self.sender).as_ref() {
                    Some(sender) => sender
                        .send(BrowserSettingsCommand::Update(Box::new(mutate)))
                        .is_err(),
                    None => true,
                };
                if send_failed {
                    let mut state = lock(&self.shared.state);
                    state.error = Some(tr("Could not save settings.", "Impossible d'enregistrer les réglages.").to_string());
                    self.shared.revision.fetch_add(1, Ordering::Release);
                }
                return;
            }
            mutate(&mut state.settings);
            clamp_browser_settings(&mut state.settings);
            state.error = None;
            self.shared.revision.fetch_add(1, Ordering::Release);
            state.settings.clone()
        };
        let send_failed = match lock(&self.sender).as_ref() {
            Some(sender) => sender
                .send(BrowserSettingsCommand::Save(settings))
                .is_err(),
            None => true,
        };
        if send_failed {
            let mut state = lock(&self.shared.state);
            state.error = Some(tr("Could not save settings.", "Impossible d'enregistrer les réglages.").to_string());
            self.shared.revision.fetch_add(1, Ordering::Release);
        }
    }

    /// Updates the duplicate policy immediately in memory and saves it asynchronously.
    pub fn set_duplicate_policy(&self, policy: DuplicatePolicy) {
        self.update_settings(move |settings| settings.duplicate_policy = policy);
    }

    /// Updates the grouping mode (vendors/folders) and persists it.
    pub fn set_group_mode(&self, mode: BrowserGroupMode) {
        self.update_settings(move |settings| settings.group_mode = mode);
    }

    /// Updates the organizer folders and plugin-to-folder assignments and persists them.
    pub fn set_organizer(&self, folders: Vec<BrowserFolder>, assignments: HashMap<String, String>) {
        self.update_settings(|settings| {
            settings.folders = folders;
            settings.assignments = assignments;
        });
    }

    /// Updates the preferred browser panel width and persists it.
    pub fn set_panel_width(&self, width: Option<f32>) {
        self.update_settings(move |settings| settings.panel_width = width);
    }

    /// Updates the plugin user-interface language and persists it.
    pub fn set_language(&self, language: Language) {
        self.update_settings(move |settings| settings.language = language);
    }

    /// Updates the user wavetable folders scanned by the wavetable generator and persists them.
    pub fn set_wavetable_folders(&self, folders: Vec<String>) {
        self.update_settings(|settings| settings.wavetable_folders = folders);
    }

    /// Updates the favorite patch presets and persists them.
    pub fn set_favorite_presets(&self, favorites: Vec<String>) {
        self.update_settings(|settings| settings.favorite_presets = favorites);
    }

    /// Updates the favorite wavetable presets and persists them.
    pub fn set_favorite_wavetables(&self, favorites: Vec<String>) {
        self.update_settings(|settings| settings.favorite_wavetables = favorites);
    }
}

impl Default for BrowserSettingsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserSettingsStore {
    /// Closes the worker channel and waits until every queued write has been saved. The store
    /// must not be used afterwards. Used by tests; `Drop` never blocks.
    #[cfg(test)]
    pub fn flush(&self) {
        lock(&self.sender).take();
        if let Some(join) = lock(&self.join).take() {
            let _ = join.join();
        }
    }
}

impl Drop for BrowserSettingsStore {
    fn drop(&mut self) {
        // Close the channel so the worker drains queued writes and exits on its own; never block
        // the host GUI thread joining it (writes are atomic temp-file + rename).
        lock(&self.sender).take();
        let _ = lock(&self.join).take();
    }
}

fn browser_settings_worker(
    shared: Arc<BrowserSettingsShared>,
    path: PathBuf,
    receiver: Receiver<BrowserSettingsCommand>,
) {
    let (settings, warning) = load_browser_settings_file(&path);
    {
        let mut state = lock(&shared.state);
        state.loaded = true;
        state.settings = settings;
        state.error = warning;
        shared.revision.fetch_add(1, Ordering::Release);
    }
    while let Ok(command) = receiver.recv() {
        match command {
            BrowserSettingsCommand::Save(settings) => {
                let result = save_browser_settings_file(&path, &settings);
                let mut state = lock(&shared.state);
                state.error = result.err();
                shared.revision.fetch_add(1, Ordering::Release);
            }
            BrowserSettingsCommand::Update(mutate) => {
                let settings = {
                    let mut state = lock(&shared.state);
                    mutate(&mut state.settings);
                    clamp_browser_settings(&mut state.settings);
                    state.error = None;
                    shared.revision.fetch_add(1, Ordering::Release);
                    state.settings.clone()
                };
                let result = save_browser_settings_file(&path, &settings);
                let mut state = lock(&shared.state);
                state.error = result.err();
                shared.revision.fetch_add(1, Ordering::Release);
            }
        }
    }
}

struct FavoritesState {
    loaded: bool,
    favorites: HashSet<String>,
    error: Option<String>,
}

struct FavoritesShared {
    state: Mutex<FavoritesState>,
    revision: AtomicU64,
}

enum FavoritesCommand {
    Save(Vec<String>),
    /// Toggle requested before the initial file load finished: the worker applies it to the
    /// loaded set so an early click is never lost.
    Toggle(String),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned mutex only means a panic happened on a non-audio thread; the state is still
    // usable and this code never runs on the audio thread.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Background store for plugin favorites: loads the JSON file at startup and persists every
/// toggle asynchronously so the UI stays responsive.
pub struct FavoritesStore {
    shared: Arc<FavoritesShared>,
    sender: Mutex<Option<Sender<FavoritesCommand>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl FavoritesStore {
    /// Store backed by `%APPDATA%\AllTogetherPlugin\browser-favorites.json`.
    pub fn new() -> Self {
        Self::with_path(favorites_path())
    }

    /// Store backed by an explicit file path (used by tests).
    pub fn with_path(path: PathBuf) -> Self {
        let shared = Arc::new(FavoritesShared {
            state: Mutex::new(FavoritesState {
                loaded: false,
                favorites: HashSet::new(),
                error: None,
            }),
            revision: AtomicU64::new(0),
        });
        let (sender, receiver) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("together-plugin-favorites".to_string())
            .spawn(move || favorites_worker(worker_shared, path, receiver));
        match spawned {
            Ok(join) => Self {
                shared,
                sender: Mutex::new(Some(sender)),
                join: Mutex::new(Some(join)),
            },
            Err(error) => {
                {
                    let mut state = lock(&shared.state);
                    state.loaded = true;
                    state.error = Some(tr_fmt!(
                        "Could not start the favorites thread: {error}", "Impossible de démarrer le thread des favoris : {error}"
                    ));
                    shared.revision.fetch_add(1, Ordering::Release);
                }
                Self {
                    shared,
                    sender: Mutex::new(None),
                    join: Mutex::new(None),
                }
            }
        }
    }

    /// Cheap revision counter bumped after every change.
    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    /// Current favorites snapshot (clones the small favorites set).
    pub fn snapshot(&self) -> FavoritesSnapshot {
        let state = lock(&self.shared.state);
        FavoritesSnapshot {
            loaded: state.loaded,
            favorites: state.favorites.clone(),
            error: state.error.clone(),
        }
    }

    /// Toggles `key` immediately in memory and persists the new set asynchronously.
    /// Returns whether the key is now a favorite.
    pub fn toggle(&self, key: &str) -> bool {
        let loaded = {
            let mut state = lock(&self.shared.state);
            if !state.loaded {
                // Queue the toggle so the worker applies it to the real loaded file instead of
                // overwriting it with defaults.
                drop(state);
                let send_failed = match lock(&self.sender).as_ref() {
                    Some(sender) => sender
                        .send(FavoritesCommand::Toggle(key.to_string()))
                        .is_err(),
                    None => true,
                };
                if send_failed {
                    let mut state = lock(&self.shared.state);
                    state.error = Some(tr("Could not save favorites.", "Impossible d'enregistrer les favoris.").to_string());
                    self.shared.revision.fetch_add(1, Ordering::Release);
                }
                return false;
            }
            let now = if state.favorites.remove(key) {
                false
            } else {
                state.favorites.insert(key.to_string());
                true
            };
            state.error = None;
            let mut list: Vec<String> = state.favorites.iter().cloned().collect();
            list.sort();
            self.shared.revision.fetch_add(1, Ordering::Release);
            (now, list)
        };
        let send_failed = match lock(&self.sender).as_ref() {
            Some(sender) => sender.send(FavoritesCommand::Save(loaded.1)).is_err(),
            None => true,
        };
        if send_failed {
            let mut state = lock(&self.shared.state);
            state.error = Some(tr("Could not save favorites.", "Impossible d'enregistrer les favoris.").to_string());
            self.shared.revision.fetch_add(1, Ordering::Release);
        }
        loaded.0
    }
}

impl Default for FavoritesStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FavoritesStore {
    /// Closes the worker channel and waits until every queued write has been saved. The store
    /// must not be used afterwards. Used by tests; `Drop` never blocks.
    #[cfg(test)]
    pub fn flush(&self) {
        lock(&self.sender).take();
        if let Some(join) = lock(&self.join).take() {
            let _ = join.join();
        }
    }
}

impl Drop for FavoritesStore {
    fn drop(&mut self) {
        // Close the channel so the worker drains queued writes and exits on its own; never block
        // the host GUI thread joining it (writes are atomic temp-file + rename).
        lock(&self.sender).take();
        let _ = lock(&self.join).take();
    }
}

fn favorites_worker(
    shared: Arc<FavoritesShared>,
    path: PathBuf,
    receiver: Receiver<FavoritesCommand>,
) {
    let (favorites, warning) = load_favorites_file(&path);
    {
        let mut state = lock(&shared.state);
        state.loaded = true;
        state.favorites = favorites;
        state.error = warning;
        shared.revision.fetch_add(1, Ordering::Release);
    }
    while let Ok(command) = receiver.recv() {
        match command {
            FavoritesCommand::Save(list) => {
                let favorites: HashSet<String> = list.into_iter().collect();
                let result = save_favorites_file(&path, &favorites);
                let mut state = lock(&shared.state);
                state.error = result.err();
                shared.revision.fetch_add(1, Ordering::Release);
            }
            FavoritesCommand::Toggle(key) => {
                let favorites = {
                    let mut state = lock(&shared.state);
                    if !state.favorites.remove(&key) {
                        state.favorites.insert(key);
                    }
                    state.favorites.clone()
                };
                let result = save_favorites_file(&path, &favorites);
                let mut state = lock(&shared.state);
                state.error = result.err();
                shared.revision.fetch_add(1, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_scan::{CacheEntry, PluginCategory, ScanStatus};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn temp_file(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("browser-{tag}-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp browser test dir");
        dir.join("browser-favorites.json")
    }

    fn entry(
        name: &str,
        vendor: &str,
        format: &str,
        plugin_id: &str,
        category: PluginCategory,
    ) -> CacheEntry {
        CacheEntry {
            path: format!("C:\\Plugins\\{name}.{}", format.to_lowercase()),
            format: format.to_string(),
            status: ScanStatus::Ok,
            name: name.to_string(),
            vendor: vendor.to_string(),
            version: "1.0".to_string(),
            plugin_id: plugin_id.to_string(),
            category,
            error: None,
        }
    }

    #[test]
    fn favorite_key_is_case_insensitive_and_ignores_failed_entries() {
        let first = entry("Gain", "Vendor", "VST3", "ABC", PluginCategory::Effect);
        let mut second = first.clone();
        second.path = first.path.to_uppercase();
        second.plugin_id = "abc".to_string();
        second.format = "vst3".to_string();
        assert_eq!(favorite_key(&first), favorite_key(&second));
        let failed = CacheEntry::failed(
            &plugin_scan::DiscoveredPlugin {
                path: PathBuf::from("C:\\Plugins\\Crash.vst3"),
                format: host_core::PluginFormat::Vst3,
            },
            "crash",
        );
        let query = BrowserQuery::default();
        assert!(!query.matches(&failed, &HashSet::new()));
    }

    #[test]
    fn filters_by_category_search_tokens_favorites_and_groups_by_vendor() {
        let entries = vec![
            entry("Gain", "Vendor B", "VST3", "id.gain.vst3", PluginCategory::Effect),
            entry(
                "Sine",
                "Moist Plugins",
                "VST3",
                "id.sine.vst3",
                PluginCategory::Instrument,
            ),
            entry(
                "Another",
                "Moist Plugins",
                "CLAP",
                "com.moist.another",
                PluginCategory::Effect,
            ),
        ];
        let favorites: HashSet<String> = [favorite_key(&entries[1])].into_iter().collect();

        let all_groups = filtered_groups(&entries, &BrowserQuery::default(), &favorites, DuplicatePolicy::ShowAll);
        let vendors: Vec<&str> = all_groups.iter().map(|group| group.vendor.as_str()).collect();
        assert_eq!(vendors, vec!["Moist Plugins", "Vendor B"]);
        assert_eq!(all_groups[0].entries, vec![2, 1]); // Another before Sine
        assert_eq!(all_groups[1].entries, vec![0]);

        let instruments = BrowserQuery {
            show_instruments: true,
            show_effects: false,
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &instruments, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries, vec![1]);

        let effects = BrowserQuery {
            show_instruments: false,
            show_effects: true,
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &effects, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].entries, vec![2]);
        assert_eq!(groups[1].entries, vec![0]);

        let none = BrowserQuery {
            show_instruments: false,
            show_effects: false,
            ..BrowserQuery::default()
        };
        assert!(
            filtered_groups(&entries, &none, &favorites, DuplicatePolicy::ShowAll).is_empty()
        );

        let search = BrowserQuery {
            text: "moist  SINE".to_string(),
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &search, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries, vec![1]);

        let by_format = BrowserQuery {
            text: "clap".to_string(),
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &by_format, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups[0].entries, vec![2]);

        // Category keywords work in both French and common English/FX terms.
        let fx_query = BrowserQuery {
            text: "fx".to_string(),
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &fx_query, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].entries, vec![2]);
        assert_eq!(groups[1].entries, vec![0]);

        let favorites_only = BrowserQuery {
            favorites_only: true,
            ..BrowserQuery::default()
        };
        let groups = filtered_groups(&entries, &favorites_only, &favorites, DuplicatePolicy::ShowAll);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].entries, vec![1]);

        // Entries without vendor are grouped under a readable fallback.
        let no_vendor = vec![entry(
            "Solo",
            "  ",
            "VST3",
            "id.solo",
            PluginCategory::Effect,
        )];
        let groups = filtered_groups(&no_vendor, &BrowserQuery::default(), &HashSet::new(), DuplicatePolicy::ShowAll);
        assert_eq!(groups[0].vendor, "No vendor");
    }

    #[test]
    fn favorites_file_round_trips_and_handles_corruption() {
        let path = temp_file("file");
        let (missing, warning) = load_favorites_file(&path);
        assert!(missing.is_empty());
        assert!(warning.is_none());

        let favorites: HashSet<String> = ["b".to_string(), "a".to_string()].into_iter().collect();
        save_favorites_file(&path, &favorites).expect("save favorites");
        let (loaded, warning) = load_favorites_file(&path);
        assert!(warning.is_none());
        assert_eq!(loaded, favorites);
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"version\": 1"));
        assert!(json.contains("\"a\""));

        fs::write(&path, "{not json").unwrap();
        let (broken, warning) = load_favorites_file(&path);
        assert!(broken.is_empty());
        assert!(warning.is_some());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn favorites_store_persists_toggles_across_restarts() {
        let path = temp_file("store");
        let wait_loaded = |store: &FavoritesStore| {
            let start = Instant::now();
            loop {
                let snapshot = store.snapshot();
                if snapshot.loaded {
                    return snapshot;
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            }
        };

        let store = FavoritesStore::with_path(path.clone());
        let snapshot = wait_loaded(&store);
        assert!(snapshot.favorites.is_empty());
        assert!(store.toggle("key-a"));
        assert!(store.toggle("key-b"));
        assert_eq!(store.snapshot().favorites.len(), 2);
        assert!(!store.toggle("key-a"));
        assert_eq!(store.snapshot().favorites.len(), 1);
        store.flush();

        let reopened = FavoritesStore::with_path(path.clone());
        let snapshot = wait_loaded(&reopened);
        assert!(snapshot.favorites.contains("key-b"));
        assert!(!snapshot.favorites.contains("key-a"));
        assert!(snapshot.error.is_none());
        drop(reopened);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn favorites_toggle_before_load_is_not_lost() {
        let path = temp_file("early-toggle");
        let store = FavoritesStore::with_path(path.clone());
        // Toggle immediately, possibly before the worker finished loading the (missing) file.
        let _ = store.toggle("early-key");
        store.flush();
        let (favorites, warning) = load_favorites_file(&path);
        assert!(warning.is_none(), "{warning:?}");
        assert!(
            favorites.contains("early-key"),
            "an early favorite click must be applied to the loaded file, got {favorites:?}"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn duplicate_policy_hides_matching_name_in_chosen_format() {
        let entries = vec![
            entry("Gain", "Vendor", "VST3", "id.gain.vst3", PluginCategory::Effect),
            entry(" gain ", "Vendor", "CLAP", "com.vendor.gain", PluginCategory::Effect),
            entry("Another", "Vendor", "CLAP", "com.vendor.another", PluginCategory::Effect),
            entry("Gain", "Other", "CLAP", "com.other.gain", PluginCategory::Effect),
            entry("Sine", "Vendor", "VST3", "id.sine.vst3", PluginCategory::Instrument),
        ];
        let favorites = HashSet::new();
        let names_and_formats = |policy: DuplicatePolicy| -> Vec<(String, String)> {
            let mut result = Vec::new();
            for group in filtered_groups(&entries, &BrowserQuery::default(), &favorites, policy) {
                for index in group.entries {
                    result.push((
                        entries[index].name.clone(),
                        entries[index].format.clone(),
                    ));
                }
            }
            result
        };

        // Default policy keeps VST3 and hides CLAP entries with the same normalized name.
        let hide_clap = names_and_formats(DuplicatePolicy::HideClapDuplicates);
        assert_eq!(
            hide_clap,
            vec![
                ("Another".to_string(), "CLAP".to_string()),
                ("Gain".to_string(), "VST3".to_string()),
                ("Sine".to_string(), "VST3".to_string()),
            ]
        );

        // Hide VST3 duplicates: the VST3 Gain disappears, both "Gain" CLAP entries stay.
        let hide_vst3 = names_and_formats(DuplicatePolicy::HideVst3Duplicates);
        assert_eq!(
            hide_vst3,
            vec![
                ("Gain".to_string(), "CLAP".to_string()),
                (" gain ".to_string(), "CLAP".to_string()),
                ("Another".to_string(), "CLAP".to_string()),
                ("Sine".to_string(), "VST3".to_string()),
            ]
        );

        // Show all keeps every entry.
        assert_eq!(names_and_formats(DuplicatePolicy::ShowAll).len(), 5);
        assert_eq!(normalize_plugin_name("  Mono   Synth "), "mono synth");
    }

    #[test]
    fn folders_grouping_assigns_plugins_and_lists_unclassified() {
        let entries = vec![
            entry("Gain", "Vendor B", "VST3", "id.gain.vst3", PluginCategory::Effect),
            entry("Sine", "Moist Plugins", "VST3", "id.sine.vst3", PluginCategory::Instrument),
            entry("Another", "Moist Plugins", "CLAP", "id.another.clap", PluginCategory::Effect),
        ];
        let folders = vec![
            BrowserFolder {
                id: "f2".to_string(),
                name: "Synthés".to_string(),
            },
            BrowserFolder {
                id: "f1".to_string(),
                name: "Effets".to_string(),
            },
            BrowserFolder {
                id: "f3".to_string(),
                name: "Vide".to_string(),
            },
        ];
        let mut assignments = HashMap::new();
        assignments.insert(favorite_key(&entries[0]), "f1".to_string());
        assignments.insert(favorite_key(&entries[1]), "f2".to_string());
        // Unknown folder id falls back to "Non classés".
        assignments.insert(favorite_key(&entries[2]), "missing".to_string());

        let groups = filtered_groups_with_organizer(
            &entries,
            &BrowserQuery::default(),
            &HashSet::new(),
            DuplicatePolicy::ShowAll,
            BrowserGroupMode::Folders,
            &folders,
            &assignments,
        );
        let labels: Vec<&str> = groups.iter().map(|group| group.vendor.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Effets",
                "Synthés",
                "Vide",
                unclassified_folder_label()
            ]
        );
        assert_eq!(groups[0].entries, vec![0]);
        assert_eq!(groups[1].entries, vec![1]);
        assert!(groups[2].entries.is_empty());
        assert_eq!(groups[3].entries, vec![2]);
        assert!(groups[2].folder_id.is_some());
        assert!(groups[3].folder_id.is_none());

        // Filters still apply in folder mode.
        let instruments = BrowserQuery {
            show_instruments: true,
            show_effects: false,
            ..BrowserQuery::default()
        };
        let groups = filtered_groups_with_organizer(
            &entries,
            &instruments,
            &HashSet::new(),
            DuplicatePolicy::ShowAll,
            BrowserGroupMode::Folders,
            &folders,
            &assignments,
        );
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].entries, Vec::<usize>::new());
        assert_eq!(groups[1].entries, vec![1]);
        assert_eq!(groups[2].entries, Vec::<usize>::new());
    }

    #[test]
    fn browser_settings_file_and_store_persist_policy_across_restarts() {
        let path = temp_file("settings").with_file_name("browser-settings.json");
        let (missing, warning) = load_browser_settings_file(&path);
        assert_eq!(missing.duplicate_policy, DuplicatePolicy::HideClapDuplicates);
        assert_eq!(missing.group_mode, BrowserGroupMode::Vendors);
        assert!(missing.folders.is_empty());
        assert_eq!(missing.language, Language::En);
        assert!(warning.is_none());

        let settings = BrowserSettings {
            duplicate_policy: DuplicatePolicy::HideVst3Duplicates,
            group_mode: BrowserGroupMode::Folders,
            folders: vec![BrowserFolder {
                id: "f1".to_string(),
                name: "Basses".to_string(),
            }],
            assignments: HashMap::from([("plugin-key".to_string(), "f1".to_string())]),
            panel_width: Some(280.0),
            language: Language::Fr,
            wavetable_folders: vec!["C:\\Wavetables".to_string()],
            favorite_presets: vec!["my-preset".to_string()],
            favorite_wavetables: vec!["basic/sine.wt".to_string()],
        };
        save_browser_settings_file(&path, &settings).expect("save settings");
        let (loaded, warning) = load_browser_settings_file(&path);
        assert_eq!(loaded, settings);
        assert!(warning.is_none());
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("hide_vst3_duplicates"));
        assert!(json.contains("\"folders\""));
        assert!(json.contains("\"panel_width\": 280.0"));

        // Older files without the new fields still load with defaults.
        fs::write(
            &path,
            r#"{"version":1,"duplicate_policy":"show_all"}"#,
        )
        .unwrap();
        let (legacy, warning) = load_browser_settings_file(&path);
        assert_eq!(legacy.duplicate_policy, DuplicatePolicy::ShowAll);
        assert_eq!(legacy.group_mode, BrowserGroupMode::Vendors);
        assert!(legacy.folders.is_empty());
        assert!(legacy.panel_width.is_none());
        assert!(warning.is_none());

        fs::write(&path, "{not json").unwrap();
        let (broken, warning) = load_browser_settings_file(&path);
        assert_eq!(broken.duplicate_policy, DuplicatePolicy::HideClapDuplicates);
        assert!(warning.is_some());

        let wait_loaded = |store: &BrowserSettingsStore| {
            let start = Instant::now();
            loop {
                let snapshot = store.snapshot();
                if snapshot.loaded {
                    return snapshot;
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            }
        };
        let _ = fs::remove_file(&path);
        let store = BrowserSettingsStore::with_path(path.clone());
        let snapshot = wait_loaded(&store);
        assert_eq!(
            snapshot.settings.duplicate_policy,
            DuplicatePolicy::HideClapDuplicates
        );
        store.set_duplicate_policy(DuplicatePolicy::HideVst3Duplicates);
        store.set_group_mode(BrowserGroupMode::Folders);
        store.set_organizer(
            vec![BrowserFolder {
                id: "f9".to_string(),
                name: "Pianos".to_string(),
            }],
            HashMap::from([("k".to_string(), "f9".to_string())]),
        );
        store.set_panel_width(Some(300.0));
        let current = store.snapshot();
        assert_eq!(
            current.settings.duplicate_policy,
            DuplicatePolicy::HideVst3Duplicates
        );
        assert_eq!(current.settings.group_mode, BrowserGroupMode::Folders);
        assert_eq!(current.settings.folders[0].name, "Pianos");
        assert_eq!(current.settings.panel_width, Some(300.0));
        store.flush();

        let reopened = BrowserSettingsStore::with_path(path.clone());
        let snapshot = wait_loaded(&reopened);
        assert_eq!(
            snapshot.settings.duplicate_policy,
            DuplicatePolicy::HideVst3Duplicates
        );
        assert_eq!(snapshot.settings.group_mode, BrowserGroupMode::Folders);
        assert_eq!(snapshot.settings.folders[0].id, "f9");
        assert_eq!(snapshot.settings.assignments.get("k").map(String::as_str), Some("f9"));
        assert_eq!(snapshot.settings.panel_width, Some(300.0));
        assert!(snapshot.error.is_none());
        drop(reopened);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
