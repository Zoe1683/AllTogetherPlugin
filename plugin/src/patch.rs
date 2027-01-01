//! Versioned save format for the node-graph patch and bridge to nih-plug persistence.
//!
//! The patch is persisted as a `#[persist = "graph"]` field of the host plugin's `Params`
//! struct: nih-plug serializes it as JSON inside its own plugin state (`PluginState.fields`), and
//! hosted plugin state blobs are encoded as base64 strings inside that JSON. The format carries a
//! `version` field so later milestones (macros) can extend it while older projects still load.
//!
//! Restoring happens on the loader thread (off the audio thread): nih-plug calls
//! [`PersistentField::set`] on the main thread when it deserializes the plugin state, which stores
//! the saved patch and posts a [`LoaderCommand::RestorePatch`] command to the loader.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine as _;
use host_core::graph::NodeId;
use host_core::i18n::tr;
use host_core::macros::{MacroAssignmentId, MacroId};
use host_core::ParamId;
use nih_plug::params::persist::PersistentField;
use serde::{Deserialize, Serialize};

use crate::slot::{HostParamState, LoaderCommand, SlotShared, EXPOSED_PARAMETER_COUNT};

/// Version of the saved graph format written by this build.
///
/// Version 2 adds `host_params_values` so presets can restore the generic host parameters too.
/// Version 3 adds the macro definitions and their parameter assignments (milestone 12).
/// Version 4 adds the per-connection audio gain (`gain`, linear, default 1.0).
/// Version 5 adds the per-MIDI-connection channel filter (`midi_channel`, 1..=16, absent = all).
/// Version 6 adds built-in module nodes (`module` payload) and modulator-source assignments
/// (encoded in `macro_id` with the modulator source tag).
/// Version 7 extends the LFO waveform and tempo-division enums (seven waveforms, dotted
/// divisions); version 6 LFO waveform indices are migrated when loading.
/// Version 8 extends the LFO division enum again with 1/32, 1/64 and their dotted/triplet
/// variants (19 entries); older LFO divisions are rescaled when loading.
/// Version 9 extends the Filter type enum with character/multimode models and adds Drive, Morph,
/// Spread, Transpose, Mix, Vowel, Diode and Phaser controls; older Filter type indices are
/// rescaled and new parameters receive their defaults when loading.
/// Version 10 adds the MIDI Arpeggiator module; older patches keep loading unchanged.
/// Version 11 adds the step-sequencer modulator (`sequencer_steps` on module nodes), extends the
/// Utility module (independent phase L/R, channel mode, width, bass mono, DC) and allows MIDI CC
/// modulation sources in the matrix (encoded in `macro_id` with the MIDI-CC source tag). Older
/// Utility state migrates its single phase-invert flag to both channels.
/// Version 12 adds the number of stereo audio outputs of the Output node (`output` payload on
/// output nodes, 1..=32, absent = 1).
/// Version 13 adds multiple sample slots (`samples` on Sampler module nodes) plus the Sampler
/// playback/loop zones, mono glide and sample playback-mode parameters (older patches keep
/// loading with defaults and their single `sample` path in slot 1).
/// Version 14 extends the Sampler play-mode enum with ADSR and adds crossfade/ADSR parameters;
/// older Sampler patches migrate their saved Loop mode to the new 3-entry enum.
/// Version 15 simplifies the Sampler glide-mode enum to two entries (`Glide Off`, `Glide On`);
/// older 3-entry values (`On notes` / `Overlap`) migrate to `Glide On`.
/// Version 16 updates the Granular module: 17 parameters with Root note, Loop start/end,
/// Phase align, Warm start and Grain sync; legacy 13-parameter patches are migrated.
/// Version 17 appends Granular Velocity, Width and the Amplitude Envelope (Attack/Decay/Sustain/
/// Release) parameters; older patches load with their defaults.
pub const PATCH_FORMAT_VERSION: u32 = 17;

