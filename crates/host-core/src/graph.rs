//! Audio node graph: editable model, cycle-checked connections and compiled execution.
//!
//! The editable [`Graph`] is owned and modified outside the audio thread. [`Graph::compile`]
//! validates it, orders the nodes topologically, preallocates every channel buffer and produces
//! a [`CompiledGraph`] whose [`CompiledGraph::process`] is allocation-free and lock-free.
//!
//! Node types:
//! - `Input`: copies the DAW input channels into its output port;
//! - `Output`: copies its input port into the DAW output channels;
//! - `Plugin`: delegates processing to a [`GraphPluginNode`] (a hosted VST3 or CLAP instance);
//! - `Mixer`: `N` stereo input ports summed into one stereo output port, with per-lane gain, pan,
//!   mute and solo (read lock-free from a shared [`MixerControl`]).
//!
//! Ports are typed ([`PortType::Audio`] / [`PortType::Midi`]). A connection links an output port
//! to an input port of the same type; several connections into one audio input port are summed,
//! and several connections into one MIDI input port are merged in temporal (sample offset) order.
//! The `Input` node forwards the DAW MIDI stream on its MIDI output port and the `Output` node
//! forwards its MIDI input port back to the DAW.

use std::collections::HashMap;
use std::fmt;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use crate::error::HostError;
use crate::i18n::tr;
use crate::instance::{AudioInputBus, AudioOutputBus, ParamId};
use crate::macros::{resolve_node_parameter, CompiledMacros, MacroPlan, NodeMacroContext};
use crate::midi::{push_midi_event_bounded, MidiEvent};
use crate::modules::{
    modulator_source_node, BuiltinModule, ModuleControl, ModuleKind, ModuleProcessContext,
    TransportState, MODULE_MAX_PARAMETERS,
};

/// Maximum number of audio ports on one node (input or output). Supports multi-output
/// instruments such as HALion Sonic (16 buses) and Kontakt (32 buses) with headroom.
pub const MAX_NODE_PORTS: usize = 64;
/// Maximum number of channels in one audio port.
pub const MAX_PORT_CHANNELS: usize = 16;
/// Channel count of the `Input` and `Output` host ports.
pub const HOST_CHANNELS: usize = 2;
/// Maximum number of stereo audio outputs from the `Output` node to the DAW (32 stereo pairs =
/// 64 channels, matching the 64 track channels supported by REAPER).
pub const MAX_OUTPUT_PORTS: usize = 32;
/// Maximum latency accepted from a single hosted plugin (samples). Bounds the memory allocated
/// for graph compensation delay lines if a plugin reports an absurd value.
pub const MAX_LATENCY_SAMPLES: u32 = 1 << 20;
/// Channel count of each mixer lane (stereo) and of the mixer output.
pub const MIXER_CHANNELS: usize = 2;
/// Maximum linear gain applied by a single audio connection (+12 dB).
pub const MAX_CONNECTION_GAIN: f32 = 4.0;
/// Minimum linear gain accepted for a connection (the UI exposes -60 dB above it).
pub const MIN_CONNECTION_GAIN: f32 = 0.0;
/// Maximum number of MIDI events kept per node and per block (preallocated; extra events dropped).
pub const MIDI_BLOCK_CAPACITY: usize = 512;
/// Number of MIDI channels (user-visible channels are `1..=16`, internally `0..=15`).
pub const MIDI_CHANNEL_COUNT: u8 = 16;

/// Identifier of a graph node (stable for the lifetime of the graph).
pub type NodeId = u32;

/// Default identifier of the `Input` (Entrée) node.
pub const INPUT_NODE_ID: NodeId = 1;
/// Default identifier of the `Output` (Sortie) node.
pub const OUTPUT_NODE_ID: NodeId = 2;

/// Type of a port or connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortType {
    Audio,
    Midi,
}

impl PortType {
    pub fn label(self) -> &'static str {
        match self {
            PortType::Audio => "audio",
            PortType::Midi => "MIDI",
        }
    }
}

/// Reference to one port of one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortRef {
    pub node: NodeId,
    pub port: usize,
}

/// A directed connection from an output port to an input port of the same type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Connection {
    pub kind: PortType,
    pub from: PortRef,
    pub to: PortRef,
}

/// Sanitizes a cable gain: finite linear value clamped to `0.0..=4.0` (default unity on NaN).
pub fn sanitize_connection_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(MIN_CONNECTION_GAIN, MAX_CONNECTION_GAIN)
    } else {
        1.0
    }
}

/// Lock-free gain of one audio connection, shared between the UI/loader thread (writer) and the
/// audio thread (reader). The compiled graph ramps towards the new gain over one block.
#[derive(Debug)]
pub struct ConnectionGainControl {
    bits: AtomicU32,
}

impl ConnectionGainControl {
    pub fn new(gain: f32) -> Self {
        Self {
            bits: AtomicU32::new(sanitize_connection_gain(gain).to_bits()),
        }
    }

    pub fn get(&self) -> f32 {
        sanitize_connection_gain(f32::from_bits(self.bits.load(Ordering::Acquire)))
    }

    pub fn set(&self, gain: f32) {
        self.bits
            .store(sanitize_connection_gain(gain).to_bits(), Ordering::Release);
    }
}

/// Sanitizes a MIDI channel filter: `None` (all channels) or `Some(1..=16)`; any other value is
/// treated as no filter.
pub fn sanitize_midi_channel_filter(channel: Option<u8>) -> Option<u8> {
    channel.filter(|channel| (1..=MIDI_CHANNEL_COUNT).contains(channel))
}

/// Lock-free MIDI channel filter of one MIDI connection, shared between the UI/loader thread
/// (writer) and the audio thread (reader). `None` lets every channel through; `Some(n)` keeps
/// only events on the user-visible MIDI channel `n` (`1..=16`, internally channel `n - 1`).
#[derive(Debug)]
pub struct ConnectionMidiFilter {
    /// `0` means all channels; `1..=16` filters on that user-visible MIDI channel.
    channel: AtomicU32,
}

impl ConnectionMidiFilter {
    pub fn new(channel: Option<u8>) -> Self {
        Self {
            channel: AtomicU32::new(
                sanitize_midi_channel_filter(channel)
                    .map(u32::from)
                    .unwrap_or(0),
            ),
        }
    }

    pub fn get(&self) -> Option<u8> {
        let value = self.channel.load(Ordering::Acquire);
        if (1..=u32::from(MIDI_CHANNEL_COUNT)).contains(&value) {
            Some(value as u8)
        } else {
            None
        }
    }

    pub fn set(&self, channel: Option<u8>) {
        let value = sanitize_midi_channel_filter(channel)
            .map(u32::from)
            .unwrap_or(0);
        self.channel.store(value, Ordering::Release);
    }

    /// Whether `event` passes through a connection using this filter.
    pub fn allows(&self, event: &MidiEvent) -> bool {
        match self.get() {
            None => true,
            Some(channel) => event.channel().saturating_add(1) == channel,
        }
    }
}

/// Kind of a graph node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Input,
    Output,
    Plugin,
    Mixer,
    /// Built-in module provided by the host (LFO, envelope, filter, utility, MIDI modules).
    Module,
}

impl NodeKind {
    /// Canonical (English) kind name used for stored default node names.
    pub const fn canonical_label(self) -> &'static str {
        match self {
            NodeKind::Input => "Input",
            NodeKind::Output => "Output",
            NodeKind::Plugin => "Plugin",
            NodeKind::Mixer => "Mixer",
            NodeKind::Module => "Module",
        }
    }

    /// Localized kind label in the active language.
    pub fn label(self) -> &'static str {
        match self {
            NodeKind::Input => tr("Input", "Entrée"),
            NodeKind::Output => tr("Output", "Sortie"),
            NodeKind::Plugin => "Plugin",
            NodeKind::Mixer => tr("Mixer", "Mixeur"),
            NodeKind::Module => "Module",
        }
    }
}

/// Describes how one module parameter is bound to a generic host parameter slot (`P1..P32`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModuleHostBinding {
    pub parameter: ParamId,
    pub host_slot: usize,
    /// Generic host parameter value when the graph was built; a changed host value overrides the
    /// module's own base parameter value.
    pub initial_host_value: f32,
    /// True when the host parameter was already owned by this binding at build time (touched in
    /// the saved patch / host snapshot). Once owned, the host value always wins, even when it
    /// returns to `initial_host_value`.
    pub host_owned: bool,
}

/// Maximum number of mixer lanes whose controls are exposed as parameters/macro targets.
pub const MIXER_PARAMETER_MAX_LANES: usize = 8;
/// Number of exposed parameters per mixer lane (Gain, Pan, Mute, Solo).
pub const MIXER_PARAMETERS_PER_LANE: u32 = 4;
/// Linear gain at the top of a mixer gain parameter (`1.0` = 0 dB, `2.0` = +6 dB).
pub const MIXER_GAIN_MAX: f32 = 2.0;

/// Kind of one exposed mixer lane parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MixerParamKind {
    Gain,
    Pan,
    Mute,
    Solo,
}

impl MixerParamKind {
    pub const ALL: [Self; 4] = [Self::Gain, Self::Pan, Self::Mute, Self::Solo];

    pub const fn index(self) -> u32 {
        match self {
            Self::Gain => 0,
            Self::Pan => 1,
            Self::Mute => 2,
            Self::Solo => 3,
        }
    }

    pub const fn from_index(index: u32) -> Option<Self> {
        match index {
            0 => Some(Self::Gain),
            1 => Some(Self::Pan),
            2 => Some(Self::Mute),
            3 => Some(Self::Solo),
            _ => None,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Gain => "gain",
            Self::Pan => "pan",
            Self::Mute => "mute",
            Self::Solo => "solo",
        }
    }
}

/// Stable parameter id of a mixer lane control (`1..=32` for 8 lanes x 4 parameters). Mixer
/// parameters are exposed in the parameter browser/macro matrix and generic host slots like
/// built-in module parameters.
pub fn mixer_parameter_id(lane: usize, kind: MixerParamKind) -> ParamId {
    (lane as u32) * MIXER_PARAMETERS_PER_LANE + kind.index() + 1
}

/// Decodes a mixer parameter id back to `(lane, kind)`, or `None` for non-mixer ids.
pub fn mixer_parameter_lane_kind(id: ParamId) -> Option<(usize, MixerParamKind)> {
    let zero_based = id.checked_sub(1)?;
    let kind = MixerParamKind::from_index(zero_based % MIXER_PARAMETERS_PER_LANE)?;
    let lane = (zero_based / MIXER_PARAMETERS_PER_LANE) as usize;
    (lane < MIXER_PARAMETER_MAX_LANES).then_some((lane, kind))
}

/// Default normalized value of a mixer lane parameter (gain 0 dB = 0.5, pan center = 0.5,
/// mute/solo off = 0.0).
pub fn mixer_parameter_default_normalized(kind: MixerParamKind) -> f32 {
    match kind {
        MixerParamKind::Gain | MixerParamKind::Pan => 0.5,
        MixerParamKind::Mute | MixerParamKind::Solo => 0.0,
    }
}

/// Normalized `0..=1` value of a mixer lane parameter from its current settings.
pub fn mixer_parameter_from_settings(settings: MixerLaneSettings, kind: MixerParamKind) -> f32 {
    let settings = settings.sanitized();
    match kind {
        MixerParamKind::Gain => (settings.gain / MIXER_GAIN_MAX).clamp(0.0, 1.0),
        MixerParamKind::Pan => ((settings.pan + 1.0) * 0.5).clamp(0.0, 1.0),
        MixerParamKind::Mute => f32::from(settings.mute),
        MixerParamKind::Solo => f32::from(settings.solo),
    }
}

/// Applies a normalized `0..=1` value to one mixer lane parameter.
pub fn mixer_parameter_apply(
    settings: &mut MixerLaneSettings,
    kind: MixerParamKind,
    normalized: f32,
) {
    let normalized = if normalized.is_finite() {
        normalized.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match kind {
        MixerParamKind::Gain => settings.gain = normalized * MIXER_GAIN_MAX,
        MixerParamKind::Pan => settings.pan = normalized * 2.0 - 1.0,
        MixerParamKind::Mute => settings.mute = normalized >= 0.5,
        MixerParamKind::Solo => settings.solo = normalized >= 0.5,
    }
}

/// Human-readable value of a mixer parameter (used for generic host parameter displays and
/// tests; the UI formats localized versions itself).
pub fn mixer_parameter_display(kind: MixerParamKind, normalized: f32) -> String {
    let normalized = if normalized.is_finite() {
        normalized.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match kind {
        MixerParamKind::Gain => {
            let gain = normalized * MIXER_GAIN_MAX;
            if gain <= 0.0001 {
                "-inf dB".to_string()
            } else {
                let db = 20.0 * gain.log10();
                if db.abs() < 0.05 {
                    "0.0 dB".to_string()
                } else if db > 0.0 {
                    format!("+{db:.1} dB")
                } else {
                    format!("{db:.1} dB")
                }
            }
        }
        MixerParamKind::Pan => {
            let pan = normalized * 2.0 - 1.0;
            if pan.abs() < 0.005 {
                "C".to_string()
            } else if pan < 0.0 {
                format!("L {:.0}", -pan * 100.0)
            } else {
                format!("R {:.0}", pan * 100.0)
            }
        }
        MixerParamKind::Mute | MixerParamKind::Solo => {
            if normalized >= 0.5 {
                "On".to_string()
            } else {
                "Off".to_string()
            }
        }
    }
}

/// Describes how one mixer lane parameter is bound to a generic host parameter slot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixerHostBinding {
    pub lane: usize,
    pub kind: MixerParamKind,
    pub host_slot: usize,
    pub initial_host_value: f32,
    pub host_owned: bool,
}

/// Per-lane settings of a mixer node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixerLaneSettings {
    /// Linear gain (`0.0..=4.0`, default `1.0`).
    pub gain: f32,
    /// Balance pan (`-1.0` left .. `0.0` center .. `+1.0` right).
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
}

impl Default for MixerLaneSettings {
    fn default() -> Self {
        Self {
            gain: 1.0,
            pan: 0.0,
            mute: false,
            solo: false,
        }
    }
}

impl MixerLaneSettings {
    /// Sanitizes every field into its valid range.
    pub fn sanitized(self) -> Self {
        Self {
            gain: if self.gain.is_finite() {
                self.gain.clamp(0.0, 4.0)
            } else {
                1.0
            },
            pan: if self.pan.is_finite() {
                self.pan.clamp(-1.0, 1.0)
            } else {
                0.0
            },
            mute: self.mute,
            solo: self.solo,
        }
    }

    /// Left/right linear gains after gain, pan and activation.
    fn channel_gains(self) -> [f32; 2] {
        let s = self.sanitized();
        let left_balance = if s.pan > 0.0 { 1.0 - s.pan } else { 1.0 };
        let right_balance = if s.pan < 0.0 { 1.0 + s.pan } else { 1.0 };
        [s.gain * left_balance, s.gain * right_balance]
    }
}

struct MixerLaneAtomics {
    gain_bits: AtomicU32,
    pan_bits: AtomicU32,
    mute: AtomicBool,
    solo: AtomicBool,
    /// Peak level of the lane during the last processed block (linear, `0.0..`).
    meter_bits: AtomicU32,
}

/// Lock-free mixer lane settings shared between the user interface / loader thread (writers) and
/// the compiled graph (reader on the audio thread).
pub struct MixerControl {
    lanes: Vec<MixerLaneAtomics>,
}

impl fmt::Debug for MixerControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lanes: Vec<MixerLaneSettings> = (0..self.lanes.len()).map(|lane| self.lane(lane)).collect();
        f.debug_struct("MixerControl").field("lanes", &lanes).finish()
    }
}

impl MixerControl {
    /// Creates a mixer control with `lanes` lanes at their default settings.
    pub fn new(lanes: usize) -> Self {
        Self::with_lanes((0..lanes).map(|_| MixerLaneSettings::default()))
    }

    /// Creates a mixer control initialized from `settings`.
    pub fn with_lanes(settings: impl IntoIterator<Item = MixerLaneSettings>) -> Self {
        Self {
            lanes: settings
                .into_iter()
                .map(|settings| {
                    let settings = settings.sanitized();
                    MixerLaneAtomics {
                        gain_bits: AtomicU32::new(settings.gain.to_bits()),
                        pan_bits: AtomicU32::new(settings.pan.to_bits()),
                        mute: AtomicBool::new(settings.mute),
                        solo: AtomicBool::new(settings.solo),
                        meter_bits: AtomicU32::new(0.0f32.to_bits()),
                    }
                })
                .collect(),
        }
    }

    pub fn lane_count(&self) -> usize {
        self.lanes.len()
    }

    /// Current settings of `lane` (defaults if `lane` is out of range).
    pub fn lane(&self, lane: usize) -> MixerLaneSettings {
        let Some(entry) = self.lanes.get(lane) else {
            return MixerLaneSettings::default();
        };
        MixerLaneSettings {
            gain: f32::from_bits(entry.gain_bits.load(Ordering::Acquire)),
            pan: f32::from_bits(entry.pan_bits.load(Ordering::Acquire)),
            mute: entry.mute.load(Ordering::Acquire),
            solo: entry.solo.load(Ordering::Acquire),
        }
        .sanitized()
    }

    /// Updates `lane` atomically (lock-free; safe from the UI thread while audio is processing).
    pub fn set_lane(&self, lane: usize, settings: MixerLaneSettings) {
        let Some(entry) = self.lanes.get(lane) else {
            return;
        };
        let settings = settings.sanitized();
        entry
            .gain_bits
            .store(settings.gain.to_bits(), Ordering::Release);
        entry
            .pan_bits
            .store(settings.pan.to_bits(), Ordering::Release);
        entry.mute.store(settings.mute, Ordering::Release);
        entry.solo.store(settings.solo, Ordering::Release);
    }