/// Complete saved patch: title, nodes, connections, macros and internal bookkeeping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPatch {
    /// Format version; bumped when the schema changes in a backwards-incompatible way.
    pub version: u32,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub nodes: Vec<SavedNode>,
    #[serde(default)]
    pub connections: Vec<SavedConnection>,
    /// Bitmask of generic host parameters P1..P32 that were initialized/automated when the
    /// project was saved. nih-plug restores the parameter values themselves; this mask lets the
    /// loader know that a value equal to the default `0.0` was still explicitly set.
    #[serde(default)]
    pub host_params_touched: u32,
    /// Normalized values of the generic host parameters P1..P32 when the patch was saved. They
    /// are applied explicitly when loading a preset (a preset replaces the whole patch state).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_params_values: Vec<f32>,
    /// Macro controls in display order. Version 1/2 patches without this field get the default
    /// eight macros when restored.
    #[serde(default)]
    pub macros: Vec<SavedMacro>,
    /// Macro-to-parameter assignments (one row per couple macro -> target parameter).
    #[serde(default)]
    pub macro_assignments: Vec<SavedMacroAssignment>,
    /// Next free stable macro identifier (0 when reading an old patch).
    #[serde(default)]
    pub next_macro_id: MacroId,
    /// Next free stable assignment identifier (0 when reading an old patch).
    #[serde(default)]
    pub next_macro_assignment_id: MacroAssignmentId,
}

/// Saved macro definition: stable identifier, display metadata and current normalized value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedMacro {
    pub id: MacroId,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_macro_color")]
    pub color: [u8; 3],
    #[serde(default)]
    pub value: f32,
}

fn default_macro_color() -> [u8; 3] {
    [0, 212, 255]
}

/// Curve of a saved macro assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedMacroCurve {
    #[default]
    Linear,
    Inverted,
}

/// Saved assignment of one macro to one hosted plugin parameter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedMacroAssignment {
    pub id: MacroAssignmentId,
    pub macro_id: MacroId,
    pub node: NodeId,
    pub parameter: ParamId,
    #[serde(default)]
    pub min: f32,
    #[serde(default = "default_one")]
    pub max: f32,
    #[serde(default)]
    pub curve: SavedMacroCurve,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_one() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

/// Role of a saved node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedNodeKind {
    Input,
    Output,
    Plugin,
    Mixer,
    Module,
}

/// Saved node: identity, canvas position, bypass flag and kind-specific payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedNode {
    pub id: NodeId,
    pub kind: SavedNodeKind,
    #[serde(default)]
    pub name: String,
    /// Top-left canvas position `[x, y]`.
    #[serde(default)]
    pub position: [f32; 2],
    #[serde(default)]
    pub bypass: bool,
    /// Present when `kind == Plugin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<SavedPluginNode>,
    /// Present when `kind == Mixer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer: Option<SavedMixerNode>,
    /// Present when `kind == Module`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<SavedModule>,
    /// Present when `kind == Output`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<SavedOutputNode>,
}

/// Saved Output (Sortie) node payload: number of stereo audio outputs sent to the DAW.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedOutputNode {
    /// Number of stereo audio outputs to the DAW (`1..=32`, default 1 for older patches).
    #[serde(default = "default_output_ports")]
    pub ports: usize,
}

fn default_output_ports() -> usize {
    1
}

/// Saved built-in module node payload: module kind, normalized parameters and module-specific
/// configuration (channel filter mask, splitter rules).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedModule {
    /// Stable module identifier (`lfo`, `envelope`, `filter`, `utility`, …).
    #[serde(default)]
    pub kind: String,
    /// Normalized parameter values in descriptor order.
    #[serde(default)]
    pub params: Vec<f32>,
    /// MIDI channel selector filter mask (bit n = channel n+1).
    #[serde(default = "default_channel_mask")]
    pub channel_mask: u16,
    /// MIDI splitter rules for the four rule outputs.
    #[serde(default)]
    pub splitter_rules: Vec<SavedSplitterRule>,
    /// MIDI splitter "reste" output enabled.
    #[serde(default)]
    pub splitter_rest_enabled: bool,
    /// User-visible names of the MIDI splitter outputs (empty = default labels).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub splitter_names: Vec<String>,
    /// Programmable step values (`0..=1`, up to `MODULE_SEQUENCER_MAX_STEPS`) of the step
    /// sequencer. Empty for other modules and older patches (default pattern is used).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sequencer_steps: Vec<f32>,
    /// Wavetable key of the wavetable generator (relative built-in path or absolute user path).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wavetable: String,
    /// Per-operator wavetable keys of the FM Synth module (up to 4; empty for other modules).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fm_wavetables: Vec<String>,
    /// Wavetable module theme color (RGB); absent = default crimson accent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_color: Option<[u8; 3]>,
    /// Sample file path of a Sampler / Granular module (absent/empty = no sample).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sample: String,
    /// Sample slot paths of a Sampler module (up to 8; slot 1 mirrors `sample`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<String>,
}

fn default_channel_mask() -> u16 {
    u16::MAX
}

fn default_127() -> u8 {
    127
}

/// Saved rule of one MIDI splitter output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSplitterRule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub key_min: u8,
    #[serde(default = "default_127")]
    pub key_max: u8,
    #[serde(default)]
    pub velocity_min: u8,
    #[serde(default = "default_127")]
    pub velocity_max: u8,
    #[serde(default = "default_channel_mask")]
    pub channel_mask: u16,
    #[serde(default = "default_true")]
    pub notes: bool,
    #[serde(default = "default_true")]
    pub cc: bool,
    #[serde(default = "default_true")]
    pub pitch_bend: bool,
}

/// Saved plugin node payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPluginNode {
    /// `"VST3"` or `"CLAP"`.
    #[serde(default)]
    pub format: String,
    /// Path of the plugin bundle/binary as chosen by the user.
    pub path: String,
    /// Plugin identifier inside the binary/bundle (VST3 class id, CLAP plugin id).
    #[serde(default)]
    pub plugin_id: String,
    /// Base64-encoded complete plugin state blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Last known audio/MIDI port layout, kept so connections survive when the plugin file is
    /// missing on restore.
    #[serde(default)]
    pub audio_inputs: Vec<usize>,
    #[serde(default)]
    pub audio_outputs: Vec<usize>,
    #[serde(default)]
    pub midi_inputs: usize,
    #[serde(default)]
    pub midi_outputs: usize,
}

/// Saved mixer node payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedMixerNode {
    pub lanes: usize,
    #[serde(default)]
    pub settings: Vec<SavedMixerLane>,
}

/// Saved settings of one mixer lane.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedMixerLane {
    #[serde(default = "default_gain")]
    pub gain: f32,
    #[serde(default)]
    pub pan: f32,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub solo: bool,
}

fn default_gain() -> f32 {
    1.0
}

/// Type of a saved connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedPortType {
    Audio,
    Midi,
}

/// Saved connection from an output port to an input port.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedConnection {
    pub kind: SavedPortType,
    pub from_node: NodeId,
    pub from_port: usize,
    pub to_node: NodeId,
    pub to_port: usize,
    /// Linear gain of the connection (audio only; default unity, 0.0..=4.0).
    #[serde(default = "default_gain")]
    pub gain: f32,
    /// MIDI channel filter of the connection (MIDI only; `1..=16`, absent/None = all channels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midi_channel: Option<u8>,
}

/// Encodes a plugin state blob as base64 for the saved JSON format.
pub fn encode_blob(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decodes a base64 state blob from a saved patch; returns a readable error on bad data.
pub fn decode_blob(text: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|err| format!("blob base64 invalide : {err}"))
}

struct PatchInner {
    patch: Mutex<SavedPatch>,
    shared: Arc<SlotShared>,
    host_params: Arc<HostParamState>,
}

fn lock_patch(mutex: &Mutex<SavedPatch>) -> MutexGuard<'_, SavedPatch> {
    // A poisoned mutex only means a previous access panicked; the data is still usable and this
    // code never runs on the audio thread.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Shared handle to the persisted patch (`#[persist = "graph"]` field of `TogetherParams`).