    /// Peak level (linear) measured on `lane` during the last processed block (`0.0` if no
    /// block has been processed yet or `lane` is out of range). Lock-free: safe from the UI thread.
    pub fn meter(&self, lane: usize) -> f32 {
        let Some(entry) = self.lanes.get(lane) else {
            return 0.0;
        };
        let value = f32::from_bits(entry.meter_bits.load(Ordering::Relaxed));
        if value.is_finite() && value >= 0.0 {
            value
        } else {
            0.0
        }
    }

    /// Audio thread: stores the block peak of `lane` for level meters (single atomic store).
    fn set_meter(&self, lane: usize, peak: f32) {
        if let Some(entry) = self.lanes.get(lane) {
            entry
                .meter_bits
                .store(sanitize(peak.abs()).to_bits(), Ordering::Relaxed);
        }
    }

    /// Replaces every lane setting from `settings` (missing lanes keep their defaults).
    pub fn set_all(&self, settings: &[MixerLaneSettings]) {
        for (lane, entry) in self.lanes.iter().enumerate() {
            let value = settings
                .get(lane)
                .copied()
                .unwrap_or_default()
                .sanitized();
            entry
                .gain_bits
                .store(value.gain.to_bits(), Ordering::Release);
            entry
                .pan_bits
                .store(value.pan.to_bits(), Ordering::Release);
            entry.mute.store(value.mute, Ordering::Release);
            entry.solo.store(value.solo, Ordering::Release);
        }
    }

    /// Computes the effective left/right gains of every lane for this block.
    ///
    /// `mute` silences a lane; when at least one lane is soloed, only soloed lanes are audible.
    fn effective_gains(&self, out: &mut [[f32; 2]]) {
        let lanes = self.lanes.len().min(out.len());
        let mut any_solo = false;
        for entry in self.lanes.iter().take(lanes) {
            any_solo |= entry.solo.load(Ordering::Acquire);
        }
        for (lane, slot) in out.iter_mut().enumerate().take(lanes) {
            let settings = self.lane(lane);
            let audible = !settings.mute && (!any_solo || settings.solo);
            *slot = if audible {
                settings.channel_gains()
            } else {
                [0.0, 0.0]
            };
        }
    }
}

/// Description of one node in the editable graph.
#[derive(Debug, Clone)]
pub struct GraphNode {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    /// Channel count of each audio input port.
    pub audio_inputs: Vec<usize>,
    /// Channel count of each audio output port.
    pub audio_outputs: Vec<usize>,
    /// Number of MIDI input ports (none are available yet; milestone 7).
    pub midi_inputs: usize,
    /// Number of MIDI output ports (none are available yet; milestone 7).
    pub midi_outputs: usize,
    /// Shared lane controls for mixer nodes (required when `kind == Mixer`).
    pub mixer: Option<Arc<MixerControl>>,
    /// Built-in module kind (required when `kind == Module`).
    pub module_kind: Option<ModuleKind>,
}

impl GraphNode {
    /// The `Input` (Entrée) node: one stereo main audio output port, one stereo sidechain audio
    /// output port (DAW auxiliary input bus) and one MIDI output port fed by the DAW.
    pub fn input(id: NodeId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            kind: NodeKind::Input,
            audio_inputs: Vec::new(),
            audio_outputs: vec![HOST_CHANNELS, HOST_CHANNELS],
            midi_inputs: 0,
            midi_outputs: 1,
            mixer: None,
            module_kind: None,
        }
    }

    /// The `Output` (Sortie) node: one stereo audio input port sent to the DAW output and one
    /// MIDI input port sent back to the DAW.
    pub fn output(id: NodeId, name: impl Into<String>) -> Self {
        Self::output_with_ports(id, name, 1)
    }

    /// The `Output` (Sortie) node with `ports` stereo audio input ports: port `i` is sent to the
    /// `i`-th stereo output pair of the host plugin towards the DAW. Clamped to
    /// `1..=MAX_OUTPUT_PORTS`.
    pub fn output_with_ports(id: NodeId, name: impl Into<String>, ports: usize) -> Self {
        let ports = ports.clamp(1, MAX_OUTPUT_PORTS);
        Self {
            id,
            name: name.into(),
            kind: NodeKind::Output,
            audio_inputs: vec![HOST_CHANNELS; ports],
            audio_outputs: Vec::new(),
            midi_inputs: 1,
            midi_outputs: 0,
            mixer: None,
            module_kind: None,
        }
    }

    /// A `Plugin` node with the plugin's audio buses (one port per bus).
    pub fn plugin(
        id: NodeId,
        name: impl Into<String>,
        audio_inputs: Vec<usize>,
        audio_outputs: Vec<usize>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            kind: NodeKind::Plugin,
            audio_inputs,
            audio_outputs,
            midi_inputs: 0,
            midi_outputs: 0,
            mixer: None,
            module_kind: None,
        }
    }

    /// Sets the number of MIDI input and output ports of this node (used for plugin nodes).
    pub fn with_midi_ports(mut self, midi_inputs: usize, midi_outputs: usize) -> Self {
        self.midi_inputs = midi_inputs;
        self.midi_outputs = midi_outputs;
        self
    }

    /// A `Mixer` node with `control.lane_count()` stereo input ports and one stereo output.
    pub fn mixer(id: NodeId, name: impl Into<String>, control: Arc<MixerControl>) -> Self {
        let lanes = control.lane_count();
        Self {
            id,
            name: name.into(),
            kind: NodeKind::Mixer,
            audio_inputs: vec![MIXER_CHANNELS; lanes],
            audio_outputs: vec![MIXER_CHANNELS],
            midi_inputs: 0,
            midi_outputs: 0,
            mixer: Some(control),
            module_kind: None,
        }
    }

    /// A built-in `Module` node with the port layout declared by `kind`.
    pub fn module(id: NodeId, name: impl Into<String>, kind: ModuleKind) -> Self {
        let ports = kind.ports();
        Self {
            id,
            name: name.into(),
            kind: NodeKind::Module,
            audio_inputs: ports.audio_inputs.to_vec(),
            audio_outputs: ports.audio_outputs.to_vec(),
            midi_inputs: ports.midi_inputs,
            midi_outputs: ports.midi_outputs,
            mixer: None,
            module_kind: Some(kind),
        }
    }
}

/// Errors returned by graph edition and compilation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    UnknownNode(NodeId),
    UnknownPort {
        node: NodeId,
        port: usize,
        kind: PortType,
        input: bool,
    },
    /// A MIDI port was requested on a node that exposes no MIDI ports.
    MidiUnavailable,
    TypeMismatch {
        from: PortType,
        to: PortType,
    },
    DuplicateConnection,
    ConnectionNotFound,
    /// Adding the connection would create a cycle; `nodes` lists the cycle in order.
    Cycle { nodes: Vec<NodeId> },
    DuplicateNode(NodeId),
    ProtectedNode(&'static str),
    MissingInputNode,
    MissingOutputNode,
    MultipleInputNodes,
    MultipleOutputNodes,
    InvalidNode {
        node: NodeId,
        detail: String,
    },
    MissingProcessor(NodeId),
    MissingModuleProcessor(NodeId),
    InvalidBlockSize(usize),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphError::UnknownNode(id) => {
                write!(f, "{}", crate::tr_fmt!("unknown node {id}", "nœud {id} inconnu"))
            }
            GraphError::UnknownPort {
                node,
                port,
                kind,
                input,
            } => {
                let kind_label = kind.label();
                let direction = if *input {
                    tr("input", "d'entrée")
                } else {
                    tr("output", "de sortie")
                };
                write!(
                    f,
                    "{}",
                    crate::tr_fmt!(
                        "missing {kind_label} {direction} port #{port} on node {node}",
                        "port {kind_label} {direction} n°{port} inexistant sur le nœud {node}"
                    )
                )
            }
            GraphError::MidiUnavailable => {
                write!(f, "{}", tr("this node has no MIDI port", "ce nœud n'a pas de port MIDI"))
            }
            GraphError::TypeMismatch { from, to } => write!(
                f,
                "{}",
                crate::tr_fmt!(
                    "incompatible port types: {from_label} to {to_label}",
                    "types de ports incompatibles : {from_label} vers {to_label}",
                    from_label = from.label(),
                    to_label = to.label()
                )
            ),
            GraphError::DuplicateConnection => {
                write!(f, "{}", tr("this connection already exists", "cette connexion existe déjà"))
            }
            GraphError::ConnectionNotFound => {
                write!(f, "{}", tr("connection not found", "connexion introuvable"))
            }
            GraphError::Cycle { nodes } => {
                write!(f, "{}", tr("cycle detected: ", "cycle détecté : "))?;
                for (index, node) in nodes.iter().enumerate() {
                    if index > 0 {
                        write!(f, " → ")?;
                    }
                    write!(f, "{node}")?;
                }
                Ok(())
            }
            GraphError::DuplicateNode(id) => write!(
                f,
                "{}",
                crate::tr_fmt!("node id {id} already used", "identifiant de nœud {id} déjà utilisé")
            ),
            GraphError::ProtectedNode(what) => write!(
                f,
                "{}",
                crate::tr_fmt!(
                    "node {what} cannot be deleted",
                    "le nœud {what} ne peut pas être supprimé"
                )
            ),
            GraphError::MissingInputNode => write!(
                f,
                "{}",
                tr("no Input node in the graph", "aucun nœud Entrée dans le graphe")
            ),
            GraphError::MissingOutputNode => write!(
                f,
                "{}",
                tr("no Output node in the graph", "aucun nœud Sortie dans le graphe")
            ),
            GraphError::MultipleInputNodes => write!(
                f,
                "{}",
                tr("multiple Input nodes in the graph", "plusieurs nœuds Entrée dans le graphe")
            ),
            GraphError::MultipleOutputNodes => write!(
                f,
                "{}",
                tr("multiple Output nodes in the graph", "plusieurs nœuds Sortie dans le graphe")
            ),
            GraphError::InvalidNode { node, detail } => write!(
                f,
                "{}",
                crate::tr_fmt!("invalid node {node}: {detail}", "nœud {node} invalide : {detail}")
            ),
            GraphError::MissingProcessor(id) => write!(
                f,
                "{}",
                crate::tr_fmt!(
                    "no processor provided for plugin node {id}",
                    "aucun processeur fourni pour le nœud plugin {id}"
                )
            ),
            GraphError::MissingModuleProcessor(id) => write!(
                f,
                "{}",
                crate::tr_fmt!(
                    "no module provided for module node {id}",
                    "aucun module fourni pour le nœud module {id}"
                )
            ),
            GraphError::InvalidBlockSize(size) => write!(
                f,
                "{}",
                crate::tr_fmt!(
                    "invalid maximum block size ({size})",
                    "taille de bloc maximale invalide ({size})"
                )
            ),
        }
    }
}

impl std::error::Error for GraphError {}

/// Editable node graph (owned and modified outside the audio thread).
#[derive(Debug, Clone)]
pub struct Graph {
    nodes: Vec<GraphNode>,
    connections: Vec<Connection>,
    /// Shared per-connection gain controls (missing entries mean unity gain).
    connection_gains: HashMap<Connection, Arc<ConnectionGainControl>>,
    /// Shared per-MIDI-connection channel filters (missing entries mean all channels).
    connection_midi_filters: HashMap<Connection, Arc<ConnectionMidiFilter>>,
}

impl Default for Graph {
    fn default() -> Self {
        Self::new()
    }
}