///
/// The loader updates the stored patch after every graph change. When the DAW asks nih-plug to
/// save the plugin state, [`PersistentField::map`] serializes the latest patch (with the live
/// host-parameter touched mask). When the DAW restores state, [`PersistentField::set`] stores the
/// restored patch and asks the loader thread to apply it (never the audio thread).
#[derive(Clone)]
pub struct PersistedPatch {
    inner: Arc<PatchInner>,
}

impl PersistedPatch {
    pub fn new(
        shared: Arc<SlotShared>,
        host_params: Arc<HostParamState>,
        initial: SavedPatch,
    ) -> Self {
        Self {
            inner: Arc::new(PatchInner {
                patch: Mutex::new(initial),
                shared,
                host_params,
            }),
        }
    }

    /// Fills the host-parameter bookkeeping (touched mask + normalized values) from the live
    /// `HostParamState` before the patch is persisted or exported as a preset.
    fn fill_host_state(&self, patch: &mut SavedPatch) {
        let snapshot = self.inner.host_params.snapshot();
        patch.host_params_touched = self.inner.host_params.touched_mask();
        patch.host_params_values = (0..EXPOSED_PARAMETER_COUNT)
            .map(|index| snapshot.value(index))
            .collect();
    }

    /// Replaces the stored patch from the loader thread without triggering a restore.
    pub fn replace_from_loader(&self, mut patch: SavedPatch) {
        self.fill_host_state(&mut patch);
        let mut guard = lock_patch(&self.inner.patch);
        *guard = patch;
    }

    /// Asks the loader to capture the current state of every live hosted plugin into the
    /// persisted patch (with a short non-blocking-for-audio pause) before a save/export.
    fn refresh_live_states(&self, timeout: Duration) -> bool {
        self.inner.shared.request_capture_states(timeout)
    }

    /// Copy of the currently stored patch with the live host-parameter state. Used by the
    /// preset/export system. The loader state capture must finish in time; otherwise an error is
    /// returned so a preset is never written silently with stale hosted-plugin states.
    pub fn snapshot_checked(&self, timeout: Duration) -> Result<SavedPatch, String> {
        if !self.refresh_live_states(timeout) {
            return Err(tr(
                "Hosted plugin states could not be captured; preset not saved.",
                "L'état des plugins hébergés n'a pas pu être capturé ; preset non enregistré.",
            )
            .to_string());
        }
        let mut patch = lock_patch(&self.inner.patch).clone();
        self.fill_host_state(&mut patch);
        Ok(patch)
    }

    /// Copy of the currently stored patch with the live host-parameter state (tests only; the
    /// DAW save path goes through `PersistentField::map`/`snapshot_ref`, autosave through
    /// `snapshot_checked`).
    #[cfg(test)]
    pub fn snapshot(&self) -> SavedPatch {
        let _ = self.refresh_live_states(Duration::from_millis(500));
        let mut patch = lock_patch(&self.inner.patch).clone();
        self.fill_host_state(&mut patch);
        patch
    }

    /// Simulates nih-plug restoring the persisted field in tests.
    #[cfg(test)]
    pub fn restore_for_test(&self, saved: SavedPatch) {
        <Self as PersistentField<'_, SavedPatch>>::set(self, saved);
    }
}

impl<'de> PersistentField<'de, SavedPatch> for PersistedPatch {
    fn set(&self, new_value: SavedPatch) {
        let has_values = new_value.host_params_values.len() >= EXPOSED_PARAMETER_COUNT;
        {
            let mut guard = lock_patch(&self.inner.patch);
            *guard = new_value.clone();
        }
        // Restore the generic host parameters before the loader rebuilds the graph: a parameter
        // saved at its default 0.0 does not trigger nih-plug's callback, and older project states
        // (format version 1) only carry the touched mask.
        if has_values {
            self.inner.host_params.restore_values_and_touched(
                &new_value.host_params_values,
                new_value.host_params_touched,
            );
        } else {
            self.inner
                .host_params
                .restore_touched_mask(new_value.host_params_touched);
        }
        self.inner.shared.send(LoaderCommand::RestorePatch(new_value));
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&SavedPatch) -> R,
    {
        self.snapshot_ref(f)
    }
}

impl PersistedPatch {
    fn snapshot_ref<F, R>(&self, f: F) -> R
    where
        F: Fn(&SavedPatch) -> R,
    {
        if !self.refresh_live_states(Duration::from_millis(500)) {
            nih_plug::log::warn!(
                "Hosted plugin states could not be captured before saving; using previous blobs"
            );
        }
        let mut patch = lock_patch(&self.inner.patch).clone();
        self.fill_host_state(&mut patch);
        f(&patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_patch_json_round_trips_all_fields_and_base64_blobs() {
        let blob = vec![0u8, 1, 2, 250, 255];
        let patch = SavedPatch {
            version: PATCH_FORMAT_VERSION,
            title: "Mon morceau".to_string(),
            nodes: vec![
                SavedNode {
                    id: 1,
                    kind: SavedNodeKind::Input,
                    name: "Entrée".to_string(),
                    position: [110.0, 36.0],
                    bypass: false,
                    plugin: None,
                    mixer: None,
                    module: None,
                    output: None,
                },
                SavedNode {
                    id: 2,
                    kind: SavedNodeKind::Output,
                    name: "Sortie".to_string(),
                    position: [110.0, 520.0],
                    bypass: false,
                    plugin: None,
                    mixer: None,
                    module: None,
                    output: Some(SavedOutputNode { ports: 4 }),
                },
                SavedNode {
                    id: 3,
                    kind: SavedNodeKind::Plugin,
                    name: "Gain".to_string(),
                    position: [360.0, 70.0],
                    bypass: true,
                    plugin: Some(SavedPluginNode {
                        format: "VST3".to_string(),
                        path: "C:\\Plugins\\gain.vst3".to_string(),
                        plugin_id: "0123456789ABCDEF0123456789ABCDEF".to_string(),
                        state: Some(encode_blob(&blob)),
                        audio_inputs: vec![2],
                        audio_outputs: vec![2],
                        midi_inputs: 1,
                        midi_outputs: 0,
                    }),
                    mixer: None,
                    module: None,
                    output: None,
                },
                SavedNode {
                    id: 4,
                    kind: SavedNodeKind::Mixer,
                    name: "Mixeur 1".to_string(),
                    position: [200.0, 300.0],
                    bypass: false,
                    plugin: None,
                    mixer: Some(SavedMixerNode {
                        lanes: 2,
                        settings: vec![
                            SavedMixerLane {
                                gain: 0.5,
                                pan: -0.25,
                                mute: true,
                                solo: false,
                            },
                            SavedMixerLane {
                                gain: 1.0,
                                pan: 0.0,
                                mute: false,
                                solo: true,
                            },
                        ],
                    }),
                    module: None,
                    output: None,
                },
                SavedNode {
                    id: 5,
                    kind: SavedNodeKind::Module,
                    name: "LFO".to_string(),
                    position: [440.0, 70.0],
                    bypass: false,
                    plugin: None,
                    mixer: None,
                    module: Some(SavedModule {
                        kind: "lfo".to_string(),
                        params: vec![0.0, 1.0, 0.5, 0.0, 0.0, 1.0, 1.0, 0.0],
                        channel_mask: u16::MAX,
                        splitter_rules: Vec::new(),
                        splitter_rest_enabled: false,
                        splitter_names: Vec::new(),
                        sequencer_steps: Vec::new(),
                        wavetable: String::new(),
                        fm_wavetables: Vec::new(),
                        theme_color: None,
                        sample: String::new(),
                        samples: Vec::new(),
                    }),
                    output: None,
                },
            ],
            connections: vec![
                SavedConnection {
                    kind: SavedPortType::Audio,
                    from_node: 1,
                    from_port: 0,
                    to_node: 3,
                    to_port: 0,
                    gain: 0.5,
                    midi_channel: None,
                },
                SavedConnection {
                    kind: SavedPortType::Midi,
                    from_node: 1,
                    from_port: 0,
                    to_node: 3,
                    to_port: 0,
                    gain: 1.0,
                    midi_channel: Some(3),
                },
            ],
            host_params_touched: 0b101,
            host_params_values: vec![0.25, 0.5],
            macros: vec![SavedMacro {
                id: 12,
                name: "Start".to_string(),
                color: [90, 150, 240],
                value: 0.35,
            }],
            macro_assignments: vec![SavedMacroAssignment {
                id: 4,
                macro_id: 12,
                node: 3,
                parameter: 7,
                min: 0.2,
                max: 0.8,
                curve: SavedMacroCurve::Inverted,
                enabled: false,
            }],
            next_macro_id: 13,
            next_macro_assignment_id: 5,
        };
        let json = serde_json::to_string(&patch).expect("serialize patch");
        assert!(
            json.contains(&format!("\"version\":{PATCH_FORMAT_VERSION}")),
            "version field missing: {json}"
        );
        assert!(json.contains("\"module\""), "module payload missing: {json}");
        assert!(
            json.contains("\"output\":{\"ports\":4}"),
            "output ports missing: {json}"
        );
        assert!(json.contains("\"midi_channel\":3"), "MIDI channel filter missing: {json}");
        assert!(json.contains("\"host_params_values\""), "host values missing: {json}");
        assert!(json.contains("\"macro_assignments\""), "macro assignments missing: {json}");
        let encoded = patch
            .nodes
            .iter()
            .find(|node| node.kind == SavedNodeKind::Plugin)
            .and_then(|node| node.plugin.as_ref())
            .and_then(|plugin| plugin.state.as_deref())
            .expect("encoded state");
        assert_eq!(decode_blob(encoded).expect("decode blob"), blob);
        let decoded: SavedPatch = serde_json::from_str(&json).expect("deserialize patch");
        assert_eq!(decoded, patch);
    }

    #[test]
    fn patch_without_optional_fields_still_deserializes() {
        let json = r#"{"version":1,"title":"Ancien","nodes":[{"id":1,"kind":"input"}],"connections":[]}"#;
        let patch: SavedPatch = serde_json::from_str(json).expect("deserialize minimal patch");
        assert_eq!(patch.version, 1);
        assert_eq!(patch.title, "Ancien");
        assert_eq!(patch.nodes.len(), 1);
        assert_eq!(patch.nodes[0].kind, SavedNodeKind::Input);
        assert!(!patch.nodes[0].bypass);
        assert_eq!(patch.host_params_touched, 0);
        assert!(patch.macros.is_empty());
        assert!(patch.macro_assignments.is_empty());
        assert_eq!(patch.next_macro_id, 0);
    }

    #[test]
    fn old_connection_without_gain_defaults_to_unity() {
        let json = r#"{
            "version": 3,
            "connections": [{"kind":"audio","from_node":1,"from_port":0,"to_node":2,"to_port":0}]
        }"#;
        let patch: SavedPatch = serde_json::from_str(json).expect("deserialize old connection");
        assert_eq!(patch.connections.len(), 1);
        assert_eq!(patch.connections[0].gain, 1.0);
    }

    #[test]
    fn saved_macro_assignment_defaults_deserialize_for_partial_entries() {
        let json = r#"{
            "version": 3,
            "macros": [{"id": 1, "name": "Start", "value": 0.5}],
            "macro_assignments": [{"id": 2, "macro_id": 1, "node": 3, "parameter": 7}]
        }"#;
        let patch: SavedPatch = serde_json::from_str(json).expect("deserialize macro patch");
        assert_eq!(patch.macros.len(), 1);
        assert_eq!(patch.macros[0].color, [0, 212, 255]);
        let assignment = &patch.macro_assignments[0];
        assert_eq!(assignment.min, 0.0);
        assert_eq!(assignment.max, 1.0);
        assert_eq!(assignment.curve, SavedMacroCurve::Linear);
        assert!(assignment.enabled);
    }
}