impl Graph {
    /// Creates an empty graph.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            connections: Vec::new(),
            connection_gains: HashMap::new(),
            connection_midi_filters: HashMap::new(),
        }
    }

    /// Creates the default pass-through graph: `Input` → `Output`.
    pub fn default_patch() -> Self {
        let mut graph = Self::new();
        let _ = graph.add_node(GraphNode::input(
            INPUT_NODE_ID,
            NodeKind::Input.canonical_label(),
        ));
        let _ = graph.add_node(GraphNode::output(
            OUTPUT_NODE_ID,
            NodeKind::Output.canonical_label(),
        ));
        let _ = graph.connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        graph
    }

    pub fn nodes(&self) -> &[GraphNode] {
        &self.nodes
    }

    pub fn connections(&self) -> &[Connection] {
        &self.connections
    }

    pub fn node(&self, id: NodeId) -> Option<&GraphNode> {
        self.nodes.iter().find(|node| node.id == id)
    }

    /// Adds a node; its identifier must not be used yet.
    pub fn add_node(&mut self, node: GraphNode) -> Result<(), GraphError> {
        if self.nodes.iter().any(|existing| existing.id == node.id) {
            return Err(GraphError::DuplicateNode(node.id));
        }
        self.nodes.push(node);
        Ok(())
    }

    /// Removes a node and every connection attached to it.
    ///
    /// The `Input` and `Output` nodes cannot be removed.
    pub fn remove_node(&mut self, id: NodeId) -> Result<(), GraphError> {
        let node = self
            .nodes
            .iter()
            .find(|node| node.id == id)
            .ok_or(GraphError::UnknownNode(id))?;
        match node.kind {
            NodeKind::Input => return Err(GraphError::ProtectedNode(NodeKind::Input.label())),
            NodeKind::Output => return Err(GraphError::ProtectedNode(NodeKind::Output.label())),
            NodeKind::Plugin | NodeKind::Mixer | NodeKind::Module => {}
        }
        self.nodes.retain(|node| node.id != id);
        let removed: Vec<Connection> = self
            .connections
            .iter()
            .copied()
            .filter(|connection| connection.from.node == id || connection.to.node == id)
            .collect();
        self.connections
            .retain(|connection| connection.from.node != id && connection.to.node != id);
        for connection in removed {
            self.connection_gains.remove(&connection);
            self.connection_midi_filters.remove(&connection);
        }
        Ok(())
    }

    /// Validates that `port` exists on node `node` for direction `input` and type `kind`.
    fn validate_port(
        &self,
        node: NodeId,
        port: usize,
        kind: PortType,
        input: bool,
    ) -> Result<(), GraphError> {
        let graph_node = self.node(node).ok_or(GraphError::UnknownNode(node))?;
        let exists = match kind {
            PortType::Audio => {
                let ports = if input {
                    &graph_node.audio_inputs
                } else {
                    &graph_node.audio_outputs
                };
                port < ports.len()
            }
            PortType::Midi => {
                let count = if input {
                    graph_node.midi_inputs
                } else {
                    graph_node.midi_outputs
                };
                port < count
            }
        };
        if exists {
            Ok(())
        } else if kind == PortType::Midi && graph_node.midi_inputs + graph_node.midi_outputs == 0
        {
            Err(GraphError::MidiUnavailable)
        } else {
            Err(GraphError::UnknownPort {
                node,
                port,
                kind,
                input,
            })
        }
    }

    /// Finds a directed path from `start` to `target` following existing node-level edges.
    /// Returns the node sequence `[start, ..., target]`.
    fn find_path(&self, start: NodeId, target: NodeId) -> Option<Vec<NodeId>> {
        no_std_alloc_path(self, start, target)
    }

    /// Connects an output port to an input port of the same type.
    ///
    /// Refuses unknown nodes/ports, type mismatches, duplicate connections and any connection
    /// that would create a cycle (the graph is left unchanged on error).
    pub fn connect(
        &mut self,
        from: PortRef,
        to: PortRef,
        kind: PortType,
    ) -> Result<(), GraphError> {
        self.connect_with_gain_control(from, to, kind, None)
    }

    /// Connects an output port to an input port and uses `gain_control` as the live cable gain
    /// (a unity control is created when `None`). The control is shared with the compiled graph,
    /// so changing it afterwards never requires recompiling or locking on the audio thread.
    pub fn connect_with_gain_control(
        &mut self,
        from: PortRef,
        to: PortRef,
        kind: PortType,
        gain_control: Option<Arc<ConnectionGainControl>>,
    ) -> Result<(), GraphError> {
        self.connect_with_controls(from, to, kind, gain_control, None)
    }

    /// Connects an output port to an input port with optional live gain and MIDI channel filter
    /// controls (each shared with the compiled graph and updated lock-free without recompiling).
    /// `midi_filter` only applies to MIDI connections; `None` lets all channels through.
    pub fn connect_with_controls(
        &mut self,
        from: PortRef,
        to: PortRef,
        kind: PortType,
        gain_control: Option<Arc<ConnectionGainControl>>,
        midi_filter: Option<Arc<ConnectionMidiFilter>>,
    ) -> Result<(), GraphError> {
        self.validate_port(from.node, from.port, kind, false)?;
        self.validate_port(to.node, to.port, kind, true)?;
        let connection = Connection { kind, from, to };
        if self.connections.contains(&connection) {
            return Err(GraphError::DuplicateConnection);
        }
        // Adding `from.node -> to.node` creates a cycle iff `from.node` is already reachable from
        // `to.node` (including `from.node == to.node`).
        if from.node == to.node {
            return Err(GraphError::Cycle {
                nodes: vec![from.node, to.node],
            });
        }
        if let Some(path) = self.find_path(to.node, from.node) {
            let mut cycle = Vec::with_capacity(path.len() + 1);
            cycle.push(from.node);
            cycle.extend(path.into_iter().take_while(|&node| node != from.node));
            cycle.push(from.node);
            return Err(GraphError::Cycle { nodes: cycle });
        }
        self.connection_gains.insert(
            connection,
            gain_control.unwrap_or_else(|| Arc::new(ConnectionGainControl::new(1.0))),
        );
        if kind == PortType::Midi {
            self.connection_midi_filters.insert(
                connection,
                midi_filter.unwrap_or_else(|| Arc::new(ConnectionMidiFilter::new(None))),
            );
        }
        self.connections.push(connection);
        Ok(())
    }

    /// Removes the given connection.
    pub fn disconnect(
        &mut self,
        from: PortRef,
        to: PortRef,
        kind: PortType,
    ) -> Result<(), GraphError> {
        let connection = Connection { kind, from, to };
        let position = self
            .connections
            .iter()
            .position(|existing| *existing == connection)
            .ok_or(GraphError::ConnectionNotFound)?;
        self.connections.remove(position);
        self.connection_gains.remove(&connection);
        self.connection_midi_filters.remove(&connection);
        Ok(())
    }

    /// Topological order including implicit edges (used to run modulator modules before the
    /// nodes whose parameters they modulate).
    ///
    /// Kahn's algorithm with a deterministic tie-break on node order; returns
    /// [`GraphError::Cycle`] if the graph contains a cycle.
    pub fn topological_order_with_edges(
        &self,
        extra_edges: &[(NodeId, NodeId)],
    ) -> Result<Vec<usize>, GraphError> {
        let count = self.nodes.len();
        let mut indegree = vec![0usize; count];
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); count];
        let index_of = |id: NodeId| self.nodes.iter().position(|node| node.id == id);
        for connection in &self.connections {
            let (Some(from), Some(to)) = (index_of(connection.from.node), index_of(connection.to.node))
            else {
                return Err(GraphError::UnknownNode(if index_of(connection.from.node).is_none() {
                    connection.from.node
                } else {
                    connection.to.node
                }));
            };
            if from == to {
                return Err(GraphError::Cycle {
                    nodes: vec![connection.from.node, connection.to.node],
                });
            }
            if !adjacency[from].contains(&to) {
                adjacency[from].push(to);
                indegree[to] += 1;
            }
        }
        for &(from_id, to_id) in extra_edges {
            let (Some(from), Some(to)) = (index_of(from_id), index_of(to_id)) else {
                return Err(GraphError::UnknownNode(if index_of(from_id).is_none() {
                    from_id
                } else {
                    to_id
                }));
            };
            if from == to {
                return Err(GraphError::Cycle {
                    nodes: vec![from_id, to_id],
                });
            }
            if !adjacency[from].contains(&to) {
                adjacency[from].push(to);
                indegree[to] += 1;
            }
        }
        let mut ready: Vec<usize> = (0..count).filter(|&i| indegree[i] == 0).collect();
        let mut order = Vec::with_capacity(count);
        while let Some(&next) = ready.first() {
            ready.remove(0);
            order.push(next);
            for &successor in &adjacency[next] {
                indegree[successor] -= 1;
                if indegree[successor] == 0 {
                    ready.push(successor);
                    ready.sort_unstable();
                }
            }
        }
        if order.len() != count {
            let remaining: Vec<NodeId> = (0..count)
                .filter(|&i| indegree[i] > 0)
                .map(|i| self.nodes[i].id)
                .collect();
            let mut nodes = remaining.clone();
            if let Some(&first) = nodes.first() {
                nodes.push(first);
            }
            return Err(GraphError::Cycle { nodes });
        }
        Ok(order)
    }

    /// Validates the graph, allocates all audio buffers and produces a [`CompiledGraph`].
    ///
    /// `processors` must contain one [`GraphPluginNode`] for every `Plugin` node; the used
    /// processors are removed from the map. Must not be called on the audio thread.
    pub fn compile(
        &self,
        max_block_size: usize,
        processors: &mut HashMap<NodeId, Box<dyn GraphPluginNode>>,
    ) -> Result<CompiledGraph, GraphError> {
        self.compile_with_macros(max_block_size, processors, MacroPlan::default())
    }

    /// Validates the graph and compiles it together with a macro modulation plan. The macro
    /// assignment table is compiled here (off the audio thread) and published as part of the
    /// compiled graph.
    pub fn compile_with_macros(
        &self,
        max_block_size: usize,
        processors: &mut HashMap<NodeId, Box<dyn GraphPluginNode>>,
        macro_plan: MacroPlan,
    ) -> Result<CompiledGraph, GraphError> {
        let mut modules = HashMap::new();
        let no_bindings = HashMap::new();
        self.compile_with_modules(
            max_block_size,
            48_000.0,
            processors,
            &mut modules,
            &no_bindings,
            macro_plan,
        )
    }

    /// Compiles the graph including built-in module processors and generic host-parameter
    /// bindings for module parameters.
    #[allow(clippy::too_many_arguments)]
    pub fn compile_with_modules(
        &self,
        max_block_size: usize,
        sample_rate: f64,
        processors: &mut HashMap<NodeId, Box<dyn GraphPluginNode>>,
        modules: &mut HashMap<NodeId, Box<dyn BuiltinModule>>,
        module_host_bindings: &HashMap<NodeId, Vec<ModuleHostBinding>>,
        macro_plan: MacroPlan,
    ) -> Result<CompiledGraph, GraphError> {
        self.compile_with_modules_and_mixer(
            max_block_size,
            sample_rate,
            processors,
            modules,
            module_host_bindings,
            &HashMap::new(),
            macro_plan,
        )
    }

    /// Same as [`Graph::compile_with_modules`] plus generic host-parameter bindings for mixer
    /// lane parameters.
    #[allow(clippy::too_many_arguments)]
    pub fn compile_with_modules_and_mixer(
        &self,
        max_block_size: usize,
        sample_rate: f64,
        processors: &mut HashMap<NodeId, Box<dyn GraphPluginNode>>,
        modules: &mut HashMap<NodeId, Box<dyn BuiltinModule>>,
        module_host_bindings: &HashMap<NodeId, Vec<ModuleHostBinding>>,
        mixer_host_bindings: &HashMap<NodeId, Vec<MixerHostBinding>>,
        macro_plan: MacroPlan,
    ) -> Result<CompiledGraph, GraphError> {
        if max_block_size == 0 {
            return Err(GraphError::InvalidBlockSize(max_block_size));
        }
        let input_nodes: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.kind == NodeKind::Input)
            .map(|(index, _)| index)
            .collect();
        let output_nodes: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.kind == NodeKind::Output)
            .map(|(index, _)| index)
            .collect();
        match input_nodes.len() {
            0 => return Err(GraphError::MissingInputNode),
            1 => {}
            _ => return Err(GraphError::MultipleInputNodes),
        }
        match output_nodes.len() {
            0 => return Err(GraphError::MissingOutputNode),
            1 => {}
            _ => return Err(GraphError::MultipleOutputNodes),
        }

        // Validate node layouts and every connection before consuming any processor.
        for node in &self.nodes {
            let invalid = |detail: &str| GraphError::InvalidNode {
                node: node.id,
                detail: detail.to_string(),
            };
            if node.audio_inputs.len() > MAX_NODE_PORTS || node.audio_outputs.len() > MAX_NODE_PORTS
            {
                return Err(invalid(tr("too many audio ports", "trop de ports audio")));
            }
            if node.midi_inputs > MAX_NODE_PORTS || node.midi_outputs > MAX_NODE_PORTS {
                return Err(invalid(tr("too many MIDI ports", "trop de ports MIDI")));
            }
            for &channels in node
                .audio_inputs
                .iter()
                .chain(node.audio_outputs.iter())
            {
                if channels == 0 || channels > MAX_PORT_CHANNELS {
                    return Err(invalid(tr(
                        "invalid channel count per port (expected 1..=16)",
                        "nombre de canaux par port invalide (1..=16 attendu)",
                    )));
                }
            }
            match node.kind {
                NodeKind::Input => {
                    if !node.audio_inputs.is_empty() || node.audio_outputs.is_empty() {
                        return Err(invalid(tr(
                            "the Input node only has audio outputs",
                            "le nœud Entrée a seulement des sorties audio",
                        )));
                    }
                }
                NodeKind::Output => {
                    if !node.audio_outputs.is_empty() || node.audio_inputs.is_empty() {
                        return Err(invalid(tr(
                            "the Output node only has audio inputs",
                            "le nœud Sortie a seulement des entrées audio",
                        )));
                    }
                    if node.audio_inputs.len() > MAX_OUTPUT_PORTS {
                        return Err(invalid(tr(
                            "too many stereo audio outputs to the DAW (maximum 32)",
                            "trop de sorties audio stéréo vers le DAW (32 maximum)",
                        )));
                    }
                    if node
                        .audio_inputs
                        .iter()
                        .any(|&channels| channels != HOST_CHANNELS)
                    {
                        return Err(invalid(tr(
                            "the Output node only accepts stereo audio outputs",
                            "le nœud Sortie n'accepte que des sorties audio stéréo",
                        )));
                    }
                }
                NodeKind::Mixer => {
                    let Some(control) = &node.mixer else {
                        return Err(invalid(tr(
                            "mixer without lane settings",
                            "mixeur sans réglages de voies",
                        )));
                    };
                    let lanes = control.lane_count();
                    if lanes == 0 || lanes > MAX_NODE_PORTS {
                        return Err(invalid(tr(
                            "invalid mixer lane count",
                            "nombre de voies du mixeur invalide",
                        )));
                    }
                    if node.audio_inputs != vec![MIXER_CHANNELS; lanes]
                        || node.audio_outputs != vec![MIXER_CHANNELS]
                    {
                        return Err(invalid(tr(
                            "inconsistent mixer ports",
                            "ports du mixeur incohérents",
                        )));
                    }
                }
                NodeKind::Plugin => {
                    if !processors.contains_key(&node.id) {
                        return Err(GraphError::MissingProcessor(node.id));
                    }
                }
                NodeKind::Module => {
                    let Some(kind) = node.module_kind else {
                        return Err(invalid(tr("module without a type", "module sans type")));
                    };
                    let Some(processor) = modules.get(&node.id) else {
                        return Err(GraphError::MissingModuleProcessor(node.id));
                    };
                    if processor.kind() != kind {
                        return Err(invalid(tr(
                            "module processor type does not match the node type",
                            "type du processeur de module incohérent avec le nœud",
                        )));
                    }
                    let ports = kind.ports();
                    if node.audio_inputs != ports.audio_inputs
                        || node.audio_outputs != ports.audio_outputs
                        || node.midi_inputs != ports.midi_inputs
                        || node.midi_outputs != ports.midi_outputs
                    {
                        return Err(invalid(tr(
                            "inconsistent module ports",
                            "ports du module incohérents",
                        )));
                    }
                }
            }
        }
        for connection in &self.connections {
            self.validate_port(connection.from.node, connection.from.port, connection.kind, false)?;
            self.validate_port(connection.to.node, connection.to.port, connection.kind, true)?;
        }

        // Implicit ordering edges: modulator module nodes must be processed before any node whose
        // parameters they modulate so their atomic output is fresh for this block.
        let mut modulation_edges: Vec<(NodeId, NodeId)> = Vec::new();
        for assignment in &macro_plan.assignments {
            if let Some(source_node) = modulator_source_node(assignment.macro_id) {
                let source_ok = self.node(source_node).is_some_and(|node| {
                    node.kind == NodeKind::Module
                        && node.module_kind.is_some_and(ModuleKind::is_modulator)
                });
                if source_ok
                    && source_node != assignment.node
                    && self.node(assignment.node).is_some()
                    && !modulation_edges.contains(&(source_node, assignment.node))
                {
                    modulation_edges.push((source_node, assignment.node));
                }
            }
        }
        // Built-in modules exposing a MIDI input fall back to the DAW MIDI stream from the Input
        // node when they have no explicit incoming MIDI cable. This lets modulators (for example
        // an ADSR assigned to a Wavetable Level) and generators work immediately, while explicit
        // connections keep full control of the routing.
        if let Some(input_id) = self
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Input)
            .map(|node| node.id)
        {
            for node in &self.nodes {
                if node.kind != NodeKind::Module || node.midi_inputs == 0 || node.id == input_id {
                    continue;
                }
                let has_explicit = self.connections.iter().any(|connection| {
                    connection.kind == PortType::Midi
                        && connection.to.node == node.id
                        && connection.to.port == 0
                });
                if !has_explicit && !modulation_edges.contains(&(input_id, node.id)) {
                    modulation_edges.push((input_id, node.id));
                }
            }
        }
        let topo = self.topological_order_with_edges(&modulation_edges)?;
        let compiled_index_of: HashMap<NodeId, usize> = topo
            .iter()
            .enumerate()
            .map(|(compiled, &graph_index)| (self.nodes[graph_index].id, compiled))
            .collect();

        // First pass: allocate buffers and compiled nodes in topological order.
        let mut nodes = Vec::with_capacity(topo.len());
        let mut input_buffers: Vec<Vec<f32>> = Vec::new();
        let mut output_buffers: Vec<Vec<f32>> = Vec::new();
        let mut input_node_index = 0usize;
        let mut output_node_index = 0usize;
        for (compiled_index, &graph_index) in topo.iter().enumerate() {
            let node = &self.nodes[graph_index];
            if node.kind == NodeKind::Input {
                input_node_index = compiled_index;
            } else if node.kind == NodeKind::Output {
                output_node_index = compiled_index;
            }
            let mut input_port_offsets = Vec::with_capacity(node.audio_inputs.len());
            let mut offset = 0usize;
            for &channels in &node.audio_inputs {
                input_port_offsets.push(offset);
                offset += channels;
            }
            let input_channel_count = offset;
            let mut output_port_offsets = Vec::with_capacity(node.audio_outputs.len());
            let mut out_offset = 0usize;
            for &channels in &node.audio_outputs {
                output_port_offsets.push(out_offset);
                out_offset += channels;
            }
            let output_channel_count = out_offset;

            let input_start = input_buffers.len();
            for _ in 0..input_channel_count {
                input_buffers.push(vec![0.0f32; max_block_size]);
            }
            let output_start = output_buffers.len();
            for _ in 0..output_channel_count {
                output_buffers.push(vec![0.0f32; max_block_size]);
            }

            let mut node_latency = 0u32;
            let kind = match node.kind {
                NodeKind::Input => CompiledKind::Input,
                NodeKind::Output => CompiledKind::Output,
                NodeKind::Mixer => {
                    let control = node
                        .mixer
                        .clone()
                        .ok_or_else(|| GraphError::InvalidNode {
                            node: node.id,
                            detail: tr("mixer without lane settings", "mixeur sans réglages de voies")
                                .into(),
                        })?;
                    let lanes = control.lane_count();
                    let mut current = vec![[0.0f32; 2]; lanes];
                    control.effective_gains(&mut current);
                    let host_bindings = mixer_host_bindings
                        .get(&node.id)
                        .map(|bindings| {
                            bindings
                                .iter()
                                .map(|binding| CompiledMixerHostBinding {
                                    lane: binding.lane,
                                    kind: binding.kind,
                                    host_slot: binding.host_slot,
                                    initial_host_value: binding.initial_host_value,
                                    host_active: binding.host_owned,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    CompiledKind::Mixer(MixerState {
                        control,
                        current,
                        host_bindings,
                    })
                }
                NodeKind::Plugin => {
                    let processor = processors
                        .remove(&node.id)
                        .ok_or(GraphError::MissingProcessor(node.id))?;
                    node_latency = processor.latency_samples().min(MAX_LATENCY_SAMPLES);
                    CompiledKind::Plugin { processor }
                }
                NodeKind::Module => {
                    let module = modules
                        .remove(&node.id)
                        .ok_or(GraphError::MissingModuleProcessor(node.id))?;
                    node_latency = module.latency_samples().min(MAX_LATENCY_SAMPLES);
                    let control = module.control();
                    let host_bindings = module_host_bindings
                        .get(&node.id)
                        .map(|bindings| {
                            bindings
                                .iter()
                                .map(|binding| CompiledModuleHostBinding {
                                    parameter: binding.parameter,
                                    host_slot: binding.host_slot,
                                    initial_host_value: binding.initial_host_value,
                                    host_active: binding.host_owned,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    CompiledKind::Module {
                        module,
                        control,
                        host_bindings,
                    }
                }
            };

            let midi_input_buffers = (0..node.midi_inputs)
                .map(|_| Vec::with_capacity(MIDI_BLOCK_CAPACITY))
                .collect();
            let midi_output_buffers = (0..node.midi_outputs)
                .map(|_| Vec::with_capacity(MIDI_BLOCK_CAPACITY))
                .collect();
            let fault_delay = if node_latency > 0 {
                (0..output_channel_count)
                    .map(|_| DelayLine::new(node_latency as usize))
                    .collect()
            } else {
                Vec::new()
            };
            nodes.push(CompiledNode {
                id: node.id,
                kind,
                input_port_channels: node.audio_inputs.clone(),
                output_port_channels: node.audio_outputs.clone(),
                input_port_offsets,
                output_port_offsets,
                input_start,
                output_start,
                input_channel_count,
                output_channel_count,
                incoming: Vec::new(),
                latency_samples: node_latency,
                faulted: false,
                fault_delay,
                midi_input_buffers,
                midi_output_buffers,
                midi_discard: Vec::new(),
                incoming_midi: Vec::new(),
            });
        }

        // Compute the accumulated latency reaching every node input in topological order. A
        // connection from a faster branch receives a delay line so all signals arriving at a
        // node (and summed there) are sample-aligned. The Input node starts at latency 0 and the
        // total latency of the graph is the value reaching the Output node.
        let mut node_input_latency = vec![0u32; nodes.len()];
        let mut node_output_latency = vec![0u32; nodes.len()];
        for (compiled_index, node) in nodes.iter().enumerate() {
            let mut max_arrival = 0u32;
            for connection in &self.connections {
                if connection.kind != PortType::Audio || connection.to.node != node.id {
                    continue;
                }
                let Some(&from_compiled) = compiled_index_of.get(&connection.from.node) else {
                    continue;
                };
                if from_compiled < compiled_index {
                    max_arrival = max_arrival.max(node_output_latency[from_compiled]);
                }
            }
            node_input_latency[compiled_index] = max_arrival;
            node_output_latency[compiled_index] =
                max_arrival.saturating_add(node.latency_samples);
        }
        let total_latency_samples = node_input_latency.get(output_node_index).copied().unwrap_or(0);

        // Second pass: resolve every connection into (destination local input channel, source
        // output buffer index) pairs, and MIDI connections into (source node/output port,
        // destination input port) triples. Channels missing on the source side stay silent.
        for connection in &self.connections {
            let Some(&from_compiled) = compiled_index_of.get(&connection.from.node) else {
                continue;
            };
            let Some(&to_compiled) = compiled_index_of.get(&connection.to.node) else {
                continue;
            };
            if connection.kind == PortType::Midi {
                let filter = self
                    .connection_midi_filters
                    .get(connection)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(ConnectionMidiFilter::new(None)));
                nodes[to_compiled].incoming_midi.push(IncomingMidi {
                    source_node: from_compiled,
                    source_port: connection.from.port,
                    destination_port: connection.to.port,
                    filter,
                });
                continue;
            }
            let source = &nodes[from_compiled];
            let destination = &nodes[to_compiled];
            let source_port_offset = source
                .output_port_offsets
                .get(connection.from.port)
                .copied()
                .unwrap_or(0);
            let source_channels = source
                .output_port_channels
                .get(connection.from.port)
                .copied()
                .unwrap_or(0);
            let dest_port_offset = destination
                .input_port_offsets
                .get(connection.to.port)
                .copied()
                .unwrap_or(0);
            let dest_channels = destination
                .input_port_channels
                .get(connection.to.port)
                .copied()
                .unwrap_or(0);
            let source_start = source.output_start + source_port_offset;
            let dest_start = dest_port_offset;
            let shared = source_channels.min(dest_channels);
            let delay = node_input_latency[to_compiled]
                .saturating_sub(node_output_latency[from_compiled])
                as usize;
            let gain = self.connection_gains.get(connection).cloned();
            let current_gain = gain.as_ref().map(|control| control.get()).unwrap_or(1.0);
            for channel in 0..shared {
                nodes[to_compiled].incoming.push(IncomingChannel {
                    destination: dest_start + channel,
                    source: source_start + channel,
                    delay: DelayLine::new(delay),
                    gain: gain.clone(),
                    current_gain,
                });
            }
        }

        // Implicit DAW MIDI fallback for built-in modules whose MIDI input port 0 has no explicit
        // incoming MIDI connection (see the ordering edges above).
        let input_has_midi_output = nodes
            .get(input_node_index)
            .is_some_and(|node| !node.midi_output_buffers.is_empty());
        if input_has_midi_output {
            for (index, node) in nodes.iter_mut().enumerate() {
                if index == input_node_index
                    || !matches!(node.kind, CompiledKind::Module { .. })
                    || node.midi_input_buffers.is_empty()
                    || node
                        .incoming_midi
                        .iter()
                        .any(|connection| connection.destination_port == 0)
                {
                    continue;
                }
                node.incoming_midi.push(IncomingMidi {
                    source_node: input_node_index,
                    source_port: 0,
                    destination_port: 0,
                    filter: Arc::new(ConnectionMidiFilter::new(None)),
                });
            }
        }

        let node_ids: Vec<NodeId> = nodes.iter().map(|node| node.id).collect();
        let node_count = nodes.len();
        let macros = macro_plan.compile(&node_ids);
        Ok(CompiledGraph {
            nodes,
            input_buffers,
            output_buffers,
            input_node_index,
            output_node_index,
            max_block_size,
            sample_rate,
            latency_samples: total_latency_samples,
            faulted_notice: Vec::with_capacity(node_count),
            macros,
            stopped: false,
        })
    }
}

fn no_std_alloc_path(graph: &Graph, start: NodeId, target: NodeId) -> Option<Vec<NodeId>> {
    if start == target {
        return Some(vec![start]);
    }
    let mut visited: Vec<NodeId> = vec![start];
    let mut parent: Vec<(NodeId, NodeId)> = Vec::new();
    let mut queue: Vec<NodeId> = vec![start];
    while let Some(node) = queue.first().copied() {
        queue.remove(0);
        for connection in &graph.connections {
            if connection.from.node != node {
                continue;
            }
            let next = connection.to.node;
            if visited.contains(&next) {
                continue;
            }
            visited.push(next);
            parent.push((next, node));
            if next == target {
                let mut path = vec![target];
                let mut current = target;
                while let Some(&(_, previous)) = parent.iter().find(|(child, _)| *child == current) {
                    path.push(previous);
                    current = previous;
                    if current == start {
                        break;
                    }
                }
                path.reverse();
                return Some(path);
            }
            queue.push(next);
        }
    }
    None
}

/// One channel of one connection inside the compiled graph.
struct IncomingChannel {
    /// Local input channel index within the destination node's input buffers.
    destination: usize,
    /// Global index into `CompiledGraph::output_buffers`.
    source: usize,
    /// Preallocated delay line compensating for latency differences between branches. Empty when
    /// the connection needs no compensation.
    delay: DelayLine,
    /// Shared lock-free cable gain (None means constant unity gain).
    gain: Option<Arc<ConnectionGainControl>>,
    /// Gain applied at the previous block, ramped towards the live value over the current block.
    current_gain: f32,
}

/// Preallocated ring buffer delaying one audio channel by `buffer.len()` samples.
struct DelayLine {
    buffer: Vec<f32>,
    write: usize,
}

impl DelayLine {
    fn new(delay: usize) -> Self {
        Self {
            buffer: vec![0.0f32; delay],
            write: 0,
        }
    }
}

/// One MIDI connection inside the compiled graph.
#[derive(Debug, Clone)]
struct IncomingMidi {
    /// Compiled index of the source node (always earlier in topological order).
    source_node: usize,
    /// MIDI output port of the source node.
    source_port: usize,
    /// MIDI input port of the destination node.
    destination_port: usize,
    /// Shared lock-free channel filter (read once per block, no lock).
    filter: Arc<ConnectionMidiFilter>,
}

/// A hosted plugin processor plugged into the graph (implemented by the host plugin wrapper).
///
/// All methods run on the loader thread (`stop_node`) or on the audio thread (`process_node`,
/// `all_notes_off`).
pub trait GraphPluginNode: Send {
    /// Processes one block from `inputs` (one entry per declared input bus) into `outputs` (one
    /// entry per declared output bus), with `midi_in`/`midi_out` for the node's first MIDI input
    /// and output ports. `control_values` carries the host's generic normalized parameter values.
    /// Must not allocate, block, log or panic.
    #[allow(clippy::too_many_arguments)]
    fn process_node<'a>(
        &'a mut self,
        inputs: &'a [AudioInputBus<'a>],
        outputs: &'a mut [AudioOutputBus<'a>],
        midi_in: &'a [MidiEvent],
        midi_out: &'a mut Vec<MidiEvent>,
        num_samples: usize,
        control_values: &'a [f32],
        macros: NodeMacroContext<'a>,
        transport: TransportState,
    ) -> bool;

    /// Sends `NoteOff` events for every note currently held by the plugin (called on the audio
    /// thread when the playback stops or a graph is unloaded). Must not allocate.
    fn all_notes_off(&mut self);

    /// Called on the audio thread when the whole graph is replaced by a new compiled graph.
    /// Defaults to releasing every held note; a node whose live core is retained in the new graph
    /// can override this to preserve its held notes across unrelated graph edits.
    fn all_notes_off_on_graph_replace(&mut self) {
        self.all_notes_off();
    }

    /// Stops and releases the plugin. Called on the loader thread only.
    fn stop_node(&mut self);

    /// Reported processing latency in samples (0 when the node has no latency). Called during
    /// graph compilation on a non-audio thread.
    fn latency_samples(&self) -> u32 {
        0
    }
}

/// Processing state of a compiled mixer node.
struct MixerState {
    control: Arc<MixerControl>,
    /// Per-lane current left/right gains, ramped towards the target over one block.
    current: Vec<[f32; 2]>,
    /// Generic host-parameter bindings for this mixer's lane parameters.
    host_bindings: Vec<CompiledMixerHostBinding>,
}

#[derive(Debug, Clone, Copy)]
struct CompiledMixerHostBinding {
    lane: usize,
    kind: MixerParamKind,
    host_slot: usize,
    initial_host_value: f32,
    host_active: bool,
}

/// Computes the effective left/right gains of every lane from explicit lane settings (used by
/// the compiled mixer when host automation or macros override lane parameters).
fn mixer_effective_gains(settings: &[MixerLaneSettings], out: &mut [[f32; 2]]) {
    let lanes = settings.len().min(out.len());
    let mut any_solo = false;
    for settings in settings.iter().take(lanes) {
        any_solo |= settings.sanitized().solo;
    }
    for (slot, settings) in out.iter_mut().zip(settings.iter()).take(lanes) {
        let settings = settings.sanitized();
        let audible = !settings.mute && (!any_solo || settings.solo);
        *slot = if audible {
            settings.channel_gains()
        } else {
            [0.0, 0.0]
        };
    }
}

#[derive(Debug, Clone, Copy)]
struct CompiledModuleHostBinding {
    parameter: ParamId,
    host_slot: usize,
    initial_host_value: f32,
    /// Latched once a finite host value is observed away from `initial_host_value` (or when the
    /// binding was already host-owned at build time). While active, the host value always
    /// overrides the module's base parameter, including when automation returns to the initial
    /// value.
    host_active: bool,
}

enum CompiledKind {
    Input,
    Output,
    Mixer(MixerState),
    Plugin { processor: Box<dyn GraphPluginNode> },
    Module {
        module: Box<dyn BuiltinModule>,
        control: Arc<ModuleControl>,
        host_bindings: Vec<CompiledModuleHostBinding>,
    },
}

struct CompiledNode {
    id: NodeId,
    kind: CompiledKind,
    input_port_channels: Vec<usize>,
    output_port_channels: Vec<usize>,
    input_port_offsets: Vec<usize>,
    output_port_offsets: Vec<usize>,
    input_start: usize,
    output_start: usize,
    input_channel_count: usize,
    output_channel_count: usize,
    incoming: Vec<IncomingChannel>,
    /// Processing latency of a plugin node in samples (0 for non-plugin nodes).
    latency_samples: u32,
    /// True once a plugin node returned an error during processing; the node is then isolated
    /// (pass-through) and never called again for this compiled graph.
    faulted: bool,
    /// Per-output-channel delay lines reproducing the node's reported latency while a faulty
    /// plugin is bypassed as pass-through (empty for zero-latency nodes).
    fault_delay: Vec<DelayLine>,
    /// Preallocated MIDI event buffers, one per MIDI input port.
    midi_input_buffers: Vec<Vec<MidiEvent>>,
    /// Preallocated MIDI event buffers, one per MIDI output port.
    midi_output_buffers: Vec<Vec<MidiEvent>>,
    /// Scratch sink for plugins that declare no MIDI output port.
    midi_discard: Vec<MidiEvent>,
    /// Incoming MIDI connections (resolved to compiled node indices).
    incoming_midi: Vec<IncomingMidi>,
}

/// A graph ready for allocation-free, lock-free audio processing on the audio thread.
pub struct CompiledGraph {
    nodes: Vec<CompiledNode>,
    /// One preallocated buffer (length `max_block_size`) per node input port channel; used as
    /// per-block sum accumulators for the incoming connections.
    input_buffers: Vec<Vec<f32>>,
    /// One preallocated buffer per node output port channel.
    output_buffers: Vec<Vec<f32>>,
    input_node_index: usize,
    output_node_index: usize,
    max_block_size: usize,
    /// Sample rate used to compile the graph (forwarded to built-in modules).
    sample_rate: f64,
    /// Total latency (samples) from the `Input` node to the `Output` node after branch
    /// alignment. Must be reported to the DAW for plugin delay compensation.
    latency_samples: u32,
    /// Plugin/module nodes that returned an error since the host last checked, in a
    /// preallocated queue (audio-thread notification consumed by the slot without allocation).
    faulted_notice: Vec<NodeId>,
    /// Compiled macro assignments and shared macro-value atomics for this graph.
    macros: CompiledMacros,
    /// True once `stop()` has stopped every plugin processor (idempotent stop, Drop safety).
    stopped: bool,
}

impl CompiledGraph {
    /// Maximum block size this graph was compiled for.
    pub fn max_block_size(&self) -> usize {
        self.max_block_size
    }

    /// Total latency in samples from the `Input` node to the `Output` node, including branch
    /// alignment delays. Announced to the DAW for plugin delay compensation.
    pub fn latency_samples(&self) -> u32 {
        self.latency_samples
    }

    /// Returns and clears the id of a plugin node that newly failed during processing (audio
    /// thread only; used to inform the UI without locking or logging on the audio thread).
    pub fn take_faulted_node(&mut self) -> Option<NodeId> {
        self.faulted_notice.pop()
    }

    /// Whether the graph contains the `Output` node and can produce audio.
    pub fn has_output(&self) -> bool {
        self.output_node_index < self.nodes.len()
    }

    /// Stops every hosted plugin processor (loader thread only). Idempotent: later calls and
    /// `Drop` do nothing once every processor has been stopped.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        for node in &mut self.nodes {
            if let CompiledKind::Plugin { processor } = &mut node.kind {
                processor.stop_node();
            }
        }
    }

    /// Sends `NoteOff` events for every note held by every hosted plugin in this graph (audio
    /// thread: playback stop or unload). Also resets module transient state.
    /// Clears the graph MIDI buffers too; no allocation, lock or log.
    pub fn all_notes_off(&mut self) {
        for node in &mut self.nodes {
            match &mut node.kind {
                CompiledKind::Plugin { processor } => processor.all_notes_off(),
                CompiledKind::Module { module, .. } => module.all_notes_off(),
                _ => {}
            }
            for buffer in &mut node.midi_input_buffers {
                buffer.clear();
            }
            for buffer in &mut node.midi_output_buffers {
                buffer.clear();
            }
            node.midi_discard.clear();
        }
    }

    /// Called on the audio thread just before this graph is replaced by a newly published one.
    /// Plugin nodes whose live core is retained in the new graph preserve their held notes; the
    /// other nodes release their notes as in `all_notes_off`.
    pub fn release_notes_for_graph_replace(&mut self) {
        for node in &mut self.nodes {
            match &mut node.kind {
                CompiledKind::Plugin { processor } => {
                    processor.all_notes_off_on_graph_replace()
                }
                CompiledKind::Module { module, .. } => module.all_notes_off(),
                _ => {}
            }
            for buffer in &mut node.midi_input_buffers {
                buffer.clear();
            }
            for buffer in &mut node.midi_output_buffers {
                buffer.clear();
            }
            node.midi_discard.clear();
        }
    }

    /// Processes one block.
    ///
    /// - `dry`: the DAW input channels (read-only); missing channels are treated as silence;
    /// - `output`: the DAW output channels; the `Output` node writes them;
    /// - `midi_in`: MIDI events coming from the DAW (fed to the `Input` node);
    /// - `midi_out`: cleared, then filled with the MIDI events reaching the `Output` node;
    /// - `num_samples`: block length (must be `<= max_block_size`);
    /// - `control_values`: host generic parameter values forwarded to plugin nodes.
    ///
    /// Returns `false` on error (block too large, buffer too short, plugin failure). Never
    /// allocates, locks, logs or panics.
    pub fn process(
        &mut self,
        dry: &[&[f32]],
        output: &mut [&mut [f32]],
        midi_in: &[MidiEvent],
        midi_out: &mut Vec<MidiEvent>,
        num_samples: usize,
        control_values: &[f32],
    ) -> bool {
        self.process_with_macro_pool(
            dry,
            output,
            midi_in,
            midi_out,
            num_samples,
            control_values,
            &[],
        )
    }

    /// Processes one block with the DAW-automated macro pool values (first
    /// [`crate::macros::MACRO_POOL_COUNT`] macros). Those values are copied into the shared macro
    /// atomics before the nodes run; macros outside the pool already live in their atomics.
    #[allow(clippy::too_many_arguments)]
    pub fn process_with_macro_pool(
        &mut self,
        dry: &[&[f32]],
        output: &mut [&mut [f32]],
        midi_in: &[MidiEvent],
        midi_out: &mut Vec<MidiEvent>,
        num_samples: usize,
        control_values: &[f32],
        macro_pool_values: &[f32],
    ) -> bool {
        self.process_with_transport_and_macro_pool(
            dry,
            output,
            midi_in,
            midi_out,
            num_samples,
            control_values,
            macro_pool_values,
            TransportState::default(),
        )
    }

    /// Processes one block with the DAW transport forwarded to modules and hosted plugins.
    #[allow(clippy::too_many_arguments)]
    pub fn process_with_transport_and_macro_pool(
        &mut self,
        dry: &[&[f32]],
        output: &mut [&mut [f32]],
        midi_in: &[MidiEvent],
        midi_out: &mut Vec<MidiEvent>,
        num_samples: usize,
        control_values: &[f32],
        macro_pool_values: &[f32],
        transport: TransportState,
    ) -> bool {
        let transport = transport.sanitized();
        self.macros.apply_pool_values(macro_pool_values);
        midi_out.clear();
        if num_samples == 0 {
            return true;
        }
        if num_samples > self.max_block_size {
            return false;
        }
        let n = num_samples;
        // Validate every output slice before running any node so a too-short buffer cannot leave
        // plugins partially processed and earlier channels already written.
        if output.iter().any(|channel| channel.len() < n) {
            return false;
        }
        let Self {
            nodes,
            input_buffers,
            output_buffers,
            input_node_index,
            output_node_index,
            macros,
            faulted_notice,
            sample_rate,
            ..
        } = self;
        let sample_rate_value = *sample_rate;
        if *input_node_index >= nodes.len() || *output_node_index >= nodes.len() {
            return false;
        }

        for node_index in 0..nodes.len() {
            // Split borrows: every MIDI source is earlier in topological order, so only the
            // already-processed prefix is read while the current node is mutated.
            let (processed, rest) = nodes.split_at_mut(node_index);
            let node = &mut rest[0];

            // Accumulate MIDI inputs from every incoming MIDI connection, then sort by sample
            // offset (stable, in-place insertion sort: no allocation). Clamp event offsets to the
            // block so a hosted plugin emitting an event past the block end stays in this block
            // and reaches downstream modules/plugins on time.
            let max_midi_offset = n.saturating_sub(1).min(u32::MAX as usize) as u32;
            for buffer in node.midi_input_buffers.iter_mut() {
                buffer.clear();
            }
            for connection in node.incoming_midi.iter() {
                let Some(source_node) = processed.get(connection.source_node) else {
                    return false;
                };
                let Some(source) = source_node.midi_output_buffers.get(connection.source_port)
                else {
                    return false;
                };
                let Some(destination) =
                    node.midi_input_buffers.get_mut(connection.destination_port)
                else {
                    return false;
                };
                let channel_filter = connection.filter.get();
                for &event in source.iter() {
                    if channel_filter
                        .is_some_and(|channel| event.channel().saturating_add(1) != channel)
                    {
                        continue;
                    }
                    // Never drops a NoteOff when the buffer is saturated (it replaces a queued
                    // NoteOn instead, see `push_midi_event_bounded`), so no note is left stuck.
                    push_midi_event_bounded(
                        destination,
                        event.clamped_offset(max_midi_offset),
                        MIDI_BLOCK_CAPACITY,
                    );
                }
            }
            for buffer in node.midi_input_buffers.iter_mut() {
                sort_midi_events(buffer);
            }
            for buffer in node.midi_output_buffers.iter_mut() {
                buffer.clear();
            }
            node.midi_discard.clear();

            let CompiledNode {
                id,
                kind,
                input_port_channels,
                output_port_channels,
                input_port_offsets,
                input_start,
                output_start,
                input_channel_count,
                output_channel_count,
                incoming,
                faulted,
                fault_delay,
                midi_input_buffers,
                midi_output_buffers,
                midi_discard,
                ..
            } = node;
            let in_start = *input_start;
            let in_count = *input_channel_count;
            let out_start = *output_start;
            let out_count = *output_channel_count;

            // 1. Zero the input accumulators and sum every incoming connection into them.
            for buffer in &mut input_buffers[in_start..in_start + in_count] {
                buffer[..n].fill(0.0);
            }
            for connection in incoming.iter_mut() {
                let destination = in_start + connection.destination;
                let source = connection.source;
                if destination >= input_buffers.len() || source >= output_buffers.len() {
                    return false;
                }
                let src = &output_buffers[source][..n];
                let dst = &mut input_buffers[destination][..n];
                let delay = &mut connection.delay;
                let target_gain = connection
                    .gain
                    .as_ref()
                    .map(|control| control.get())
                    .unwrap_or(1.0);
                let current = connection.current_gain;
                let step = (target_gain - current) / n as f32;
                let mut gain = current;
                if delay.buffer.is_empty() {
                    if step == 0.0 {
                        // Steady cable gain (the common case): no per-sample ramp update.
                        let constant_gain = current;
                        for (d, &s) in dst.iter_mut().zip(src.iter()) {
                            *d = sanitize(*d + s * constant_gain);
                        }
                    } else {
                        for (d, &s) in dst.iter_mut().zip(src.iter()) {
                            gain += step;
                            let sum = *d + s * gain;
                            *d = sanitize(sum);
                        }
                    }
                } else {
                    let len = delay.buffer.len();
                    let mut write = delay.write;
                    for index in 0..n {
                        gain += step;
                        let delayed = delay.buffer[write];
                        delay.buffer[write] = src[index];
                        write += 1;
                        if write == len {
                            write = 0;
                        }
                        let sum = dst[index] + delayed * gain;
                        dst[index] = sanitize(sum);
                    }
                    delay.write = write;
                }
                connection.current_gain = target_gain;
            }

            // 2. Execute the node.
            match kind {
                CompiledKind::Input => {
                    let outputs = &mut output_buffers[out_start..out_start + out_count];
                    let mut channel_index = 0usize;
                    for (port, &port_channels) in output_port_channels.iter().enumerate() {
                        let _ = port;
                        for _ in 0..port_channels {
                            let Some(buffer) = outputs.get_mut(channel_index) else {
                                return false;
                            };
                            match dry.get(channel_index).and_then(|c| c.get(..n)) {
                                Some(source) => {
                                    for (dst, &src) in buffer[..n].iter_mut().zip(source.iter()) {
                                        *dst = sanitize(src);
                                    }
                                }
                                None => buffer[..n].fill(0.0),
                            }
                            channel_index += 1;
                        }
                    }
                    // Forward the DAW MIDI stream on this node's first MIDI output port.
                    if let Some(buffer) = midi_output_buffers.first_mut() {
                        let max_offset = n.saturating_sub(1).min(u32::MAX as usize) as u32;
                        for &event in midi_in.iter() {
                            push_midi_event_bounded(
                                buffer,
                                event.clamped_offset(max_offset),
                                MIDI_BLOCK_CAPACITY,
                            );
                        }
                    }
                }
                CompiledKind::Output => {
                    // Output ports are stereo pairs stored consecutively: port 0 (channels 0..2)
                    // feeds the main DAW output, port i (channels 2i..2i+2) feeds the i-th stereo
                    // output pair of the host plugin. Channels past the declared ports are zeroed.
                    let inputs = &input_buffers[in_start..in_start + in_count];
                    for (channel_index, target) in output.iter_mut().enumerate() {
                        let Some(destination) = target.get_mut(..n) else {
                            return false;
                        };
                        let source = inputs.get(channel_index);
                        match source {
                            Some(source) => {
                                for (dst, &src) in
                                    destination.iter_mut().zip(source[..n].iter())
                                {
                                    *dst = sanitize(src);
                                }
                            }
                            None => destination.fill(0.0),
                        }
                    }
                    // Send MIDI arriving on this node's first MIDI input port back to the DAW.
                    if let Some(buffer) = midi_input_buffers.first() {
                        let max_offset = n.saturating_sub(1).min(u32::MAX as usize) as u32;
                        for &event in buffer.iter() {
                            if midi_out.len() >= midi_out.capacity() {
                                break;
                            }
                            midi_out.push(event.clamped_offset(max_offset));
                        }
                    }
                }
                CompiledKind::Mixer(state) => {
                    let lanes = state.current.len();
                    if lanes == 0 || lanes > MAX_NODE_PORTS || out_count < MIXER_CHANNELS {
                        return false;
                    }
                    // Combine the stored lane settings with generic host-parameter overrides
                    // and macro/modulator assignments for this mixer node.
                    let macro_context = macros.node_context(node_index);
                    let mut lane_settings = [MixerLaneSettings::default(); MAX_NODE_PORTS];
                    for (lane, lane_slot) in
                        lane_settings.iter_mut().enumerate().take(lanes)
                    {
                        let mut settings = state.control.lane(lane);
                        for binding in state.host_bindings.iter_mut().filter(|b| b.lane == lane) {
                            let host_value = control_values
                                .get(binding.host_slot)
                                .copied()
                                .unwrap_or(f32::NAN);
                            if host_value.is_finite()
                                && (binding.host_active
                                    || (host_value - binding.initial_host_value).abs() > 1e-6)
                            {
                                binding.host_active = true;
                                mixer_parameter_apply(&mut settings, binding.kind, host_value);
                            }
                        }
                        for kind in MixerParamKind::ALL {
                            if let Some(value) = resolve_node_parameter(
                                macro_context,
                                mixer_parameter_id(lane, kind),
                            ) {
                                mixer_parameter_apply(&mut settings, kind, value);
                            }
                        }
                        *lane_slot = settings;
                    }
                    let mut target = [[0.0f32; 2]; MAX_NODE_PORTS];
                    mixer_effective_gains(&lane_settings[..lanes], &mut target[..lanes]);
                    let (out_l_slice, out_r_slice) =
                        output_buffers[out_start..out_start + 2].split_at_mut(1);
                    let out_l = &mut out_l_slice[0][..n];
                    let out_r = &mut out_r_slice[0][..n];
                    out_l.fill(0.0);
                    out_r.fill(0.0);
                    let inv_n = 1.0f32 / n as f32;
                    let inputs = &input_buffers[in_start..in_start + in_count];
                    let MixerState {
                        control,
                        current,
                        ..
                    } = &mut *state;
                    for (lane, current) in current.iter_mut().enumerate() {
                        let lane_start = lane * MIXER_CHANNELS;
                        let (Some(left), Some(right)) = (
                            inputs.get(lane_start).and_then(|c| c.get(..n)),
                            inputs.get(lane_start + 1).and_then(|c| c.get(..n)),
                        ) else {
                            return false;
                        };
                        let target_l = target[lane][0];
                        let target_r = target[lane][1];
                        let cur_l = current[0];
                        let cur_r = current[1];
                        let step_l = (target_l - cur_l) * inv_n;
                        let step_r = (target_r - cur_r) * inv_n;
                        let mut gl = cur_l;
                        let mut gr = cur_r;
                        let mut peak = 0.0f32;
                        for sample in 0..n {
                            gl += step_l;
                            gr += step_r;
                            let left_sample = left[sample] * gl;
                            let right_sample = right[sample] * gr;
                            peak = peak.max(left_sample.abs()).max(right_sample.abs());
                            out_l[sample] += left_sample;
                            out_r[sample] += right_sample;
                        }
                        control.set_meter(lane, peak);
                        current[0] = target_l;
                        current[1] = target_r;
                    }
                    for sample in 0..n {
                        out_l[sample] = sanitize(out_l[sample]);
                        out_r[sample] = sanitize(out_r[sample]);
                    }
                }
                CompiledKind::Plugin { processor } => {
                    if *faulted {
                        // The plugin already failed once in this compiled graph: keep it isolated
                        // as a pass-through node without calling into it again.
                        pass_through_failed_plugin(
                            &input_buffers[in_start..in_start + in_count],
                            &mut output_buffers[out_start..out_start + out_count],
                            fault_delay,
                            n,
                            midi_input_buffers,
                            midi_output_buffers,
                            midi_discard,
                        );
                        continue;
                    }
                    // Zero the plugin output buffers, then build bus descriptors pointing into the
                    // graph's preallocated buffers.
                    for buffer in &mut output_buffers[out_start..out_start + out_count] {
                        buffer[..n].fill(0.0);
                    }
                    let inputs_slice: &[Vec<f32>] = &input_buffers[in_start..in_start + in_count];
                    let mut in_tables: [[MaybeUninit<&[f32]>; MAX_PORT_CHANNELS];
                        MAX_NODE_PORTS] = std::array::from_fn(|_| {
                        std::array::from_fn(|_| MaybeUninit::uninit())
                    });
                    let input_port_count = input_port_channels.len().min(MAX_NODE_PORTS);
                    for port in 0..input_port_count {
                        let count = input_port_channels[port].min(MAX_PORT_CHANNELS);
                        let base = input_port_offsets[port];
                        for (channel, slot) in
                            in_tables[port].iter_mut().enumerate().take(count)
                        {
                            let Some(buffer) = inputs_slice.get(base + channel) else {
                                return false;
                            };
                            slot.write(&buffer[..n]);
                        }
                    }
                    let mut in_buses: [MaybeUninit<AudioInputBus<'_>>; MAX_NODE_PORTS] =
                        std::array::from_fn(|_| MaybeUninit::uninit());
                    for (port, bus_slot) in in_buses.iter_mut().enumerate().take(input_port_count) {
                        let count = input_port_channels[port].min(MAX_PORT_CHANNELS);
                        // SAFETY: the first `count` slots of `in_tables[port]` were written above.
                        let channels: &[&[f32]] =
                            unsafe { assume_init_slice(&in_tables[port][..count]) };
                        bus_slot.write(AudioInputBus { channels });
                    }
                    // SAFETY: every entry of `in_buses[..input_port_count]` was written above.
                    let input_buses: &[AudioInputBus<'_>] =
                        unsafe { assume_init_slice(&in_buses[..input_port_count]) };

                    let output_port_count = output_port_channels.len().min(MAX_NODE_PORTS);
                    let mut out_channels = &mut output_buffers[out_start..out_start + out_count];
                    let mut out_tables: [[MaybeUninit<&mut [f32]>; MAX_PORT_CHANNELS];
                        MAX_NODE_PORTS] =
                        std::array::from_fn(|_| std::array::from_fn(|_| MaybeUninit::uninit()));
                    for (port, row) in out_tables.iter_mut().enumerate().take(output_port_count) {
                        let count = output_port_channels[port].min(MAX_PORT_CHANNELS);
                        let (port_channels, rest) = out_channels.split_at_mut(count);
                        out_channels = rest;
                        for (slot, buffer) in row.iter_mut().take(count).zip(port_channels.iter_mut())
                        {
                            slot.write(&mut buffer[..n]);
                        }
                    }
                    let mut out_buses: [MaybeUninit<AudioOutputBus<'_>>; MAX_NODE_PORTS] =
                        std::array::from_fn(|_| MaybeUninit::uninit());
                    for ((row, bus_slot), &channels_count) in out_tables
                        .iter_mut()
                        .zip(out_buses.iter_mut())
                        .zip(output_port_channels.iter())
                        .take(output_port_count)
                    {
                        let count = channels_count.min(MAX_PORT_CHANNELS);
                        // SAFETY: the first `count` slots of `row` were initialized just above.
                        let channels: &mut [&mut [f32]] =
                            unsafe { assume_init_slice_mut(&mut row[..count]) };
                        bus_slot.write(AudioOutputBus { channels });
                    }
                    // SAFETY: every entry of `out_buses[..output_port_count]` was written above.
                    let output_buses: &mut [AudioOutputBus<'_>] =
                        unsafe { assume_init_slice_mut(&mut out_buses[..output_port_count]) };
                    let inputs = input_buses;
                    let midi_in_slice: &[MidiEvent] = midi_input_buffers
                        .first()
                        .map(|buffer| buffer.as_slice())
                        .unwrap_or(&[]);
                    let midi_out_slot: &mut Vec<MidiEvent> = match midi_output_buffers.first_mut() {
                        Some(buffer) => buffer,
                        None => midi_discard,
                    };
                    let macro_context = macros.node_context(node_index);
                    if !processor.process_node(
                        inputs,
                        output_buses,
                        midi_in_slice,
                        midi_out_slot,
                        n,
                        control_values,
                        macro_context,
                        transport,
                    ) {
                        // Isolate the faulty plugin: mark it faulted and pass audio/MIDI through
                        // so the rest of the graph keeps running instead of failing the block.
                        *faulted = true;
                        if faulted_notice.len() < faulted_notice.capacity() {
                            faulted_notice.push(*id);
                        }
                        pass_through_failed_plugin(
                            &input_buffers[in_start..in_start + in_count],
                            &mut output_buffers[out_start..out_start + out_count],
                            fault_delay,
                            n,
                            midi_input_buffers,
                            midi_output_buffers,
                            midi_discard,
                        );
                    }
                }
                CompiledKind::Module {
                    module,
                    control,
                    host_bindings,
                } => {
                    if *faulted {
                        pass_through_failed_plugin(
                            &input_buffers[in_start..in_start + in_count],
                            &mut output_buffers[out_start..out_start + out_count],
                            fault_delay,
                            n,
                            midi_input_buffers,
                            midi_output_buffers,
                            midi_discard,
                        );
                        continue;
                    }
                    for buffer in &mut output_buffers[out_start..out_start + out_count] {
                        buffer[..n].fill(0.0);
                    }
                    let inputs_slice: &[Vec<f32>] = &input_buffers[in_start..in_start + in_count];
                    let mut in_tables: [[MaybeUninit<&[f32]>; MAX_PORT_CHANNELS];
                        MAX_NODE_PORTS] = std::array::from_fn(|_| {
                        std::array::from_fn(|_| MaybeUninit::uninit())
                    });
                    let input_port_count = input_port_channels.len().min(MAX_NODE_PORTS);
                    for port in 0..input_port_count {
                        let count = input_port_channels[port].min(MAX_PORT_CHANNELS);
                        let base = input_port_offsets[port];
                        for (channel, slot) in in_tables[port].iter_mut().enumerate().take(count) {
                            let Some(buffer) = inputs_slice.get(base + channel) else {
                                return false;
                            };
                            slot.write(&buffer[..n]);
                        }
                    }
                    let mut in_buses: [MaybeUninit<AudioInputBus<'_>>; MAX_NODE_PORTS] =
                        std::array::from_fn(|_| MaybeUninit::uninit());
                    for (port, bus_slot) in in_buses.iter_mut().enumerate().take(input_port_count) {
                        let count = input_port_channels[port].min(MAX_PORT_CHANNELS);
                        // SAFETY: the first `count` slots of `in_tables[port]` were written above.
                        let channels: &[&[f32]] =
                            unsafe { assume_init_slice(&in_tables[port][..count]) };
                        bus_slot.write(AudioInputBus { channels });
                    }
                    // SAFETY: every entry of `in_buses[..input_port_count]` was written above.
                    let input_buses: &[AudioInputBus<'_>] =
                        unsafe { assume_init_slice(&in_buses[..input_port_count]) };

                    let output_port_count = output_port_channels.len().min(MAX_NODE_PORTS);
                    let mut out_channels = &mut output_buffers[out_start..out_start + out_count];
                    let mut out_tables: [[MaybeUninit<&mut [f32]>; MAX_PORT_CHANNELS];
                        MAX_NODE_PORTS] =
                        std::array::from_fn(|_| std::array::from_fn(|_| MaybeUninit::uninit()));
                    for (port, row) in out_tables.iter_mut().enumerate().take(output_port_count) {
                        let count = output_port_channels[port].min(MAX_PORT_CHANNELS);
                        let (port_channels, rest) = out_channels.split_at_mut(count);
                        out_channels = rest;
                        for (slot, buffer) in row.iter_mut().take(count).zip(port_channels.iter_mut())
                        {
                            slot.write(&mut buffer[..n]);
                        }
                    }
                    let mut out_buses: [MaybeUninit<AudioOutputBus<'_>>; MAX_NODE_PORTS] =
                        std::array::from_fn(|_| MaybeUninit::uninit());
                    for ((row, bus_slot), &channels_count) in out_tables
                        .iter_mut()
                        .zip(out_buses.iter_mut())
                        .zip(output_port_channels.iter())
                        .take(output_port_count)
                    {
                        let count = channels_count.min(MAX_PORT_CHANNELS);
                        // SAFETY: the first `count` slots of `row` were initialized just above.
                        let channels: &mut [&mut [f32]] =
                            unsafe { assume_init_slice_mut(&mut row[..count]) };
                        bus_slot.write(AudioOutputBus { channels });
                    }
                    // SAFETY: every entry of `out_buses[..output_port_count]` was written above.
                    let output_buses: &mut [AudioOutputBus<'_>] =
                        unsafe { assume_init_slice_mut(&mut out_buses[..output_port_count]) };

                    let mut parameters = [0.0f32; MODULE_MAX_PARAMETERS];
                    let count = control.write_parameters(&mut parameters);
                    for binding in host_bindings.iter_mut() {
                        let host_value = control_values
                            .get(binding.host_slot)
                            .copied()
                            .unwrap_or(f32::NAN);
                        if host_value.is_finite()
                            && (binding.host_active
                                || (host_value - binding.initial_host_value).abs() > 1e-6)
                        {
                            binding.host_active = true;
                            let index = binding.parameter.saturating_sub(1) as usize;
                            if index < count {
                                parameters[index] = sanitize(host_value).clamp(0.0, 1.0);
                            }
                        }
                    }
                    let macro_context = macros.node_context(node_index);
                    for (index, slot) in parameters.iter_mut().enumerate().take(count) {
                        if let Some(value) =
                            resolve_node_parameter(macro_context, (index + 1) as ParamId)
                        {
                            *slot = value;
                        }
                    }
                    let mut context = ModuleProcessContext {
                        transport,
                        sample_rate: sample_rate_value,
                        num_samples: n,
                        parameters: &parameters[..count],
                        inputs: input_buses,
                        outputs: output_buses,
                        midi_in: midi_input_buffers.as_slice(),
                        midi_out: midi_output_buffers.as_mut_slice(),
                    };
                    if !module.process(&mut context) {
                        *faulted = true;
                        if faulted_notice.len() < faulted_notice.capacity() {
                            faulted_notice.push(*id);
                        }
                        pass_through_failed_plugin(
                            &input_buffers[in_start..in_start + in_count],
                            &mut output_buffers[out_start..out_start + out_count],
                            fault_delay,
                            n,
                            midi_input_buffers,
                            midi_output_buffers,
                            midi_discard,
                        );
                    }
                }
            }
        }
        true
    }
}

/// Passes a faulty plugin node's summed audio inputs through to its outputs and forwards its
/// MIDI input to its first MIDI output, without allocating or calling the plugin.
fn pass_through_failed_plugin(
    inputs: &[Vec<f32>],
    outputs: &mut [Vec<f32>],
    delays: &mut [DelayLine],
    num_samples: usize,
    midi_input_buffers: &[Vec<MidiEvent>],
    midi_output_buffers: &mut [Vec<MidiEvent>],
    midi_discard: &mut Vec<MidiEvent>,
) {
    for (index, output) in outputs.iter_mut().enumerate() {
        let Some(dst) = output.get_mut(..num_samples) else {
            continue;
        };
        let Some(src) = inputs
            .get(index)
            .and_then(|buffer| buffer.get(..num_samples))
        else {
            dst.fill(0.0);
            continue;
        };
        match delays.get_mut(index).filter(|delay| !delay.buffer.is_empty()) {
            Some(delay) => {
                // Preserve the failed plugin's reported latency so parallel branches stay
                // sample-aligned and the graph's announced PDC remains accurate.
                let len = delay.buffer.len();
                let mut write = delay.write;
                for (destination, &source) in dst.iter_mut().zip(src.iter()) {
                    let delayed = delay.buffer[write];
                    delay.buffer[write] = source;
                    write += 1;
                    if write == len {
                        write = 0;
                    }
                    *destination = sanitize(delayed);
                }
                delay.write = write;
            }
            None => {
                for (destination, &source) in dst.iter_mut().zip(src.iter()) {
                    *destination = sanitize(source);
                }
            }
        }
    }
    let midi_out = match midi_output_buffers.first_mut() {
        Some(buffer) => buffer,
        None => midi_discard,
    };
    midi_out.clear();
    if let Some(input) = midi_input_buffers.first() {
        for &event in input {
            push_midi_event_bounded(midi_out, event, MIDI_BLOCK_CAPACITY);
        }
    }
}

impl Drop for CompiledGraph {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stable bottom-up merge sort by sample offset (O(n log n), no allocation on the audio
/// thread: the scratch buffer lives on the stack and blocks are bounded by
/// [`MIDI_BLOCK_CAPACITY`]).
fn sort_midi_events(events: &mut [MidiEvent]) {
    let len = events.len();
    if len < 2 {
        return;
    }
    debug_assert!(len <= MIDI_BLOCK_CAPACITY);
    let mut scratch = [events[0]; MIDI_BLOCK_CAPACITY];
    let mut width = 1usize;
    while width < len {
        let mut start = 0usize;
        while start < len {
            let mid = (start + width).min(len);
            let end = (start + 2 * width).min(len);
            let (mut left, mut right, mut out) = (start, mid, start);
            while left < mid && right < end {
                if events[left].offset() <= events[right].offset() {
                    scratch[out] = events[left];
                    left += 1;
                } else {
                    scratch[out] = events[right];
                    right += 1;
                }
                out += 1;
            }
            while left < mid {
                scratch[out] = events[left];
                left += 1;
                out += 1;
            }
            while right < end {
                scratch[out] = events[right];
                right += 1;
                out += 1;
            }
            start = end;
        }
        events[..len].copy_from_slice(&scratch[..len]);
        width *= 2;
    }
}

/// Flushes non-finite values and denormals to zero.
///
/// A float is finite and normal (or zero) exactly when its exponent bits are neither all zero
/// (zero / subnormal) nor all one (infinity / NaN). Bit testing avoids floating-point compares
/// in the per-sample audio loops and normalizes `-0.0` to `0.0`.
#[inline]
fn sanitize(value: f32) -> f32 {
    const EXPONENT_MASK: u32 = 0x7f80_0000;
    const EXPONENT_MAX: u32 = EXPONENT_MASK;
    let bits = value.to_bits();
    let exponent = bits & EXPONENT_MASK;
    if exponent == 0 || exponent == EXPONENT_MAX {
        0.0
    } else {
        f32::from_bits(bits)
    }
}

/// Splits a contiguous `&mut [MaybeUninit<T>]` into `&mut [T]`.
///
/// # Safety
/// The caller must have initialized every element of `slots`; each element is only read after
/// this call. `MaybeUninit<T>` has the same size and alignment as `T`.
unsafe fn assume_init_slice_mut<T>(slots: &mut [MaybeUninit<T>]) -> &mut [T] {
    // SAFETY: guaranteed by the caller's contract; all values are valid `T` and the aliasing
    // rules are those of the original mutable borrow of `slots`.
    &mut *(&mut slots[..] as *mut [MaybeUninit<T>] as *mut [T])
}

/// Splits a contiguous `&[MaybeUninit<T>]` into `&[T]`.
///
/// # Safety
/// The caller must have initialized every element of `slots`. `MaybeUninit<T>` has the same
/// size and alignment as `T`.
unsafe fn assume_init_slice<T>(slots: &[MaybeUninit<T>]) -> &[T] {
    // SAFETY: guaranteed by the caller's contract; all values are valid `T` and the shared
    // borrow of `slots` is preserved.
    &*(slots as *const [MaybeUninit<T>] as *const [T])
}

/// Converts a graph error into a [`HostError`].
impl From<GraphError> for HostError {
    fn from(error: GraphError) -> Self {
        HostError::Other(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Deterministic test processor: records its call order and applies `out = in * factor`.
    struct TestPlugin {
        id: NodeId,
        factor: f32,
        log: Arc<Mutex<Vec<NodeId>>>,
    }

    impl GraphPluginNode for TestPlugin {
        fn process_node<'a>(
            &'a mut self,
            inputs: &'a [AudioInputBus<'a>],
            outputs: &'a mut [AudioOutputBus<'a>],
            _midi_in: &'a [MidiEvent],
            _midi_out: &'a mut Vec<MidiEvent>,
            num_samples: usize,
            _control_values: &'a [f32],
            _macros: NodeMacroContext<'a>,
            _transport: TransportState,
        ) -> bool {
            if let Ok(mut log) = self.log.lock() {
                log.push(self.id);
            }
            for (port, bus) in outputs.iter_mut().enumerate() {
                for (channel_index, output) in bus.channels.iter_mut().enumerate() {
                    let input = inputs
                        .first()
                        .and_then(|bus| bus.channels.get(channel_index));
                    match input {
                        Some(source) => {
                            for i in 0..num_samples {
                                output[i] = source[i] * self.factor;
                            }
                        }
                        None => {
                            for value in output.iter_mut().take(num_samples) {
                                *value = 0.0;
                            }
                        }
                    }
                }
                let _ = port;
            }
            true
        }

        fn all_notes_off(&mut self) {}

        fn stop_node(&mut self) {}
    }

    fn make_processor(
        id: NodeId,
        factor: f32,
        log: &Arc<Mutex<Vec<NodeId>>>,
    ) -> Box<dyn GraphPluginNode> {
        Box::new(TestPlugin {
            id,
            factor,
            log: Arc::clone(log),
        })
    }

    /// Test processor with a real sample delay matching its reported latency.
    struct DelayedTestPlugin {
        latency: u32,
        channels: [Vec<f32>; 2],
        writes: [usize; 2],
    }

    impl DelayedTestPlugin {
        fn new(latency: u32) -> Self {
            Self {
                latency,
                channels: [vec![0.0; latency as usize], vec![0.0; latency as usize]],
                writes: [0, 0],
            }
        }
    }

    impl GraphPluginNode for DelayedTestPlugin {
        fn process_node<'a>(
            &'a mut self,
            inputs: &'a [AudioInputBus<'a>],
            outputs: &'a mut [AudioOutputBus<'a>],
            _midi_in: &'a [MidiEvent],
            _midi_out: &'a mut Vec<MidiEvent>,
            num_samples: usize,
            _control_values: &'a [f32],
            _macros: NodeMacroContext<'a>,
            _transport: TransportState,
        ) -> bool {
            for bus in outputs.iter_mut() {
                for (channel_index, output) in bus.channels.iter_mut().enumerate() {
                    let slot = channel_index.min(1);
                    let history = &mut self.channels[slot];
                    let write = &mut self.writes[slot];
                    let input = inputs
                        .first()
                        .and_then(|bus| bus.channels.get(channel_index))
                        .copied();
                    for index in 0..num_samples {
                        let sample = input
                            .and_then(|source| source.get(index))
                            .copied()
                            .unwrap_or(0.0);
                        if history.is_empty() {
                            output[index] = sample;
                        } else {
                            let delayed = history[*write];
                            history[*write] = sample;
                            *write += 1;
                            if *write == history.len() {
                                *write = 0;
                            }
                            output[index] = delayed;
                        }
                    }
                }
            }
            true
        }

        fn all_notes_off(&mut self) {}

        fn stop_node(&mut self) {}

        fn latency_samples(&self) -> u32 {
            self.latency
        }
    }

    /// Test processor that always reports an error from `process_node`.
    struct FailingTestPlugin {
        calls: Arc<Mutex<usize>>,
    }

    impl GraphPluginNode for FailingTestPlugin {
        fn process_node<'a>(
            &'a mut self,
            _inputs: &'a [AudioInputBus<'a>],
            _outputs: &'a mut [AudioOutputBus<'a>],
            _midi_in: &'a [MidiEvent],
            _midi_out: &'a mut Vec<MidiEvent>,
            _num_samples: usize,
            _control_values: &'a [f32],
            _macros: NodeMacroContext<'a>,
            _transport: TransportState,
        ) -> bool {
            if let Ok(mut calls) = self.calls.lock() {
                *calls += 1;
            }
            false
        }

        fn all_notes_off(&mut self) {}

        fn stop_node(&mut self) {}
    }

    /// Processes one block through `graph` with constant input `in_value`.
    fn run_block(graph: &mut CompiledGraph, block: usize, in_value: f32) -> ([f32; 2], [f32; 2]) {
        let in_l = vec![in_value; block];
        let in_r = vec![in_value * 2.0; block];
        let mut out_l = vec![0.0; block];
        let mut out_r = vec![0.0; block];
        let dry: [&[f32]; 2] = [&in_l, &in_r];
        let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
        let mut midi_out = Vec::new();
        assert!(graph.process(&dry, &mut output, &[], &mut midi_out, block, &[]));
        let first = [out_l[0], out_r[0]];
        let last = [out_l[block - 1], out_r[block - 1]];
        (first, last)
    }

    #[test]
    fn default_patch_is_a_pass_through() {
        let graph = Graph::default_patch();
        let mut processors = HashMap::new();
        let mut compiled = graph.compile(64, &mut processors).expect("compile");
        let (first, last) = run_block(&mut compiled, 32, 0.25);
        assert_eq!(first, [0.25, 0.5]);
        assert_eq!(last, [0.25, 0.5]);
    }

    #[test]
    fn connection_gain_applies_and_updates_live_without_recompiling() {
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        let control = Arc::new(ConnectionGainControl::new(0.5));
        graph
            .connect_with_gain_control(
                PortRef { node: 1, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Audio,
                Some(Arc::clone(&control)),
            )
            .unwrap();
        let mut processors = HashMap::new();
        let mut compiled = graph.compile(64, &mut processors).expect("compile");
        let (first, last) = run_block(&mut compiled, 32, 0.25);
        assert_eq!(first, [0.125, 0.25]);
        assert_eq!(last, [0.125, 0.25]);

        // Raising the gain takes effect on the next block (ramped over that block), then stays
        // steady without recompiling the graph.
        control.set(2.0);
        let (ramp_first, ramp_last) = run_block(&mut compiled, 32, 0.25);
        assert!(ramp_first[0] > 0.125 && ramp_first[0] < 0.5, "{ramp_first:?}");
        assert!((ramp_last[0] - 0.5).abs() < 1e-6, "{ramp_last:?}");
        assert!((ramp_last[1] - 1.0).abs() < 1e-6, "{ramp_last:?}");
        let (steady_first, steady_last) = run_block(&mut compiled, 32, 0.25);
        assert_eq!(steady_first, [0.5, 1.0]);
        assert_eq!(steady_last, [0.5, 1.0]);

        // Sanitization clamps invalid values and defaults NaN to unity.
        assert_eq!(sanitize_connection_gain(f32::NAN), 1.0);
        assert_eq!(sanitize_connection_gain(-2.0), 0.0);
        assert_eq!(sanitize_connection_gain(100.0), MAX_CONNECTION_GAIN);
    }

    #[test]
    fn parallel_branches_with_different_latencies_are_aligned() {
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph.add_node(GraphNode::plugin(3, "Rapide", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "Lent", vec![2], vec![2])).unwrap();
        for (from, to) in [(1, 3), (1, 4), (3, 2), (4, 2)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef { node: to, port: 0 },
                    PortType::Audio,
                )
                .unwrap();
        }
        let mut processors: HashMap<NodeId, Box<dyn GraphPluginNode>> = HashMap::new();
        processors.insert(3, Box::new(DelayedTestPlugin::new(0)));
        processors.insert(4, Box::new(DelayedTestPlugin::new(5)));
        let mut compiled = graph.compile(4, &mut processors).expect("compile");
        assert_eq!(compiled.latency_samples(), 5);

        // Impulse at global sample 0 through both branches: the fast branch gets a 5-sample
        // compensation delay and the slow branch is delayed by its own plugin, so both add up at
        // sample 5 (crossing the 4-sample block boundary) with amplitude 2.
        let mut outputs = Vec::new();
        for block_index in 0..3 {
            let mut in_l = [0.0f32; 4];
            let in_r = [0.0f32; 4];
            if block_index == 0 {
                in_l[0] = 1.0;
            }
            let mut out_l = [0.0f32; 4];
            let mut out_r = [0.0f32; 4];
            let dry: [&[f32]; 2] = [&in_l, &in_r];
            let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut midi_out = Vec::new();
            assert!(compiled.process(&dry, &mut output, &[], &mut midi_out, 4, &[]));
            outputs.push((out_l, out_r));
        }
        assert_eq!(outputs[0].0, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(outputs[1].0, [0.0, 2.0, 0.0, 0.0]);
        assert_eq!(outputs[2].0, [0.0, 0.0, 0.0, 0.0]);
        assert!(outputs
            .iter()
            .all(|(_, right)| right.iter().all(|&sample| sample == 0.0)));
    }

    #[test]
    fn failing_plugin_node_is_isolated_as_pass_through() {
        let calls = Arc::new(Mutex::new(0usize));
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph.add_node(GraphNode::plugin(3, "Défaillant", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "Sain", vec![2], vec![2])).unwrap();
        for (from, to) in [(1, 3), (3, 4), (4, 2)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef { node: to, port: 0 },
                    PortType::Audio,
                )
                .unwrap();
        }
        let mut processors: HashMap<NodeId, Box<dyn GraphPluginNode>> = HashMap::new();
        processors.insert(
            3,
            Box::new(FailingTestPlugin {
                calls: Arc::clone(&calls),
            }),
        );
        processors.insert(4, make_processor(4, 2.0, &log));
        let mut compiled = graph.compile(8, &mut processors).expect("compile");

        for block in 0..2 {
            let in_l = [0.5f32; 8];
            let in_r = [0.25f32; 8];
            let mut out_l = [0.0f32; 8];
            let mut out_r = [0.0f32; 8];
            let dry: [&[f32]; 2] = [&in_l, &in_r];
            let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut midi_out = Vec::new();
            // The faulty node must not fail the block; it is bypassed while the healthy node
            // downstream keeps processing.
            assert!(compiled.process(&dry, &mut output, &[], &mut midi_out, 8, &[]));
            assert!(out_l.iter().all(|&sample| (sample - 1.0).abs() < 1e-6));
            assert!(out_r.iter().all(|&sample| (sample - 0.5).abs() < 1e-6));
            assert_eq!(compiled.take_faulted_node(), if block == 0 { Some(3) } else { None });
        }
        // Called once, then isolated and skipped on later blocks.
        assert_eq!(*calls.lock().unwrap(), 1);
    }


    #[test]
    fn module_host_binding_stays_owned_when_value_returns_to_initial() {
        use crate::modules::{
            create_builtin_module, BuiltinModule, ModuleControl, ModuleKind, ModuleState,
        };
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph
            .add_node(GraphNode::module(3, "Utilitaire", ModuleKind::Utility))
            .unwrap();
        graph
            .connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 3, port: 0 },
                PortType::Audio,
            )
            .unwrap();
        graph
            .connect(
                PortRef { node: 3, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Audio,
            )
            .unwrap();
        let state = ModuleState::default_for(ModuleKind::Utility);
        let control = Arc::new(ModuleControl::new(&state));
        // Module base gain well above the initial (untouched) host value 0.0.
        control.set_parameter(1, 0.8);
        let mut modules: HashMap<NodeId, Box<dyn BuiltinModule>> = HashMap::new();
        let mut module = create_builtin_module(ModuleKind::Utility, Arc::clone(&control));
        module.configure(48_000.0, 64).expect("configure utility");
        modules.insert(3, module);
        let mut host_bindings: HashMap<NodeId, Vec<ModuleHostBinding>> = HashMap::new();
        host_bindings.insert(
            3,
            vec![ModuleHostBinding {
                parameter: 1,
                host_slot: 0,
                initial_host_value: 0.0,
                host_owned: false,
            }],
        );
        let mut processors = HashMap::new();
        let macro_plan = MacroPlan::new(Vec::new(), Vec::new());
        let mut compiled = graph
            .compile_with_modules(
                64,
                48_000.0,
                &mut processors,
                &mut modules,
                &host_bindings,
                macro_plan,
            )
            .expect("compile module graph");

        let run = |compiled: &mut CompiledGraph, host_value: f32| -> f32 {
            let in_l = [0.25f32; 8];
            let in_r = [0.25f32; 8];
            let mut out_l = [0.0f32; 8];
            let mut out_r = [0.0f32; 8];
            let dry: [&[f32]; 2] = [&in_l, &in_r];
            let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut midi_out = Vec::new();
            assert!(compiled.process(&dry, &mut output, &[], &mut midi_out, 8, &[host_value]));
            out_l[7].abs()
        };

        // Host untouched at its initial value: the module base parameter (0.8) applies.
        let base_output = run(&mut compiled, 0.0);
        assert!(
            base_output > 0.1,
            "module base gain should apply while host is untouched, got {base_output}"
        );
        // Host automation moves away from the initial value: host owns the parameter.
        let moved_output = run(&mut compiled, 0.2);
        assert!(
            moved_output < base_output,
            "host value 0.2 should override the base gain: base={base_output}, moved={moved_output}"
        );
        // Automation returns to initial_host_value (0.0): the binding stays host-owned and must
        // not fall back to the module base parameter.
        let returned_output = run(&mut compiled, 0.0);
        assert!(
            returned_output < moved_output,
            "returning to the initial host value must keep the host override: moved={moved_output}, returned={returned_output}"
        );
        // An explicitly host-owned binding wins even at build time with the initial value.
        let owned_control = Arc::new(ModuleControl::new(&state));
        owned_control.set_parameter(1, 0.8);
        let mut modules: HashMap<NodeId, Box<dyn BuiltinModule>> = HashMap::new();
        let mut module = create_builtin_module(ModuleKind::Utility, Arc::clone(&owned_control));
        module.configure(48_000.0, 64).expect("configure utility");
        modules.insert(3, module);
        let mut host_bindings: HashMap<NodeId, Vec<ModuleHostBinding>> = HashMap::new();
        host_bindings.insert(
            3,
            vec![ModuleHostBinding {
                parameter: 1,
                host_slot: 0,
                initial_host_value: 0.0,
                host_owned: true,
            }],
        );
        let mut compiled = graph
            .compile_with_modules(
                64,
                48_000.0,
                &mut HashMap::new(),
                &mut modules,
                &host_bindings,
                MacroPlan::new(Vec::new(), Vec::new()),
            )
            .expect("compile owned module graph");
        let owned_output = run(&mut compiled, 0.0);
        assert!(
            owned_output < 0.01,
            "host-owned binding at initial value must override the module base gain, got {owned_output}"
        );
    }

    #[test]
    fn multiple_failing_nodes_are_all_reported() {
        let calls = Arc::new(Mutex::new(0usize));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph.add_node(GraphNode::plugin(3, "Défaillant A", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "Défaillant B", vec![2], vec![2])).unwrap();
        for (from, to) in [(1, 3), (3, 4), (4, 2)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef { node: to, port: 0 },
                    PortType::Audio,
                )
                .unwrap();
        }
        let mut processors: HashMap<NodeId, Box<dyn GraphPluginNode>> = HashMap::new();
        processors.insert(
            3,
            Box::new(FailingTestPlugin {
                calls: Arc::clone(&calls),
            }),
        );
        processors.insert(
            4,
            Box::new(FailingTestPlugin {
                calls: Arc::clone(&calls),
            }),
        );
        let mut compiled = graph.compile(8, &mut processors).expect("compile");
        let in_l = [0.5f32; 8];
        let in_r = [0.5f32; 8];
        let mut out_l = [0.0f32; 8];
        let mut out_r = [0.0f32; 8];
        let dry: [&[f32]; 2] = [&in_l, &in_r];
        let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
        let mut midi_out = Vec::new();
        assert!(compiled.process(&dry, &mut output, &[], &mut midi_out, 8, &[]));
        let mut faulted = Vec::new();
        while let Some(node_id) = compiled.take_faulted_node() {
            faulted.push(node_id);
        }
        faulted.sort_unstable();
        assert_eq!(faulted, vec![3, 4]);
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[test]
    fn processes_nodes_in_topological_order_in_the_same_block() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut graph = Graph::new();
        graph
            .add_node(GraphNode::input(INPUT_NODE_ID, "Entrée"))
            .unwrap();
        graph
            .add_node(GraphNode::output(OUTPUT_NODE_ID, "Sortie"))
            .unwrap();
        graph
            .add_node(GraphNode::plugin(3, "A", vec![2], vec![2]))
            .unwrap();
        graph
            .add_node(GraphNode::plugin(4, "B", vec![2], vec![2]))
            .unwrap();
        graph
            .connect(PortRef { node: 1, port: 0 }, PortRef { node: 3, port: 0 }, PortType::Audio)
            .unwrap();
        graph
            .connect(PortRef { node: 3, port: 0 }, PortRef { node: 4, port: 0 }, PortType::Audio)
            .unwrap();
        graph
            .connect(PortRef { node: 4, port: 0 }, PortRef { node: 2, port: 0 }, PortType::Audio)
            .unwrap();

        let mut processors = HashMap::new();
        processors.insert(3u32, make_processor(3, 2.0, &log));
        processors.insert(4u32, make_processor(4, 3.0, &log));
        let mut compiled = graph.compile(64, &mut processors).expect("compile");
        let (first, _) = run_block(&mut compiled, 16, 0.5);
        // B is processed after A in the same block: 0.5 * 2 * 3 = 3.0.
        assert_eq!(first, [3.0, 6.0]);
        assert_eq!(*log.lock().unwrap(), vec![3, 4]);
    }

    #[test]
    fn sums_multiple_connections_into_one_input_port() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        // A (x2) and B (x3) both feed plugin C (x4) input port 0; C feeds the output.
        graph.add_node(GraphNode::plugin(3, "A", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "B", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(5, "C", vec![2], vec![2])).unwrap();
        for (from, to) in [(1, 3), (1, 4), (3, 5), (4, 5), (5, 2)] {
            graph
                .connect(PortRef { node: from, port: 0 }, PortRef { node: to, port: 0 }, PortType::Audio)
                .unwrap();
        }
        let mut processors = HashMap::new();
        processors.insert(3u32, make_processor(3, 2.0, &log));
        processors.insert(4u32, make_processor(4, 3.0, &log));
        processors.insert(5u32, make_processor(5, 4.0, &log));
        let mut compiled = graph.compile(64, &mut processors).expect("compile");
        let (first, _) = run_block(&mut compiled, 8, 0.25);
        // C receives 0.25*2 + 0.25*3 = 1.25 and multiplies by 4 -> 5.0.
        assert_eq!(first, [5.0, 10.0]);
    }

    #[test]
    fn supports_plugin_nodes_with_many_audio_ports() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        // Multi-output instrument layout such as Kontakt (32 stereo output buses).
        graph
            .add_node(GraphNode::plugin(3, "Multi", vec![2; 32], vec![2; 32]))
            .unwrap();
        graph
            .connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 3, port: 0 },
                PortType::Audio,
            )
            .unwrap();
        graph
            .connect(
                PortRef { node: 3, port: 31 },
                PortRef { node: 2, port: 0 },
                PortType::Audio,
            )
            .unwrap();
        let mut processors = HashMap::new();
        processors.insert(3u32, make_processor(3, 2.0, &log));
        let mut compiled = graph.compile(16, &mut processors).expect("compile 32 buses");
        let (first, last) = run_block(&mut compiled, 8, 0.25);
        assert_eq!(first, [0.5, 1.0]);
        assert_eq!(last, [0.5, 1.0]);
    }

    #[test]
    fn output_node_routes_each_stereo_port_to_its_daw_output_pair() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entr�e")).unwrap();
        graph
            .add_node(GraphNode::output_with_ports(2, "Sortie", 3))
            .unwrap();
        graph
            .add_node(GraphNode::plugin(3, "A", vec![2], vec![2]))
            .unwrap();
        // Port 0 passes the dry input through, port 1 is left unconnected (silent) and port 2
        // receives plugin A (x2).
        for (from, to, to_port) in [(1, 2, 0), (1, 3, 0), (3, 2, 2)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef {
                        node: to,
                        port: to_port,
                    },
                    PortType::Audio,
                )
                .unwrap();
        }
        let mut processors = HashMap::new();
        processors.insert(3u32, make_processor(3, 2.0, &log));
        let mut compiled = graph.compile(16, &mut processors).expect("compile 3 outputs");
        let block = 8;
        let in_l = vec![0.25f32; block];
        let in_r = vec![-0.5f32; block];
        let dry: [&[f32]; 2] = [&in_l, &in_r];
        let mut out: Vec<Vec<f32>> = (0..6).map(|_| vec![0.0f32; block]).collect();
        let mut output: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
        let mut midi_out = Vec::new();
        assert!(compiled.process(&dry, &mut output, &[], &mut midi_out, block, &[]));
        assert!(out[0].iter().all(|&sample| (sample - 0.25).abs() < 1e-6));
        assert!(out[1].iter().all(|&sample| (sample + 0.5).abs() < 1e-6));
        assert!(out[2].iter().all(|&sample| sample == 0.0));
        assert!(out[3].iter().all(|&sample| sample == 0.0));
        assert!(out[4].iter().all(|&sample| (sample - 0.5).abs() < 1e-6));
        assert!(out[5].iter().all(|&sample| (sample + 1.0).abs() < 1e-6));

        // A 33rd output port is refused by graph validation (`output_with_ports` clamps, so
        // build the invalid node explicitly).
        let mut invalid = GraphNode::output_with_ports(2, "Sortie", MAX_OUTPUT_PORTS);
        invalid.audio_inputs.push(HOST_CHANNELS);
        let mut invalid_graph = Graph::new();
        invalid_graph
            .add_node(GraphNode::input(1, "Entr�e"))
            .unwrap();
        invalid_graph.add_node(invalid).unwrap();
        assert!(matches!(
            invalid_graph.compile(16, &mut HashMap::new()),
            Err(GraphError::InvalidNode { .. })
        ));
    }

    #[test]
    fn refuses_connections_that_create_a_cycle() {
        let mut graph = Graph::default_patch();
        graph.add_node(GraphNode::plugin(3, "A", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "B", vec![2], vec![2])).unwrap();
        graph
            .connect(PortRef { node: 1, port: 0 }, PortRef { node: 3, port: 0 }, PortType::Audio)
            .unwrap();
        graph
            .connect(PortRef { node: 3, port: 0 }, PortRef { node: 4, port: 0 }, PortType::Audio)
            .unwrap();
        let before = graph.connections().len();
        let error = graph
            .connect(PortRef { node: 4, port: 0 }, PortRef { node: 3, port: 0 }, PortType::Audio)
            .expect_err("cycle must be refused");
        match &error {
            GraphError::Cycle { nodes } => {
                assert_eq!(nodes.first(), Some(&4));
                assert_eq!(nodes.last(), Some(&4));
                assert!(nodes.contains(&3));
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(error.to_string().contains("cycle"));
        assert_eq!(graph.connections().len(), before, "graph must be unchanged");

        // Self-connection is also a cycle.
        let error = graph
            .connect(PortRef { node: 3, port: 0 }, PortRef { node: 3, port: 0 }, PortType::Audio)
            .expect_err("self connection must be refused");
        assert!(matches!(error, GraphError::Cycle { .. }));
    }

    #[test]
    fn rejects_unknown_ports_duplicates_and_missing_nodes() {
        let mut graph = Graph::default_patch();
        assert!(matches!(
            graph.connect(
                PortRef { node: 99, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Audio
            ),
            Err(GraphError::UnknownNode(99))
        ));
        assert!(matches!(
            graph.connect(
                PortRef { node: 1, port: 3 },
                PortRef { node: 2, port: 0 },
                PortType::Audio
            ),
            Err(GraphError::UnknownPort { .. })
        ));
        assert!(matches!(
            graph.connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Audio
            ),
            Err(GraphError::DuplicateConnection)
        ));
        // The Input and Output nodes expose one MIDI port each: a MIDI connection is accepted.
        graph
            .connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Midi,
            )
            .expect("MIDI connection between Input and Output");
        // A plugin without MIDI ports still refuses MIDI connections clearly.
        graph.add_node(GraphNode::plugin(8, "Sans MIDI", vec![2], vec![2])).unwrap();
        assert!(matches!(
            graph.connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 8, port: 0 },
                PortType::Midi
            ),
            Err(GraphError::MidiUnavailable)
        ));
        assert!(matches!(
            graph.remove_node(INPUT_NODE_ID),
            Err(GraphError::ProtectedNode(_))
        ));

        let empty = Graph::new();
        let mut processors = HashMap::new();
        assert_eq!(
            empty.compile(64, &mut processors).err(),
            Some(GraphError::MissingInputNode)
        );

        let mut no_output = Graph::new();
        no_output.add_node(GraphNode::input(1, "Entrée")).unwrap();
        assert_eq!(
            no_output.compile(64, &mut processors).err(),
            Some(GraphError::MissingOutputNode)
        );
    }

    #[test]
    fn mixer_parameters_drive_lanes_through_macros_and_host_bindings() {
        use crate::macros::{MacroAssignment, MacroCurve, MacroDefinition};
        let control = Arc::new(MixerControl::new(1));
        control.set_lane(
            0,
            MixerLaneSettings {
                gain: 1.0,
                pan: 0.0,
                mute: false,
                solo: false,
            },
        );
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph
            .add_node(GraphNode::mixer(3, "Mixeur", Arc::clone(&control)))
            .unwrap();
        graph
            .connect(
                PortRef { node: 1, port: 0 },
                PortRef { node: 3, port: 0 },
                PortType::Audio,
            )
            .unwrap();
        graph
            .connect(
                PortRef { node: 3, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Audio,
            )
            .unwrap();

        let macro_def = MacroDefinition::new(1, "Gain macro", [0, 0, 0], 0.0);
        let mut assignment = MacroAssignment {
            id: 1,
            macro_id: 1,
            node: 3,
            parameter: mixer_parameter_id(0, MixerParamKind::Gain),
            min: 0.25,
            max: 0.25,
            curve: MacroCurve::Linear,
            enabled: true,
        };
        let macro_plan = MacroPlan::new(vec![macro_def], vec![assignment.clone()]);
        let mut host_bindings: HashMap<NodeId, Vec<MixerHostBinding>> = HashMap::new();
        host_bindings.insert(
            3,
            vec![MixerHostBinding {
                lane: 0,
                kind: MixerParamKind::Pan,
                host_slot: 0,
                initial_host_value: 0.5,
                host_owned: false,
            }],
        );
        let mut compiled = graph
            .compile_with_modules_and_mixer(
                16,
                48_000.0,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &HashMap::new(),
                &host_bindings,
                macro_plan,
            )
            .expect("compile mixer graph");

        let run = |compiled: &mut CompiledGraph, host: f32| -> ([f32; 2], [f32; 2]) {
            let in_l = vec![0.5f32; 8];
            let in_r = vec![0.25f32; 8];
            let mut out_l = vec![0.0f32; 8];
            let mut out_r = vec![0.0f32; 8];
            let dry: [&[f32]; 2] = [&in_l, &in_r];
            let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut midi_out = Vec::new();
            assert!(compiled.process(
                &dry,
                &mut output,
                &[],
                &mut midi_out,
                8,
                &[host]
            ));
            ([out_l[0], out_r[0]], [out_l[7], out_r[7]])
        };
        // Macro forces gain normalized 0.25 -> linear 0.5. Host pan untouched at initial 0.5
        // (center). First block ramps, second is steady.
        let _ = run(&mut compiled, 0.5);
        let (_, last) = run(&mut compiled, 0.5);
        assert!((last[0] - 0.25).abs() < 1e-5, "L {last:?}");
        assert!((last[1] - 0.125).abs() < 1e-5, "R {last:?}");

        // Host pan automation overrides the lane pan (0.0 = full left) and stays latched when
        // the host value returns to its initial 0.5 center value only if it was touched.
        let _ = run(&mut compiled, 0.0);
        let (_, last) = run(&mut compiled, 0.0);
        // Macro gain (0.5) still applies: 0.5 input * 0.5 gain = 0.25 on the left channel only.
        assert!((last[0] - 0.25).abs() < 1e-5, "hard left L {last:?}");
        assert!(last[1].abs() < 1e-5, "hard left R {last:?}");

        // Macro mute assignment silences the lane.
        assignment.parameter = mixer_parameter_id(0, MixerParamKind::Mute);
        assignment.min = 1.0;
        assignment.max = 1.0;
        let macro_plan = MacroPlan::new(
            vec![MacroDefinition::new(1, "Mute macro", [0, 0, 0], 0.0)],
            vec![assignment],
        );
        let mut compiled = graph
            .compile_with_modules_and_mixer(
                16,
                48_000.0,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                macro_plan,
            )
            .expect("compile muted mixer graph");
        let _ = run(&mut compiled, 0.5);
        let (_, last) = run(&mut compiled, 0.5);
        assert!(last[0].abs() < 1e-6 && last[1].abs() < 1e-6, "muted {last:?}");

        // Parameter id round trip and defaults.
        assert_eq!(
            mixer_parameter_lane_kind(mixer_parameter_id(3, MixerParamKind::Solo)),
            Some((3, MixerParamKind::Solo))
        );
        assert_eq!(mixer_parameter_lane_kind(0), None);
        assert_eq!(mixer_parameter_default_normalized(MixerParamKind::Gain), 0.5);
        assert_eq!(mixer_parameter_default_normalized(MixerParamKind::Mute), 0.0);
        let mut settings = MixerLaneSettings::default();
        mixer_parameter_apply(&mut settings, MixerParamKind::Gain, 0.5);
        assert!((settings.gain - 1.0).abs() < 1e-6);
        assert_eq!(mixer_parameter_display(MixerParamKind::Gain, 0.5), "0.0 dB");
        assert_eq!(mixer_parameter_display(MixerParamKind::Pan, 0.5), "C");
        assert_eq!(mixer_parameter_display(MixerParamKind::Mute, 1.0), "On");
    }

    #[test]
    fn mixer_applies_gain_pan_mute_and_solo_per_lane() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let control = Arc::new(MixerControl::new(2));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph.add_node(GraphNode::plugin(3, "A", vec![2], vec![2])).unwrap();
        graph.add_node(GraphNode::plugin(4, "B", vec![2], vec![2])).unwrap();
        graph
            .add_node(GraphNode::mixer(5, "Mixeur", Arc::clone(&control)))
            .unwrap();
        for (from, to, to_port) in [(1, 3, 0), (1, 4, 0), (3, 5, 0), (4, 5, 1), (5, 2, 0)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef { node: to, port: to_port },
                    PortType::Audio,
                )
                .unwrap();
        }
        let mut processors = HashMap::new();
        processors.insert(3u32, make_processor(3, 2.0, &log));
        processors.insert(4u32, make_processor(4, 3.0, &log));
        let mut compiled = graph.compile(16, &mut processors).expect("compile");

        // Defaults: both lanes audible, centered, unity gain -> 2x + 3x = 5x.
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        assert!((first[0] - 2.5).abs() < 1e-5, "{first:?}");
        assert!((first[1] - 5.0).abs() < 1e-5, "{first:?}");

        // Gain 0.5 on lane 0, pan +0.5 on lane 1.
        control.set_lane(
            0,
            MixerLaneSettings {
                gain: 0.5,
                ..Default::default()
            },
        );
        control.set_lane(
            1,
            MixerLaneSettings {
                pan: 0.5,
                ..Default::default()
            },
        );
        // First block ramps to the new gains; the second block is steady.
        let _ = run_block(&mut compiled, 8, 0.5);
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        // lane 0: 2x input * 0.5 = input (L 0.5, R 1.0)
        // lane 1: 3x input, pan +0.5 -> left balance 0.5, right balance 1 (L 0.75, R 3.0)
        assert!((first[0] - 1.25).abs() < 1e-5, "L {first:?}");
        assert!((first[1] - 4.0).abs() < 1e-5, "R {first:?}");

        // Mute lane 0: only lane 1 remains.
        control.set_lane(
            0,
            MixerLaneSettings {
                gain: 0.5,
                mute: true,
                ..Default::default()
            },
        );
        let _ = run_block(&mut compiled, 8, 0.5);
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        assert!((first[0] - 0.75).abs() < 1e-5, "L {first:?}");
        assert!((first[1] - 3.0).abs() < 1e-5, "R {first:?}");

        // Solo lane 1 keeps lane 1 only.
        control.set_lane(
            1,
            MixerLaneSettings {
                pan: 0.5,
                solo: true,
                ..Default::default()
            },
        );
        let _ = run_block(&mut compiled, 8, 0.5);
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        assert!((first[0] - 0.75).abs() < 1e-5, "L {first:?}");
        assert!((first[1] - 3.0).abs() < 1e-5, "R {first:?}");

        // Unmute lane 0 while lane 1 is soloed: lane 0 stays silent because of solo.
        control.set_lane(0, MixerLaneSettings::default());
        let _ = run_block(&mut compiled, 8, 0.5);
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        assert!((first[0] - 0.75).abs() < 1e-5, "L {first:?}");
        assert!((first[1] - 3.0).abs() < 1e-5, "R {first:?}");

        // Clear solo: both lanes audible again.
        control.set_lane(
            1,
            MixerLaneSettings {
                pan: 0.5,
                ..Default::default()
            },
        );
        let _ = run_block(&mut compiled, 8, 0.5);
        let (first, _) = run_block(&mut compiled, 8, 0.5);
        assert!((first[0] - 1.75).abs() < 1e-5, "L {first:?}");
        assert!((first[1] - 5.0).abs() < 1e-5, "R {first:?}");
    }

    #[test]
    fn mixer_meter_reports_lane_peak() {
        let control = Arc::new(MixerControl::new(2));
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph
            .add_node(GraphNode::mixer(3, "Mixeur", Arc::clone(&control)))
            .unwrap();
        graph
            .connect(PortRef { node: 1, port: 0 }, PortRef { node: 3, port: 0 }, PortType::Audio)
            .unwrap();
        graph
            .connect(PortRef { node: 1, port: 0 }, PortRef { node: 3, port: 1 }, PortType::Audio)
            .unwrap();
        graph
            .connect(PortRef { node: 3, port: 0 }, PortRef { node: 2, port: 0 }, PortType::Audio)
            .unwrap();
        let mut processors = HashMap::new();
        let mut compiled = graph.compile(16, &mut processors).expect("compile");
        assert_eq!(control.meter(0), 0.0);
        let _ = run_block(&mut compiled, 8, 0.25);
        // lane 0 and lane 1 both receive L = 0.25 and R = 0.5 at unity gain.
        assert!((control.meter(0) - 0.5).abs() < 1e-5, "{}", control.meter(0));
        assert!((control.meter(1) - 0.5).abs() < 1e-5, "{}", control.meter(1));
        assert_eq!(control.meter(2), 0.0);
        control.set_lane(
            0,
            MixerLaneSettings {
                mute: true,
                ..Default::default()
            },
        );
        // The lane gain ramps over one block towards the mute target; the next block is silent.
        let _ = run_block(&mut compiled, 8, 0.25);
        let _ = run_block(&mut compiled, 8, 0.25);
        assert_eq!(control.meter(0), 0.0);
        assert!((control.meter(1) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn returns_false_on_invalid_buffers() {
        let graph = Graph::default_patch();
        let mut processors = HashMap::new();
        let mut compiled = graph.compile(8, &mut processors).expect("compile");
        let short = vec![0.0f32; 4];
        let dry: [&[f32]; 2] = [&short, &short];
        let mut out_l = vec![0.0; 16];
        let mut out_r = vec![0.0; 16];
        let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
        let mut midi_out = Vec::new();
        assert!(!compiled.process(&dry, &mut output, &[], &mut midi_out, 16, &[]));
    }

    /// MIDI test processor: optionally shifts event offsets and copies input events to its output.
    struct MidiTestPlugin {
        shift: u32,
        received: Arc<Mutex<Vec<MidiEvent>>>,
        midi_out: Arc<Mutex<Vec<MidiEvent>>>,
        panic_calls: Arc<Mutex<usize>>,
    }

    fn shift_event(event: MidiEvent, shift: u32) -> MidiEvent {
        match event {
            MidiEvent::NoteOn {
                offset,
                channel,
                key,
                velocity,
                note_id,
            } => MidiEvent::NoteOn {
                offset: offset + shift,
                channel,
                key,
                velocity,
                note_id,
            },
            MidiEvent::NoteOff {
                offset,
                channel,
                key,
                velocity,
                note_id,
            } => MidiEvent::NoteOff {
                offset: offset + shift,
                channel,
                key,
                velocity,
                note_id,
            },
            other => other,
        }
    }

    impl GraphPluginNode for MidiTestPlugin {
        fn process_node<'a>(
            &'a mut self,
            _inputs: &'a [AudioInputBus<'a>],
            _outputs: &'a mut [AudioOutputBus<'a>],
            midi_in: &'a [MidiEvent],
            midi_out: &'a mut Vec<MidiEvent>,
            _num_samples: usize,
            _control_values: &'a [f32],
            _macros: NodeMacroContext<'a>,
            _transport: TransportState,
        ) -> bool {
            if let Ok(mut received) = self.received.lock() {
                received.extend_from_slice(midi_in);
            }
            midi_out.clear();
            for &event in midi_in {
                let event = shift_event(event, self.shift);
                if midi_out.len() < midi_out.capacity() {
                    midi_out.push(event);
                }
            }
            if let Ok(mut stored) = self.midi_out.lock() {
                stored.clear();
                stored.extend_from_slice(midi_out);
            }
            true
        }

        fn all_notes_off(&mut self) {
            if let Ok(mut calls) = self.panic_calls.lock() {
                *calls += 1;
            }
        }

        fn stop_node(&mut self) {}
    }

    #[test]
    fn midi_connections_merge_in_temporal_order_and_forward_all_notes_off() {
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        graph
            .add_node(GraphNode::plugin(3, "A", vec![], vec![]).with_midi_ports(1, 1))
            .unwrap();
        graph
            .add_node(GraphNode::plugin(4, "B", vec![], vec![]).with_midi_ports(1, 1))
            .unwrap();
        // Input MIDI feeds A; A feeds B; Input also feeds B directly (two connections into B's
        // single MIDI input port); B feeds the Output MIDI port.
        for (from, to) in [(1, 3), (3, 4), (1, 4), (4, 2)] {
            graph
                .connect(
                    PortRef { node: from, port: 0 },
                    PortRef { node: to, port: 0 },
                    PortType::Midi,
                )
                .unwrap();
        }

        let a_received = Arc::new(Mutex::new(Vec::new()));
        let b_received = Arc::new(Mutex::new(Vec::new()));
        let b_output = Arc::new(Mutex::new(Vec::new()));
        let panic_calls = Arc::new(Mutex::new(0usize));
        let mut processors: HashMap<NodeId, Box<dyn GraphPluginNode>> = HashMap::new();
        processors.insert(
            3,
            Box::new(MidiTestPlugin {
                shift: 2,
                received: Arc::clone(&a_received),
                midi_out: Arc::new(Mutex::new(Vec::new())),
                panic_calls: Arc::clone(&panic_calls),
            }),
        );
        processors.insert(
            4,
            Box::new(MidiTestPlugin {
                shift: 0,
                received: Arc::clone(&b_received),
                midi_out: Arc::clone(&b_output),
                panic_calls: Arc::clone(&panic_calls),
            }),
        );
        let mut compiled = graph.compile(64, &mut processors).expect("compile");

        let dry_l = [0.0f32; 64];
        let dry_r = [0.0f32; 64];
        let dry: [&[f32]; 2] = [&dry_l, &dry_r];
        let mut out_l = [0.0f32; 64];
        let mut out_r = [0.0f32; 64];
        let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
        let midi_in = [
            MidiEvent::NoteOn {
                offset: 20,
                channel: 0,
                key: 60,
                velocity: 0.8,
                note_id: None,
            },
            MidiEvent::NoteOn {
                offset: 5,
                channel: 0,
                key: 48,
                velocity: 0.6,
                note_id: None,
            },
        ];
        let mut midi_out = Vec::with_capacity(16);
        assert!(compiled.process(&dry, &mut output, &midi_in, &mut midi_out, 64, &[]));

        // A receives Input events sorted (5, 20) and shifts them by +2.
        let a_events = a_received.lock().unwrap();
        let a_offsets: Vec<u32> = a_events.iter().map(MidiEvent::offset).collect();
        assert_eq!(a_offsets, vec![5, 20]);
        drop(a_events);

        // B merges Input's events (5, 20) with A's shifted events (7, 22), sorted in time order.
        let b_events = b_received.lock().unwrap();
        let b_offsets: Vec<u32> = b_events.iter().map(MidiEvent::offset).collect();
        assert_eq!(b_offsets, vec![5, 7, 20, 22]);
        let b_keys: Vec<u8> = b_events
            .iter()
            .map(|event| match *event {
                MidiEvent::NoteOn { key, .. } => key,
                _ => panic!("unexpected event"),
            })
            .collect();
        assert_eq!(b_keys, vec![48, 48, 60, 60]);
        drop(b_events);

        // Output forwards B's MIDI output unchanged.
        let output_offsets: Vec<u32> = midi_out.iter().map(MidiEvent::offset).collect();
        assert_eq!(output_offsets, vec![5, 7, 20, 22]);

        compiled.all_notes_off();
        assert_eq!(*panic_calls.lock().unwrap(), 2);
    }

    #[test]
    fn midi_connection_channel_filter_filters_and_updates_live_without_recompiling() {
        let mut graph = Graph::new();
        graph.add_node(GraphNode::input(1, "Entrée")).unwrap();
        graph.add_node(GraphNode::output(2, "Sortie")).unwrap();
        let filter = Arc::new(ConnectionMidiFilter::new(Some(2)));
        graph
            .connect_with_controls(
                PortRef { node: 1, port: 0 },
                PortRef { node: 2, port: 0 },
                PortType::Midi,
                None,
                Some(Arc::clone(&filter)),
            )
            .unwrap();
        let mut processors = HashMap::new();
        let mut compiled = graph.compile(64, &mut processors).expect("compile");

        let dry_l = [0.0f32; 64];
        let dry_r = [0.0f32; 64];
        let dry: [&[f32]; 2] = [&dry_l, &dry_r];
        let mut out_l = [0.0f32; 64];
        let mut out_r = [0.0f32; 64];
        let mut output: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
        let midi_in = [
            MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key: 60,
                velocity: 0.8,
                note_id: None,
            },
            MidiEvent::NoteOn {
                offset: 1,
                channel: 1,
                key: 61,
                velocity: 0.8,
                note_id: None,
            },
            MidiEvent::NoteOn {
                offset: 2,
                channel: 15,
                key: 62,
                velocity: 0.8,
                note_id: None,
            },
        ];
        let mut midi_out = Vec::with_capacity(16);
        assert!(compiled.process(&dry, &mut output, &midi_in, &mut midi_out, 64, &[]));
        let keys: Vec<u8> = midi_out
            .iter()
            .map(|event| match *event {
                MidiEvent::NoteOn { key, .. } => key,
                _ => panic!("unexpected event"),
            })
            .collect();
        assert_eq!(keys, vec![61], "channel 2 filter should keep only MIDI channel 2");

        // Changing the shared filter is read on the next block without recompiling the graph.
        filter.set(Some(16));
        assert!(compiled.process(&dry, &mut output, &midi_in, &mut midi_out, 64, &[]));
        let keys: Vec<u8> = midi_out
            .iter()
            .map(|event| match *event {
                MidiEvent::NoteOn { key, .. } => key,
                _ => panic!("unexpected event"),
            })
            .collect();
        assert_eq!(keys, vec![62], "channel 16 filter should keep only MIDI channel 16");

        filter.set(None);
        assert!(compiled.process(&dry, &mut output, &midi_in, &mut midi_out, 64, &[]));
        assert_eq!(midi_out.len(), 3, "no filter should keep every channel");

        filter.set(Some(2));
        assert!(!filter.allows(&midi_in[0]));
        assert!(filter.allows(&midi_in[1]));
        assert_eq!(sanitize_midi_channel_filter(None), None);
        assert_eq!(sanitize_midi_channel_filter(Some(0)), None);
        assert_eq!(sanitize_midi_channel_filter(Some(1)), Some(1));
        assert_eq!(sanitize_midi_channel_filter(Some(16)), Some(16));
        assert_eq!(sanitize_midi_channel_filter(Some(17)), None);
    }

    #[test]
    fn mixer_control_sanitizes_values() {
        let control = MixerControl::new(1);
        control.set_lane(
            0,
            MixerLaneSettings {
                gain: f32::NAN,
                pan: 12.0,
                mute: true,
                solo: false,
            },
        );
        let lane = control.lane(0);
        assert_eq!(lane.gain, 1.0);
        assert_eq!(lane.pan, 1.0);
        assert!(lane.mute);
        assert_eq!(control.lane(5), MixerLaneSettings::default());
    }

    #[test]
    fn sort_midi_events_orders_a_full_reversed_block_stably() {
        let note = |offset: u32, key: u8| MidiEvent::NoteOn {
            offset,
            channel: 0,
            key,
            velocity: 0.5,
            note_id: None,
        };
        // Worst case for the old insertion sort: a full block in descending offset order.
        let mut events: Vec<MidiEvent> = (0..MIDI_BLOCK_CAPACITY)
            .map(|index| note((MIDI_BLOCK_CAPACITY - 1 - index) as u32, (index % 128) as u8))
            .collect();
        sort_midi_events(&mut events);
        assert!(events.windows(2).all(|pair| pair[0].offset() <= pair[1].offset()));
        assert_eq!(events[0].offset(), 0);
        assert_eq!(events[MIDI_BLOCK_CAPACITY - 1].offset(), (MIDI_BLOCK_CAPACITY - 1) as u32);
        // Equal offsets keep their original relative order (stable sort).
        let mut ties = vec![note(0, 1), note(0, 2), note(0, 3)];
        sort_midi_events(&mut ties);
        let keys: Vec<u8> = ties.iter().filter_map(|event| event.key()).collect();
        assert_eq!(keys, vec![1, 2, 3]);
    }
}
