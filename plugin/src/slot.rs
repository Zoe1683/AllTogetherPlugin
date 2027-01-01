//! Graph-based plugin host for the AllTogetherPlugin plugin (milestone 6).
//!
//! The host owns an editable node graph (`Entrée`, `Sortie`, `Plugin`, `Mixeur`) and replaces
//! the single plugin slot of milestones 2-5. The graph model and the compiled execution engine
//! live in `host-core::graph`; this module adds the hosting-specific parts:
//!
//! - a background "loader" thread owns the editable graph plan, loads/configures hosted plugins,
//!   binds the 32 generic host parameters across plugin nodes, compiles the graph with
//!   `host-core` and publishes it to the audio thread through an atomic pointer;
//! - the audio thread only reads the active compiled graph (atomic swap, no allocation, no lock)
//!   and crossfades over 5 ms when a new graph is installed (no click when adding/removing or
//!   reconnecting a node while playing);
//! - the generic host parameters (P1..P32) are bound sequentially across plugin nodes in graph
//!   order; edits made in a hosted plugin's own UI are forwarded back to the host through a
//!   lock-free pending table.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam::queue::ArrayQueue;
use host_core::i18n::{tr, Language};
use host_core::tr_fmt;
use host_core::graph::{
    mixer_parameter_default_normalized, mixer_parameter_display, mixer_parameter_from_settings,
    mixer_parameter_id, mixer_parameter_lane_kind, sanitize_connection_gain,
    sanitize_midi_channel_filter, CompiledGraph,
    Connection, ConnectionGainControl, ConnectionMidiFilter, Graph, GraphError, GraphNode,
    GraphPluginNode, MixerControl, MixerHostBinding, MixerLaneSettings, MixerParamKind,
    ModuleHostBinding, NodeId, NodeKind, PortRef, PortType, INPUT_NODE_ID, MAX_LATENCY_SAMPLES,
    MAX_OUTPUT_PORTS, MIDI_BLOCK_CAPACITY, MIXER_PARAMETER_MAX_LANES, OUTPUT_NODE_ID,
};
use host_core::macros::{
    load_macro_value, sanitize_unit, store_macro_value, AftertouchState, MacroAssignment,
    MacroAssignmentId, MacroCurve, MacroDefinition, MacroId, MacroPlan, MidiCcState,
    NodeMacroContext, MACRO_POOL_COUNT, MAX_ASSIGNMENTS_PER_MACRO, UNSET_TARGET_PARAMETER,
};
use host_core::modules::{
    aftertouch_source_id, aftertouch_source_is_poly, create_builtin_module,
    is_aftertouch_source_id, is_midi_cc_source_id, is_modulator_source_id,
    midi_cc_source_controller, midi_cc_source_id, module_parameter_descriptor,
    module_parameter_display, modulator_source_id, modulator_source_node, BuiltinModule,
    ModuleControl, ModuleKind, ModuleState, SplitterRule, TransportState,
    MODULE_SEQUENCER_MAX_STEPS, MODULE_SPLITTER_RULE_COUNT,
};
use host_core::{
    AudioBusInfo, AudioInputBus, AudioOutputBus, InstanceInfo, MidiEvent, ParamChange, ParamId,
    ParameterEditCallback, PluginEditor, PluginInstance, PluginParamInfo, ProcessBuffers,
};
use crate::patch::{
    decode_blob, encode_blob, PersistedPatch, SavedConnection, SavedMacro, SavedMacroAssignment,
    SavedMacroCurve, SavedMixerLane, SavedMixerNode, SavedModule, SavedNode, SavedNodeKind,
    SavedOutputNode, SavedPatch, SavedPluginNode, SavedPortType, SavedSplitterRule,
    PATCH_FORMAT_VERSION,
};

/// Maximum number of audio buses (input or output) accepted on a hosted plugin layout.
/// Large enough for multi-output instruments (e.g. HALion Sonic 16 buses, Kontakt 32 buses).
pub const MAX_BUSES: usize = 64;
/// Maximum number of channels per audio bus.
pub const MAX_CHANNELS: usize = 16;
/// Upper bound on the DAW maximum block size accepted by the host (protects preallocation).
pub const MAX_BLOCK_SIZE_LIMIT: usize = 1 << 20;
/// Fixed number of generic parameters exposed by the host plugin (P1..P32).
pub const EXPOSED_PARAMETER_COUNT: usize = 32;
/// Maximum number of lanes in a mixer node.
pub const MAX_MIXER_LANES: usize = 8;
/// Number of default macros created with a new patch / an old patch without macros.
pub const DEFAULT_MACRO_COUNT: usize = 8;
/// Vibrant color palette cycled through when creating macros ([r, g, b]).
pub const MACRO_COLOR_PALETTE: [[u8; 3]; 8] = [
    [0, 212, 255],   // cyan électrique
    [255, 176, 0],   // jaune/orange vif
    [46, 230, 107],  // vert néon
    [255, 59, 157],  // rose vif
    [155, 92, 255],  // violet électrique
    [61, 123, 255],  // bleu vif
    [255, 77, 94],   // rouge corail
    [0, 224, 184],   // turquoise
];

/// Lock-free routing table from the fixed DAW macro pool slots (`Macro 1`..`Macro 16`) to the
/// atomic value of the macro currently occupying each slot. Updated on the loader thread when a
/// compiled graph is published; read from nih-plug parameter callbacks (audio or UI thread) and
/// never locks.
pub struct MacroPoolRouter {
    slots: [AtomicPtr<AtomicU32>; MACRO_POOL_COUNT],
    /// Number of `store()` calls currently between loading a slot pointer and finishing its
    /// atomic write. Used by `retire()` to reclaim replaced value atomics as soon as no callback
    /// can still hold a pointer to them.
    active_readers: AtomicUsize,
    /// Previous macro value atomics kept alive while a `store()` callback may still have loaded
    /// an old slot pointer just before the loader rerouted that slot. Only the loader thread locks
    /// this (never the audio thread or `store()`).
    retired: Mutex<Vec<Arc<AtomicU32>>>,
}

impl MacroPoolRouter {
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicPtr::new(null_mut())),
            active_readers: AtomicUsize::new(0),
            retired: Mutex::new(Vec::new()),
        }
    }

    /// Keeps replaced macro value atomics alive. Called on the loader thread after `route()` has
    /// published the new pointers (off the audio thread, never called by `store()`). When no
    /// `store()` callback is in flight the retired list can be reclaimed immediately, so
    /// repeatedly loading patches does not grow it without bound.
    fn retire(&self, values: Vec<Arc<AtomicU32>>) {
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        retired.extend(values);
        // SAFETY: readers increment `active_readers` with SeqCst before loading a slot pointer
        // and `route()` publishes with SeqCst; seeing zero here means every callback either
        // finished before the reroute or will load the new pointers.
        if self.active_readers.load(Ordering::SeqCst) == 0 {
            retired.clear();
        }
    }

    /// Clears every slot (no macro is routable).
    fn clear(&self) {
        for slot in &self.slots {
            slot.store(null_mut(), Ordering::Release);
        }
    }

    /// Releases the retired value atomics. Loader thread only, and only while the audio thread
    /// is parked or no compiled graph is installed: no `store()` callback can still hold a
    /// pointer to them.
    fn clear_retired(&self) {
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        retired.clear();
    }

    /// Routes pool `slot` to `target` (or clears it with `None`). Loader thread only.
    fn route(&self, slot: usize, target: Option<&Arc<AtomicU32>>) {
        let Some(entry) = self.slots.get(slot) else {
            return;
        };
        let pointer = match target {
            Some(value) => Arc::as_ptr(value) as *mut AtomicU32,
            None => null_mut(),
        };
        entry.store(pointer, Ordering::SeqCst);
    }

    /// Stores a normalized value coming from a DAW macro pool parameter (or its UI) into the
    /// atomic of the macro currently occupying `slot`. Lock-free and allocation-free.
    pub fn store(&self, slot: usize, normalized: f32) {
        let Some(entry) = self.slots.get(slot) else {
            return;
        };
        // Pairs with the SeqCst store in `route()` and the SeqCst load in `retire()`: a reader
        // that enters before a reroute is visible in `active_readers`, so the replaced atomic
        // stays alive until this guard is released.
        self.active_readers.fetch_add(1, Ordering::SeqCst);
        let pointer = entry.load(Ordering::SeqCst);
        if !pointer.is_null() {
            let value = if normalized.is_finite() {
                normalized.clamp(0.0, 1.0)
            } else {
                0.0
            };
            // SAFETY: a non-null pointer was produced by `Arc::as_ptr` for a macro value owned by
            // the loader's current plan / compiled graph / undo history. The router keeps
            // replaced values in `retired` until no `store()` callback is in flight, and
            // `AtomicU32::store` is valid through a shared reference; the load above
            // synchronizes with the SeqCst store in `route`.
            unsafe {
                (*pointer).store(value.to_bits(), Ordering::Release);
            }
        }
        self.active_readers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for MacroPoolRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Capacity of the lock-free hosted-plugin parameter-edit log (events are consumed by the UI
/// thread every frame, so 64 slots is far more than one frame of edits).
const HOSTED_EDIT_LOG_CAPACITY: usize = 64;
const EDIT_SLOT_EMPTY: u64 = 0;
const EDIT_SLOT_WRITING: u64 = 1;
const EDIT_SLOT_READY: u64 = 2;

/// Lock-free multi-producer / single-consumer log of parameter edits made from hosted plugins'
/// own interfaces. The audio thread (CLAP output events) and hosted-editor UI thread (VST3
/// `performEdit`) only perform atomic operations; the main UI thread drains it to implement
/// macro learn mode for **all** exposed plugin parameters (not just the first 32 generic slots).
pub struct HostedEditLog {
    states: [AtomicU64; HOSTED_EDIT_LOG_CAPACITY],
    data: [AtomicU64; HOSTED_EDIT_LOG_CAPACITY],
    /// Monotonic sequence number assigned to each recorded edit so the UI thread can recover the
    /// chronological order even when producers reuse slots out of index order.
    orders: [AtomicU64; HOSTED_EDIT_LOG_CAPACITY],
    next_order: AtomicU64,
}

impl HostedEditLog {
    pub fn new() -> Self {
        Self {
            states: std::array::from_fn(|_| AtomicU64::new(EDIT_SLOT_EMPTY)),
            data: std::array::from_fn(|_| AtomicU64::new(0)),
            orders: std::array::from_fn(|_| AtomicU64::new(0)),
            next_order: AtomicU64::new(0),
        }
    }

    /// Records one parameter edit (`node_id`, plugin parameter id). Lock-free and allocation-free:
    /// safe to call from the audio thread. Events are dropped if all slots are busy.
    pub fn record(&self, node_id: NodeId, parameter: ParamId) {
        let packed = (u64::from(node_id) << 32) | u64::from(parameter);
        for index in 0..HOSTED_EDIT_LOG_CAPACITY {
            if self.states[index]
                .compare_exchange(
                    EDIT_SLOT_EMPTY,
                    EDIT_SLOT_WRITING,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                continue;
            }
            let order = self.next_order.fetch_add(1, Ordering::Relaxed);
            self.data[index].store(packed, Ordering::Relaxed);
            self.orders[index].store(order, Ordering::Relaxed);
            self.states[index].store(EDIT_SLOT_READY, Ordering::Release);
            return;
        }
    }

    /// Drains pending edit events in chronological order (UI thread only). Each slot is released
    /// back to producers after it has been read.
    pub fn take_events(&self) -> Vec<(NodeId, ParamId)> {
        let mut events = Vec::new();
        for index in 0..HOSTED_EDIT_LOG_CAPACITY {
            if self.states[index].load(Ordering::Acquire) != EDIT_SLOT_READY {
                continue;
            }
            let packed = self.data[index].load(Ordering::Relaxed);
            let order = self.orders[index].load(Ordering::Relaxed);
            self.states[index].store(EDIT_SLOT_EMPTY, Ordering::Release);
            events.push((
                order,
                ((packed >> 32) as NodeId, packed as ParamId),
            ));
        }
        events.sort_by_key(|(order, _)| *order);
        events.into_iter().map(|(_, event)| event).collect()
    }
}

impl Default for HostedEditLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Default color of macro `index` (by creation/palette position).
pub fn default_macro_color(index: usize) -> [u8; 3] {
    MACRO_COLOR_PALETTE[index % MACRO_COLOR_PALETTE.len()]
}

/// Default eight macros ("Macro 1".."Macro 8", stable ids 1..=8, value 0).
fn default_macros() -> Vec<MacroDefinition> {
    (0..DEFAULT_MACRO_COUNT)
        .map(|index| {
            MacroDefinition::new(
                index as MacroId + 1,
                format!("Macro {}", index + 1),
                default_macro_color(index),
                0.0,
            )
        })
        .collect()
}

/// Length of the wet/dry ramp used when a compiled graph is installed or replaced (5 ms).
const FADE_SECONDS: f64 = 0.005;

/// Current values of the host's generic parameters, shared between the host wrapper (parameter
/// callbacks on audio/UI threads), the loader thread and the user interface.
pub struct HostParamState {
    values: [AtomicU32; EXPOSED_PARAMETER_COUNT],
    touched: [AtomicBool; EXPOSED_PARAMETER_COUNT],
}

/// Copyable snapshot of [`HostParamState`] handed to the loader thread for one build.
#[derive(Debug, Clone, Copy)]
pub struct HostParamSnapshot {
    values: [f32; EXPOSED_PARAMETER_COUNT],
    touched: [bool; EXPOSED_PARAMETER_COUNT],
}

impl HostParamSnapshot {
    /// Normalized host value for generic parameter `index` (`0.0` if out of range).
    pub fn value(&self, index: usize) -> f32 {
        self.values.get(index).copied().unwrap_or(0.0)
    }

    /// Whether generic parameter `index` was changed by automation / the user interface.
    pub fn is_touched(&self, index: usize) -> bool {
        self.touched.get(index).copied().unwrap_or(false)
    }
}

impl HostParamState {
    pub fn new() -> Self {
        Self {
            values: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
            touched: std::array::from_fn(|_| AtomicBool::new(false)),
        }
    }

    /// Stores the normalized value of generic parameter `index` (lock-free, audio-thread safe).
    pub fn store(&self, index: usize, normalized: f32, touched: bool) {
        let Some(slot) = self.values.get(index) else {
            return;
        };
        let normalized = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        slot.store(normalized.to_bits(), Ordering::Release);
        if touched {
            if let Some(flag) = self.touched.get(index) {
                flag.store(true, Ordering::Release);
            }
        }
    }

    /// Latest normalized value of generic parameter `index`.
    pub fn value(&self, index: usize) -> f32 {
        match self.values.get(index) {
            Some(slot) => f32::from_bits(slot.load(Ordering::Acquire)),
            None => 0.0,
        }
    }

    /// Whether generic parameter `index` was ever changed from its initial value.
    pub fn is_touched(&self, index: usize) -> bool {
        self.touched
            .get(index)
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    /// Atomically snapshots all 32 values for the loader thread (never the audio thread).
    pub fn snapshot(&self) -> HostParamSnapshot {
        let mut values = [0.0f32; EXPOSED_PARAMETER_COUNT];
        let mut touched = [false; EXPOSED_PARAMETER_COUNT];
        for index in 0..EXPOSED_PARAMETER_COUNT {
            values[index] = self.value(index);
            touched[index] = self.is_touched(index);
        }
        HostParamSnapshot { values, touched }
    }

    /// Bitmask of the generic parameters changed at least once (bit `i` = P index `i`).
    pub fn touched_mask(&self) -> u32 {
        let mut mask = 0u32;
        for (index, flag) in self.touched.iter().enumerate() {
            if flag.load(Ordering::Acquire) {
                mask |= 1u32 << index;
            }
        }
        mask
    }

    /// Restores the exact touched flags from `mask` (used when restoring older saved state
    /// that only carries the touched mask: a parameter saved at its default value does not
    /// trigger nih-plug's callback, and stale flags from a previous patch must be cleared).
    pub fn restore_touched_mask(&self, mask: u32) {
        for (index, flag) in self.touched.iter().enumerate() {
            flag.store(mask & (1u32 << index) != 0, Ordering::Release);
        }
    }

    /// Restores both the normalized values and the exact touched flags from a saved patch
    /// (used by preset loading and by project restore when the patch carries values).
    pub fn restore_values_and_touched(&self, values: &[f32], mask: u32) {
        for index in 0..EXPOSED_PARAMETER_COUNT {
            let value = values.get(index).copied().unwrap_or(0.0);
            let value = if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            };
            self.values[index].store(value.to_bits(), Ordering::Release);
            self.touched[index].store(mask & (1u32 << index) != 0, Ordering::Release);
        }
    }
}

impl Default for HostParamState {
    fn default() -> Self {
        Self::new()
    }
}

/// Callback from a hosted plugin's UI edit (native parameter id already mapped) to the generic
/// host parameter `index` and its new normalized value.
pub type HostEditCallback = Arc<dyn Fn(usize, f64) + Send + Sync>;

/// Mapping of one generic host parameter index to a hosted plugin parameter.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostedParamBinding {
    hosted_id: ParamId,
}

/// Public description (for the user interface) of one generic host parameter slot.
#[derive(Debug, Clone)]
pub struct ExposedParamInfo {
    /// Generic parameter index (`0..EXPOSED_PARAMETER_COUNT`, displayed as P1..P32).
    pub index: usize,
    /// Identifier of the plugin node this parameter belongs to (`None` when unbound).
    pub node_id: Option<NodeId>,
    /// Hosted parameter id, or `None` when this generic slot is not assigned.
    pub hosted_id: Option<ParamId>,
    pub title: String,
    pub default_normalized: f64,
    /// Hosted parameter value read when the graph was built.
    pub current_value: f64,
    /// Plugin-provided display string for `current_value`.
    pub display: String,
}

impl ExposedParamInfo {
    fn unbound(index: usize) -> Self {
        Self {
            index,
            node_id: None,
            hosted_id: None,
            title: String::new(),
            default_normalized: 0.0,
            current_value: 0.0,
            display: String::new(),
        }
    }
}

/// Capacity of the lock-free queue carrying direct parameter edits from the UI thread to the
/// audio thread for hosted plugins. When the queue is full the oldest pending edit is dropped so
/// the latest slider position always reaches the plugin.
pub const PLUGIN_PARAM_EDIT_QUEUE_CAPACITY: usize = 256;

/// Lock-free value cache and pending-edit queue of one hosted plugin instance. Shared between the
/// loader, the UI thread (parameter browser) and the audio thread; all operations are allocation-
/// free and never block.
struct PluginParamValues {
    /// Sorted `(hosted parameter id, parameter index)` pairs for binary-search lookup.
    lookup: Vec<(ParamId, u32)>,
    /// Latest normalized value of each parameter, indexed like `PluginInstance::parameter_info`.
    values: Vec<AtomicU32>,
}

impl PluginParamValues {
    fn new(param_infos: &[PluginParamInfo]) -> Self {
        let mut lookup: Vec<(ParamId, u32)> = param_infos
            .iter()
            .enumerate()
            .map(|(index, param)| (param.id, index as u32))
            .collect();
        lookup.sort_unstable_by_key(|(id, _)| *id);
        let values = param_infos
            .iter()
            .map(|param| {
                let value = if param.default_normalized.is_finite() {
                    param.default_normalized.clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                AtomicU32::new(value.to_bits())
            })
            .collect();
        Self { lookup, values }
    }

    fn index_of(&self, id: ParamId) -> Option<usize> {
        self.lookup
            .binary_search_by_key(&id, |(candidate, _)| *candidate)
            .ok()
            .map(|slot| self.lookup[slot].1 as usize)
    }

    fn store_index(&self, index: usize, value: f32) {
        let value = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(slot) = self.values.get(index) {
            slot.store(value.to_bits(), Ordering::Release);
        }
    }

    fn store(&self, id: ParamId, value: f32) {
        if let Some(index) = self.index_of(id) {
            self.store_index(index, value);
        }
    }

    fn value(&self, id: ParamId) -> Option<f32> {
        let index = self.index_of(id)?;
        let slot = self.values.get(index)?;
        Some(f32::from_bits(slot.load(Ordering::Acquire)))
    }
}

/// Shared handle for reading and editing the parameters of one hosted plugin node from the UI.
#[derive(Clone)]
pub struct PluginParameterHandle {
    values: Arc<PluginParamValues>,
    pending: Arc<ArrayQueue<(ParamId, f32)>>,
}

impl PartialEq for PluginParameterHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.values, &other.values)
    }
}

impl std::fmt::Debug for PluginParameterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginParameterHandle")
            .field("parameters", &self.values.values.len())
            .finish()
    }
}

impl PluginParameterHandle {
    fn new(param_infos: &[PluginParamInfo]) -> Self {
        Self {
            values: Arc::new(PluginParamValues::new(param_infos)),
            pending: Arc::new(ArrayQueue::new(PLUGIN_PARAM_EDIT_QUEUE_CAPACITY)),
        }
    }

    /// Latest known normalized value of hosted parameter `id` (UI thread).
    pub fn value(&self, id: ParamId) -> Option<f32> {
        self.values.value(id)
    }

    /// Records a normalized value in the shared cache without queuing an audio-thread edit
    /// (used when the plugin receives the value through the generic host parameter instead).
    pub fn record_value(&self, id: ParamId, value: f32) {
        self.values.store(id, value);
    }

    /// Records a normalized value and queues a direct plugin edit for the next audio block.
    /// Returns `false` only if the value is not finite or could not be queued.
    pub fn queue_value(&self, id: ParamId, value: f32) -> bool {
        if !value.is_finite() {
            return false;
        }
        let value = value.clamp(0.0, 1.0);
        self.values.store(id, value);
        if self.pending.push((id, value)).is_err() {
            // Drop the oldest pending edit so the latest value always gets through (the UI is
            // the only producer; the audio thread may drain concurrently).
            let _ = self.pending.pop();
            if self.pending.push((id, value)).is_err() {
                return false;
            }
        }
        true
    }

    fn set_index(&self, index: usize, value: f32) {
        self.values.store_index(index, value);
    }

    fn pop_pending(&self) -> Option<(ParamId, f32)> {
        self.pending.pop()
    }
}

/// Public description of one hosted plugin parameter that can be targeted by a macro assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct MacroParamInfo {
    pub id: ParamId,
    pub title: String,
    pub short_title: String,
    pub units: String,
    pub step_count: i32,
    pub default_normalized: f64,
    /// Live value cache + edit queue for hosted plugin parameters; `None` for built-in module
    /// parameters (edited through their `ModuleControl`).
    pub plugin_params: Option<PluginParameterHandle>,
}

fn macro_param_info(
    param: &PluginParamInfo,
    plugin_params: &PluginParameterHandle,
) -> Option<MacroParamInfo> {
    if param.hidden || param.read_only || !param.can_automate || param.is_bypass {
        return None;
    }
    Some(MacroParamInfo {
        id: param.id,
        title: param.title.clone(),
        short_title: param.short_title.clone(),
        units: param.units.clone(),
        step_count: param.step_count,
        default_normalized: param.default_normalized,
        plugin_params: Some(plugin_params.clone()),
    })
}

/// Public description of one macro shown in the strip and the matrix.
#[derive(Debug, Clone)]
pub struct MacroInfo {
    pub id: MacroId,
    pub name: String,
    pub color: [u8; 3],
    /// Shared normalized value atomic; the UI and the audio thread read/write it lock-free.
    pub value: Arc<AtomicU32>,
    /// Index in the fixed DAW automation pool (`0..MACRO_POOL_COUNT`), or `None` for UI-only macros.
    pub pool_slot: Option<usize>,
    /// Number of assignments targeting this macro (enabled or not).
    pub assignment_count: usize,
}

impl MacroInfo {
    pub fn value(&self) -> f32 {
        load_macro_value(&self.value)
    }

    pub fn set_value(&self, normalized: f32) {
        store_macro_value(&self.value, normalized);
    }

    pub fn assigned(&self) -> bool {
        self.assignment_count > 0
    }
}

/// Lock-free mapping from hosted plugin parameter ids to generic host parameter slots for one
/// live plugin instance. Updated on the loader thread during a rebuild; read from the plugin UI
/// thread (VST3 `performEdit`) or the audio thread (CLAP parameter output events).
struct HostedParamMapping {
    /// `0` = unbound, otherwise `(1 << 32) | hosted_id` so every `u32` id is representable.
    entries: [AtomicU64; EXPOSED_PARAMETER_COUNT],
    /// Last generic host-parameter value delivered to the plugin for each slot (f32 bits).
    /// `NaN` means unknown (new binding), forcing a resend if the slot is touched.
    host_last: [AtomicU32; EXPOSED_PARAMETER_COUNT],
}

impl HostedParamMapping {
    fn new() -> Self {
        Self {
            entries: std::array::from_fn(|_| AtomicU64::new(0)),
            host_last: std::array::from_fn(|_| AtomicU32::new(f32::NAN.to_bits())),
        }
    }

    fn store_bindings(&self, bindings: &[Option<HostedParamBinding>; EXPOSED_PARAMETER_COUNT]) {
        // Preserve the last delivered host value per hosted parameter id when bindings shift.
        let previous: Vec<(u32, f32)> = (0..EXPOSED_PARAMETER_COUNT)
            .filter_map(|index| {
                let raw = self.entries[index].load(Ordering::Acquire);
                (raw != 0).then(|| {
                    (
                        raw as u32,
                        f32::from_bits(self.host_last[index].load(Ordering::Acquire)),
                    )
                })
            })
            .collect();
        for (index, entry) in self.entries.iter().enumerate() {
            let raw = match bindings.get(index).copied().flatten() {
                Some(binding) => (1u64 << 32) | u64::from(binding.hosted_id),
                None => 0,
            };
            entry.store(raw, Ordering::Release);
            let last = match bindings.get(index).copied().flatten() {
                Some(binding) => previous
                    .iter()
                    .find(|(id, _)| *id == binding.hosted_id)
                    .map(|(_, value)| *value)
                    .unwrap_or(f32::NAN),
                None => f32::NAN,
            };
            self.host_last[index].store(last.to_bits(), Ordering::Release);
        }
    }

    fn host_index_for(&self, hosted_id: ParamId) -> Option<usize> {
        (0..EXPOSED_PARAMETER_COUNT).find(|&index| {
            let raw = self.entries[index].load(Ordering::Acquire);
            raw != 0 && (raw as u32) == hosted_id
        })
    }

    fn host_last(&self, index: usize) -> f32 {
        self.host_last
            .get(index)
            .map(|slot| f32::from_bits(slot.load(Ordering::Acquire)))
            .unwrap_or(f32::NAN)
    }

    /// Last host value delivered for `hosted_id` in the current bindings, or NaN when the
    /// parameter is not bound yet. Used to compute the resend mask without mutating the mapping
    /// before a rebuild succeeds.
    fn host_last_for(&self, hosted_id: ParamId) -> f32 {
        for index in 0..EXPOSED_PARAMETER_COUNT {
            let raw = self.entries[index].load(Ordering::Acquire);
            if raw != 0 && (raw as u32) == hosted_id {
                return self.host_last(index);
            }
        }
        f32::NAN
    }

    fn set_host_last(&self, index: usize, value: f32) {
        if let Some(slot) = self.host_last.get(index) {
            let value = if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                f32::NAN
            };
            slot.store(value.to_bits(), Ordering::Release);
        }
    }

    /// Stores the last delivered host value only when slot `index` is still bound to
    /// `hosted_id`. During a rebuild the loader updates the bindings before the audio thread
    /// swaps graphs; an old graph wrapper must not overwrite the bookkeeping of a newly shifted
    /// binding (which could make the new wrapper skip resending the correct value).
    fn set_host_last_for(&self, index: usize, hosted_id: ParamId, value: f32) {
        let bound = self.entries.get(index).is_some_and(|entry| {
            let raw = entry.load(Ordering::Acquire);
            raw != 0 && (raw as u32) == hosted_id
        });
        if bound {
            self.set_host_last(index, value);
        }
    }
}

/// Maximum number of simultaneously held notes tracked per hosted plugin (16 channels x 128
/// keys). Preallocated; overflow falls back to a full panic sweep so no note can stay stuck.
const HELD_NOTES_CAPACITY: usize = 16 * 128;

/// One note currently held by a hosted plugin, including its optional voice/note id so a panic
/// flush can release overlapping notes on the same channel/key accurately.
#[derive(Clone, Copy)]
struct HeldHostedNote {
    channel: u8,
    key: u8,
    note_id: Option<i32>,
}

/// Releases held notes matching a `NoteOff` (or zero-velocity `NoteOn`). A `note_id`
/// removes the exact entry when present and otherwise falls back to an untagged note on the
/// same channel/key, so asymmetric note ids never leave a note stuck.
fn release_held_note(
    active_notes: &mut Vec<HeldHostedNote>,
    channel: u8,
    key: u8,
    note_id: Option<i32>,
) {
    match note_id {
        Some(note_id) => {
            let before = active_notes.len();
            active_notes.retain(|note| {
                !(note.channel == channel && note.key == key && note.note_id == Some(note_id))
            });
            if active_notes.len() == before {
                if let Some(position) = active_notes.iter().position(|note| {
                    note.channel == channel && note.key == key && note.note_id.is_none()
                }) {
                    active_notes.remove(position);
                }
            }
        }
        None => active_notes.retain(|note| !(note.channel == channel && note.key == key)),
    }
}

/// Applies MIDI events to the preallocated held-note table without allocating. Sets
/// `overflow` when a `NoteOn` cannot be tracked so the panic flush performs a full sweep.
fn update_held_notes(
    active_notes: &mut Vec<HeldHostedNote>,
    overflow: &mut bool,
    midi_in: &[MidiEvent],
) {
    if active_notes.len() > HELD_NOTES_CAPACITY {
        // Defensive: never let a corrupted table bypass the preallocated bound.
        active_notes.truncate(HELD_NOTES_CAPACITY);
        *overflow = true;
    }
    for event in midi_in {
        match *event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                note_id,
                ..
            } => {
                let channel = channel.min(15);
                let key = key.min(127);
                if velocity > 0.0 {
                    if !active_notes
                        .iter()
                        .any(|note| note.channel == channel && note.key == key && note.note_id == note_id)
                    {
                        if active_notes.len() < HELD_NOTES_CAPACITY {
                            active_notes.push(HeldHostedNote {
                                channel,
                                key,
                                note_id,
                            });
                        } else {
                            // Table full (e.g. many overlapping note ids): remember to send a
                            // full panic sweep on flush so this note cannot stay stuck.
                            *overflow = true;
                        }
                    }
                } else {
                    release_held_note(active_notes, channel, key, note_id);
                }
            }
            MidiEvent::NoteOff {
                channel,
                key,
                note_id,
                ..
            } => {
                release_held_note(active_notes, channel.min(15), key.min(127), note_id);
            }
            MidiEvent::ControlChange {
                channel,
                controller: 120 | 123,
                ..
            } => {
                let channel = channel.min(15);
                active_notes.retain(|note| note.channel != channel);
            }
            _ => {}
        }
    }
}

/// Mutable processing state of a hosted plugin instance. It is accessed exclusively by the audio
/// thread while the compiled graph containing it is active, and by the loader thread only when no
/// graph using it is active (creation, state capture while paused/inactive, final drop).
struct HostedPluginInner {
    plugin: Box<dyn PluginInstance>,
    max_block_size: usize,
    /// Scratch for MIDI output events used while flushing note-offs (preallocated).
    midi_out: Vec<MidiEvent>,
    /// Notes currently held by the plugin (preallocated capacity, no audio-thread allocation).
    active_notes: Vec<HeldHostedNote>,
    /// Preallocated `NoteOff` list sent when flushing held notes.
    panic_events: Vec<MidiEvent>,
    /// One-sample silence buffers for every input channel, used when flushing note-offs.
    panic_in_channels: Vec<Vec<f32>>,
    /// One-sample silence buffers for every output channel, used when flushing note-offs.
    panic_out_channels: Vec<Vec<f32>>,
    /// True when a NoteOn could not be stored in the active-note table; the panic flush then
    /// sends a full NoteOff sweep and All Notes Off for every channel.
    notes_overflow: bool,
    input_bus_channel_counts: Vec<usize>,
    output_bus_channel_counts: Vec<usize>,
    stopped: bool,
}

impl HostedPluginInner {
    /// Updates the active-note table from the MIDI events sent to this plugin.
    fn update_active_notes(&mut self, midi_in: &[MidiEvent]) {
        update_held_notes(&mut self.active_notes, &mut self.notes_overflow, midi_in);
    }

    /// Processes one graph block from `inputs` into `outputs` with the precomputed parameter
    /// changes (generic host parameters and macro contributions) for this block.
    #[allow(clippy::too_many_arguments)]
    fn process<'a>(
        &'a mut self,
        inputs: &'a [AudioInputBus<'a>],
        outputs: &'a mut [AudioOutputBus<'a>],
        midi_in: &'a [MidiEvent],
        midi_out: &'a mut Vec<MidiEvent>,
        num_samples: usize,
        param_changes: &'a [ParamChange],
        bypass: bool,
        transport: host_core::modules::TransportState,
    ) -> bool {
        if bypass {
            return pass_through_block(inputs, outputs, midi_in, midi_out, num_samples);
        }
        if num_samples == 0 {
            return true;
        }
        if num_samples > self.max_block_size {
            return false;
        }
        self.update_active_notes(midi_in);
        midi_out.clear();
        let mut buffers = ProcessBuffers {
            num_samples,
            inputs,
            outputs,
            midi_in,
            midi_out,
            param_changes,
            transport,
        };
        self.plugin.process(&mut buffers).is_ok()
    }

    /// Sends `NoteOff` events for every note currently held by the plugin, using a preallocated
    /// one-sample silent block so the plugin sees the releases without allocating.
    fn flush_notes_off(&mut self) {
        let Self {
            plugin,
            midi_out,
            active_notes,
            panic_events,
            panic_in_channels,
            panic_out_channels,
            notes_overflow,
            input_bus_channel_counts,
            output_bus_channel_counts,
            ..
        } = self;
        panic_events.clear();
        for held in active_notes.drain(..) {
            panic_events.push(MidiEvent::NoteOff {
                offset: 0,
                channel: held.channel,
                key: held.key,
                velocity: 0.0,
                note_id: held.note_id,
            });
        }
        if *notes_overflow {
            *notes_overflow = false;
            // Some notes could not be tracked: sweep every key on every channel and send All
            // Notes Off as a safety net so nothing is left sounding.
            for channel in 0..16u8 {
                for key in 0..128u8 {
                    panic_events.push(MidiEvent::NoteOff {
                        offset: 0,
                        channel,
                        key,
                        velocity: 0.0,
                        note_id: None,
                    });
                }
                panic_events.push(MidiEvent::ControlChange {
                    offset: 0,
                    channel,
                    controller: 123,
                    value: 0,
                });
            }
        }
        if panic_events.is_empty() {
            return;
        }
        midi_out.clear();
        let max_channels = MAX_BUSES * MAX_CHANNELS;
        let total_in = panic_in_channels.len().min(max_channels);
        let mut in_slices: [&[f32]; MAX_BUSES * MAX_CHANNELS] = [&[]; MAX_BUSES * MAX_CHANNELS];
        for (slot, channel) in in_slices.iter_mut().take(total_in).zip(panic_in_channels.iter())
        {
            *slot = &channel[..1];
        }
        let input_bus_count = input_bus_channel_counts.len().min(MAX_BUSES);
        let mut in_buses: [AudioInputBus<'_>; MAX_BUSES] =
            std::array::from_fn(|_| AudioInputBus { channels: &[] });
        let mut rest_in: &[&[f32]] = &in_slices[..total_in];
        for (bus, &count) in in_buses
            .iter_mut()
            .take(input_bus_count)
            .zip(input_bus_channel_counts.iter())
        {
            let count = count.min(MAX_CHANNELS).min(rest_in.len());
            let (head, tail) = rest_in.split_at(count);
            rest_in = tail;
            *bus = AudioInputBus { channels: head };
        }

        let total_out = panic_out_channels.len().min(max_channels);
        let mut out_slices: [MaybeUninit<&mut [f32]>; MAX_BUSES * MAX_CHANNELS] =
            std::array::from_fn(|_| MaybeUninit::uninit());
        for (slot, channel) in out_slices
            .iter_mut()
            .take(total_out)
            .zip(panic_out_channels.iter_mut())
        {
            slot.write(&mut channel[..1]);
        }
        // SAFETY: the first `total_out` slots were initialized in the loop above.
        let out_slices: &mut [&mut [f32]] =
            unsafe { assume_init_mut_slice(&mut out_slices[..total_out]) };
        let output_bus_count = output_bus_channel_counts.len().min(MAX_BUSES);
        let mut out_buses: [MaybeUninit<AudioOutputBus<'_>>; MAX_BUSES] =
            std::array::from_fn(|_| MaybeUninit::uninit());
        let mut rest_out: &mut [&mut [f32]] = out_slices;
        for (bus_slot, &count) in out_buses
            .iter_mut()
            .take(output_bus_count)
            .zip(output_bus_channel_counts.iter())
        {
            let count = count.min(MAX_CHANNELS).min(rest_out.len());
            let (head, tail) = rest_out.split_at_mut(count);
            rest_out = tail;
            bus_slot.write(AudioOutputBus { channels: head });
        }
        // SAFETY: the first `output_bus_count` slots were written in the loop above.
        let out_buses: &mut [AudioOutputBus<'_>] =
            unsafe { assume_init_mut_slice(&mut out_buses[..output_bus_count]) };
        let mut buffers = ProcessBuffers {
            num_samples: 1,
            inputs: &in_buses[..input_bus_count],
            outputs: out_buses,
            midi_in: panic_events.as_slice(),
            midi_out,
            param_changes: &[],
            transport: Default::default(),
        };
        let _ = plugin.process(&mut buffers);
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.plugin.stop();
    }
}

impl Drop for HostedPluginInner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Stable shared processing state of one hosted plugin node. It is owned by the loader's live
/// plugin table and shared with the compiled graph wrappers via `Arc`; rebuilding the graph for
/// an unrelated change (adding another plugin, connecting nodes, changing bypass...) creates new
/// wrappers around the same cores instead of reloading the plugins, so their presets, open
/// editor windows and held notes survive every graph edit.
struct HostedPluginCore {
    inner: UnsafeCell<HostedPluginInner>,
    /// Shared live parameter values and UI-to-audio edit queue of this plugin instance.
    parameters: PluginParameterHandle,
    /// Lock-free flag shared with the plugin backend, set when the plugin signals a latency change.
    latency_change_flag: Option<Arc<AtomicBool>>,
    /// Lock-free flag set by a CLAP plugin requesting its main-thread callback.
    host_callback_flag: Option<Arc<AtomicBool>>,
    /// Lock-free flag set by the plugin when it requests a restart / parameter or port rescan.
    restart_request_flag: Option<Arc<AtomicBool>>,
    /// Lock-free flag set when the plugin reports changed parameter values/titles.
    parameter_refresh_flag: Option<Arc<AtomicBool>>,
    /// Thread-safe main-thread callback service (uses the CLAP main handle, never the audio
    /// instance) so callbacks do not require pausing audio processing.
    host_callback_service: Option<Arc<dyn Fn() + Send + Sync>>,
}

// SAFETY: `HostedPluginCore` is shared between the loader thread (which only clones/removes the
// Arc and captures state while the audio thread is paused or no graph using it is installed) and
// the audio thread (which processes at most one compiled graph at a time). At no point do two
// threads access `inner` concurrently; the graph-swap protocol serializes old and new wrappers.
unsafe impl Send for HostedPluginCore {}
unsafe impl Sync for HostedPluginCore {}

impl HostedPluginCore {
    /// Wraps an already configured plugin and preallocates its processing scratch buffers.
    /// Must run on the loader thread before the core is published to the audio thread.
    fn new(
        plugin: Box<dyn PluginInstance>,
        max_block_size: usize,
        parameters: PluginParameterHandle,
    ) -> Result<Self, String> {
        if max_block_size == 0 || max_block_size > MAX_BLOCK_SIZE_LIMIT {
            return Err(tr_fmt!(
                "invalid maximum block size ({max_block_size}, expected 1..={MAX_BLOCK_SIZE_LIMIT})", "taille de bloc maximale invalide ({max_block_size}, attendu 1..={MAX_BLOCK_SIZE_LIMIT})"
            ));
        }
        let input_bus_channel_counts: Vec<usize> = plugin
            .audio_input_buses()
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        let output_bus_channel_counts: Vec<usize> = plugin
            .audio_output_buses()
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        let total_in: usize = input_bus_channel_counts.iter().sum();
        let total_out: usize = output_bus_channel_counts.iter().sum();
        let latency_change_flag = plugin.latency_change_flag();
        let host_callback_flag = plugin.host_callback_flag();
        let restart_request_flag = plugin.restart_request_flag();
        let parameter_refresh_flag = plugin.parameter_refresh_flag();
        let host_callback_service = plugin.host_callback_service();
        Ok(Self {
            parameters,
            latency_change_flag,
            host_callback_flag,
            restart_request_flag,
            parameter_refresh_flag,
            host_callback_service,
            inner: UnsafeCell::new(HostedPluginInner {
                plugin,
                max_block_size,
                midi_out: Vec::with_capacity(MIDI_BLOCK_CAPACITY),
                active_notes: Vec::with_capacity(HELD_NOTES_CAPACITY),
                panic_events: Vec::with_capacity(HELD_NOTES_CAPACITY * 2 + 16),
                panic_in_channels: (0..total_in).map(|_| vec![0.0f32; 1]).collect(),
                panic_out_channels: (0..total_out).map(|_| vec![0.0f32; 1]).collect(),
                notes_overflow: false,
                input_bus_channel_counts,
                output_bus_channel_counts,
                stopped: false,
            }),
        })
    }

    /// Starts processing on the hosted plugin (still on the loader thread, unique owner).
    fn start(&mut self) -> Result<(), String> {
        self.inner
            .get_mut()
            .plugin
            .start()
            .map_err(|err| tr_fmt!("could not start the plugin: {err}", "démarrage du plugin impossible : {err}"))
    }

    /// Returns unique mutable access to the inner state on the audio thread (or on the loader
    /// thread while no graph can process this core).
    #[allow(clippy::mut_from_ref)]
    fn inner_mut(&self) -> &mut HostedPluginInner {
        // SAFETY: see the `HostedPluginCore` safety comment. Callers are either the audio thread
        // processing the single active graph that owns a wrapper for this core, or the loader
        // when the audio thread is paused or no graph using this core is installed. The returned
        // reference is never held across calls or shared with another thread.
        unsafe { &mut *self.inner.get() }
    }

    /// Serializes the plugin state. Loader thread only, and only while the audio thread is paused
    /// or no compiled graph using this core is installed (see `Loader::capture_live_states` and
    /// `LoaderCommand::Deactivate`).
    fn capture_state(&self) -> host_core::Result<Vec<u8>> {
        // SAFETY: the safety precondition above guarantees no audio-thread access to `inner`
        // while this shared reference is read.
        let inner = unsafe { &*self.inner.get() };
        inner.plugin.state()
    }

    /// Whether the plugin signalled that its latency may have changed. Lock-free: safe to call
    /// from the loader thread at any time (does not touch `inner`).
    fn latency_change_pending(&self) -> bool {
        self.latency_change_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Whether the plugin requested its main-thread callback (lock-free flag read).
    fn host_callback_pending(&self) -> bool {
        self.host_callback_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Whether the plugin requested a restart / parameter or port rescan (lock-free flag read).
    fn restart_request_pending(&self) -> bool {
        self.restart_request_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Clears the restart request and tells the plugin it was handled. Loader thread only, while
    /// the audio thread is parked (same precondition as `capture_state`).
    fn take_restart_request(&self) -> bool {
        // SAFETY: the audio thread is parked or no graph using this core is installed.
        let inner = unsafe { &mut *self.inner.get() };
        inner.plugin.take_restart_request()
    }

    /// Whether the plugin reported changed parameter values/titles (lock-free flag read).
    fn parameter_refresh_pending(&self) -> bool {
        self.parameter_refresh_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Clears the parameter refresh request and lets the plugin refresh its cached metadata.
    /// Loader thread only, while the audio thread is parked.
    fn take_parameter_refresh(&self) -> bool {
        // SAFETY: the audio thread is parked or no graph using this core is installed.
        let inner = unsafe { &mut *self.inner.get() };
        inner.plugin.take_parameter_refresh()
    }

    /// Re-reads the current value of every parameter into the shared UI cache. Loader thread
    /// only, while the audio thread is parked (same precondition as `capture_state`).
    fn refresh_parameter_values(&self, param_infos: &[PluginParamInfo]) {
        // SAFETY: the audio thread is parked or no graph using this core is installed.
        let inner = unsafe { &*self.inner.get() };
        for param in param_infos {
            if let Ok(value) = inner.plugin.parameter_value(param.id) {
                self.parameters.record_value(param.id, value as f32);
            }
        }
    }

    /// Services the plugin main-thread callback without touching the audio instance.
    fn service_host_callback(&self) {
        if let Some(service) = &self.host_callback_service {
            service();
        }
    }

    /// Clears the latency-change notification flag. Loader thread only.
    fn take_latency_changed(&self) -> bool {
        self.latency_change_flag
            .as_ref()
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel))
    }

    /// Re-reads the plugin latency. Loader thread only, and only while the audio thread is paused
    /// or no compiled graph using this core is installed (same precondition as `capture_state`).
    fn latency_samples(&self) -> u32 {
        // SAFETY: the safety precondition above guarantees no audio-thread access to `inner`
        // while this shared reference is read.
        let inner = unsafe { &*self.inner.get() };
        inner.plugin.latency_samples()
    }

    /// Reads the current normalized value of parameter `id`. Loader thread only, and only while
    /// the audio thread is paused or no compiled graph using this core is installed (same
    /// precondition as `capture_state`).
    fn parameter_value(&self, id: ParamId) -> Option<f64> {
        // SAFETY: the safety precondition above guarantees no audio-thread access to `inner`
        // while this shared reference is read.
        let inner = unsafe { &*self.inner.get() };
        let value = inner.plugin.parameter_value(id).ok();
        if let Some(value) = value {
            self.parameters.record_value(id, value as f32);
        }
        value
    }
}

/// Last value and per-block aggregate of one parameter targeted by macro assignments on a plugin
/// node (preallocated for the wrapper of one compiled graph).
struct MacroTargetState {
    parameter: ParamId,
    last: f32,
    active: bool,
    value: f32,
}

/// One wrapper around a [`HostedPluginCore`] placed in a compiled graph. The wrapper carries the
/// per-build host-parameter bindings, macro-target scratch and bypass flag; the heavy plugin
/// instance stays in the shared core.
struct HostedPlugin {
    core: Arc<HostedPluginCore>,
    /// Live parameter values and pending direct edits shared with the UI.
    parameters: PluginParameterHandle,
    /// Generic host parameter index -> hosted parameter binding (fixed at build time).
    bindings: [Option<HostedParamBinding>; EXPOSED_PARAMETER_COUNT],
    /// Last host value observed for each generic parameter (to detect changes in `process()`).
    host_last: [f32; EXPOSED_PARAMETER_COUNT],
    /// Shared parameter-id mapping and last delivered host values of the live instance.
    mapping: Arc<HostedParamMapping>,
    /// When true the node passes audio and MIDI through unchanged without calling the plugin.
    bypass: bool,
    /// Preallocated parameter-change list filled each block (never reallocates on the audio
    /// thread): at most one generic change per slot plus one macro change per target parameter.
    param_changes: Vec<ParamChange>,
    /// Unique parameters targeted by macro assignments on this node, sorted by parameter id.
    macro_targets: Vec<MacroTargetState>,
    /// Processing latency reported by the hosted plugin (samples) at build time.
    latency_samples: u32,
}

impl HostedPlugin {
    #[allow(clippy::too_many_arguments)]
    fn new(
        core: Arc<HostedPluginCore>,
        bindings: [Option<HostedParamBinding>; EXPOSED_PARAMETER_COUNT],
        host_snapshot: HostParamSnapshot,
        mapping: Arc<HostedParamMapping>,
        bypass: bool,
        resend_mask: u32,
        mut macro_targets: Vec<ParamId>,
        latency_samples: u32,
    ) -> Self {
        let host_last = std::array::from_fn(|index| {
            // Slots whose host value changed since the previous build are reset to NaN so the
            // next block resends the current value (NaN never equals a normalized value).
            if resend_mask & (1u32 << index) != 0 {
                f32::NAN
            } else {
                host_snapshot.value(index)
            }
        });
        macro_targets.sort_unstable();
        macro_targets.dedup();
        let macro_targets: Vec<MacroTargetState> = macro_targets
            .into_iter()
            .map(|parameter| MacroTargetState {
                parameter,
                last: f32::NAN,
                active: false,
                value: 0.0,
            })
            .collect();
        let param_changes = Vec::with_capacity(
            EXPOSED_PARAMETER_COUNT
                + macro_targets.len()
                + PLUGIN_PARAM_EDIT_QUEUE_CAPACITY,
        );
        let parameters = core.parameters.clone();
        Self {
            core,
            parameters,
            bindings,
            host_last,
            mapping,
            bypass,
            param_changes,
            macro_targets,
            latency_samples: latency_samples.min(MAX_LATENCY_SAMPLES),
        }
    }

    fn macro_target_active(&self, parameter: ParamId) -> bool {
        self.macro_targets
            .binary_search_by_key(&parameter, |target| target.parameter)
            .is_ok_and(|index| self.macro_targets[index].active)
    }

    /// Builds the preallocated parameter-change list for one block: macro contributions first
    /// (summed per target parameter and clamped to `0..=1`), then generic host parameter edits for
    /// parameters not currently overridden by an active macro. Lock-free and allocation-free.
    fn fill_param_changes(
        &mut self,
        control_values: &[f32],
        macros: NodeMacroContext<'_>,
    ) {
        self.param_changes.clear();
        let parameters = self.parameters.clone();
        for target in &mut self.macro_targets {
            target.active = false;
            target.value = 0.0;
        }
        for assignment in macros.assignments {
            if !assignment.enabled {
                continue;
            }
            let Ok(index) =
                self.macro_targets.binary_search_by_key(&assignment.parameter, |target| target.parameter)
            else {
                continue;
            };
            if let Some(contribution) = assignment.contribution(macros.macro_value(assignment.macro_index)) {
                let target = &mut self.macro_targets[index];
                target.active = true;
                target.value += contribution;
            }
        }
        for target in &mut self.macro_targets {
            if !target.active {
                // When no enabled assignment drives the target, forget the last sent value so a
                // future active assignment sends its value immediately.
                target.last = f32::NAN;
                continue;
            }
            let value = if target.value.is_finite() {
                target.value.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if !target.last.is_finite() || value != target.last {
                target.last = value;
                if self.param_changes.len() < self.param_changes.capacity() {
                    parameters.record_value(target.parameter, value);
                    self.param_changes.push(ParamChange {
                        id: target.parameter,
                        normalized: value as f64,
                        sample_offset: 0,
                    });
                }
            }
        }
        for index in 0..EXPOSED_PARAMETER_COUNT {
            let Some(binding) = self.bindings[index] else {
                continue;
            };
            if self.macro_target_active(binding.hosted_id) {
                // The macro drives this parameter for now; mark both the wrapper's and the
                // shared mapping's generic delivery as unknown so disabling or removing the
                // macro later always resends the generic host value (even when that value did
                // not change while the macro was overriding it).
                self.host_last[index] = f32::NAN;
                self.mapping
                    .set_host_last_for(index, binding.hosted_id, f32::NAN);
                continue;
            }
            let Some(&raw) = control_values.get(index) else {
                continue;
            };
            if !raw.is_finite() {
                continue;
            }
            let value = raw.clamp(0.0, 1.0);
            if value != self.host_last[index] {
                self.host_last[index] = value;
                self.mapping
                    .set_host_last_for(index, binding.hosted_id, value);
                if self.param_changes.len() < self.param_changes.capacity() {
                    parameters.record_value(binding.hosted_id, value);
                    self.param_changes.push(ParamChange {
                        id: binding.hosted_id,
                        normalized: value as f64,
                        sample_offset: 0,
                    });
                }
            }
        }
        // Direct parameter-browser edits queued by the UI thread take effect in the same block.
        while self.param_changes.len() < self.param_changes.capacity() {
            let Some((id, raw)) = parameters.pop_pending() else {
                break;
            };
            let value = if raw.is_finite() {
                raw.clamp(0.0, 1.0)
            } else {
                0.0
            };
            parameters.record_value(id, value);
            self.param_changes.push(ParamChange {
                id,
                normalized: value as f64,
                sample_offset: 0,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process<'a>(
        &'a mut self,
        inputs: &'a [AudioInputBus<'a>],
        outputs: &'a mut [AudioOutputBus<'a>],
        midi_in: &'a [MidiEvent],
        midi_out: &'a mut Vec<MidiEvent>,
        num_samples: usize,
        control_values: &'a [f32],
        macros: NodeMacroContext<'a>,
        transport: host_core::modules::TransportState,
    ) -> bool {
        if self.bypass {
            // A bypassed node never calls the hosted plugin, so generic/macro parameter
            // changes must not be recorded as delivered: the shared mapping keeps the last
            // values actually sent to the plugin so unbypassing resends the current ones.
            self.param_changes.clear();
        } else {
            self.fill_param_changes(control_values, macros);
        }
        let Self {
            core,
            param_changes,
            bypass,
            ..
        } = self;
        let is_bypass = *bypass;
        // SAFETY: this wrapper belongs to the single active compiled graph being processed on
        // the audio thread; no other wrapper processes the same core concurrently.
        let inner = core.inner_mut();
        let processed = inner.process(
            inputs,
            outputs,
            midi_in,
            midi_out,
            num_samples,
            param_changes.as_slice(),
            is_bypass,
            transport,
        );
        if !processed && !is_bypass {
            // The block was rejected or the plugin failed: forget what was considered delivered
            // so the next successful block resends the current parameter values.
            self.host_last.fill(f32::NAN);
            for target in &mut self.macro_targets {
                target.last = f32::NAN;
            }
        }
        processed
    }

    fn all_notes_off(&mut self) {
        // SAFETY: called on the audio thread for the active graph (or by the main thread during
        // deactivate after processing has been stopped); no concurrent access to the core.
        self.core.inner_mut().flush_notes_off();
    }
}

impl GraphPluginNode for HostedPlugin {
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
        transport: host_core::modules::TransportState,
    ) -> bool {
        self.process(
            inputs,
            outputs,
            midi_in,
            midi_out,
            num_samples,
            control_values,
            macros,
            transport,
        )
    }

    fn all_notes_off(&mut self) {
        HostedPlugin::all_notes_off(self);
    }

    fn all_notes_off_on_graph_replace(&mut self) {
        // Always release the notes held by the plugin when the graph is replaced: an upstream
        // MIDI generator (arpeggiator, transpose, splitter, hosted MIDI plugin...) can disappear
        // in the edit without emitting the NoteOffs it was supposed to send.
        self.core.inner_mut().flush_notes_off();
    }

    fn stop_node(&mut self) {
        // The plugin instance lives in the shared core and stops when the last wrapper/table
        // reference is dropped on the loader thread; stopping it here would kill the live
        // instance still used by the newly installed graph.
    }

    fn latency_samples(&self) -> u32 {
        if self.bypass {
            0
        } else {
            self.latency_samples
        }
    }
}

/// Returns the flat input channel `index` across all input buses.
fn flat_input_channel<'a>(inputs: &'a [AudioInputBus<'a>], mut index: usize) -> Option<&'a [f32]> {
    for bus in inputs {
        if index < bus.channels.len() {
            return bus.channels.get(index).copied();
        }
        index -= bus.channels.len();
    }
    None
}

/// Bypass processing: copies input channels to output channels with the same flat index (extra
/// outputs stay silent) and forwards the MIDI stream unchanged. No allocation, no lock, no log.
fn pass_through_block(
    inputs: &[AudioInputBus<'_>],
    outputs: &mut [AudioOutputBus<'_>],
    midi_in: &[MidiEvent],
    midi_out: &mut Vec<MidiEvent>,
    num_samples: usize,
) -> bool {
    let mut flat_index = 0usize;
    for bus in outputs.iter_mut() {
        for channel in bus.channels.iter_mut() {
            if channel.len() < num_samples {
                return false;
            }
            match flat_input_channel(inputs, flat_index).and_then(|source| source.get(..num_samples)) {
                Some(source) => channel[..num_samples].copy_from_slice(source),
                None => channel[..num_samples].fill(0.0),
            }
            flat_index += 1;
        }
    }
    midi_out.clear();
    for &event in midi_in {
        host_core::midi::push_midi_event_bounded(midi_out, event, MIDI_BLOCK_CAPACITY);
    }
    true
}

/// Processor used for a restored plugin node whose binary could not be found: keeps the node and
/// its connections in the compiled graph while producing silence.
struct MissingPluginNode;

impl GraphPluginNode for MissingPluginNode {
    fn process_node<'a>(
        &'a mut self,
        _inputs: &'a [AudioInputBus<'a>],
        outputs: &'a mut [AudioOutputBus<'a>],
        _midi_in: &'a [MidiEvent],
        midi_out: &'a mut Vec<MidiEvent>,
        _num_samples: usize,
        _control_values: &'a [f32],
        _macros: NodeMacroContext<'a>,
        _transport: host_core::modules::TransportState,
    ) -> bool {
        for bus in outputs.iter_mut() {
            for channel in bus.channels.iter_mut() {
                channel.fill(0.0);
            }
        }
        midi_out.clear();
        true
    }

    fn all_notes_off(&mut self) {}

    fn stop_node(&mut self) {}
}

/// Splits a contiguous `&mut [MaybeUninit<T>]` into `&mut [T]`.
///
/// # Safety
/// The caller must have initialized every element of `slots`; each element is only read after
/// this call. `MaybeUninit<T>` has the same size and alignment as `T`.
unsafe fn assume_init_mut_slice<T>(slots: &mut [MaybeUninit<T>]) -> &mut [T] {
    // SAFETY: guaranteed by the caller's contract; all values are valid `T` and the aliasing
    // rules are those of the original mutable borrow of `slots`.
    &mut *(&mut slots[..] as *mut [MaybeUninit<T>] as *mut [T])
}
/// Linear wet/dry ramp used to avoid clicks when a compiled graph is installed or replaced.
pub struct WetFade {
    gain: f32,
    target: f32,
    step: f32,
}

impl WetFade {
    fn new() -> Self {
        Self {
            gain: 0.0,
            target: 1.0,
            step: 1.0 / 240.0,
        }
    }

    /// Sets the ramp step for a 5 ms fade at `sample_rate`.
    fn set_sample_rate(&mut self, sample_rate: f64) {
        let len = if sample_rate.is_finite() && sample_rate > 0.0 {
            (sample_rate * FADE_SECONDS).max(1.0)
        } else {
            240.0
        };
        self.step = (1.0 / len) as f32;
    }

    fn reset(&mut self) {
        self.gain = 0.0;
        self.target = 1.0;
    }

    /// Wet mix gain after `samples` samples of the current ramp.
    fn value_after(&self, samples: usize) -> f32 {
        let delta = self.step * samples as f32;
        if self.target >= self.gain {
            (self.gain + delta).min(self.target)
        } else {
            (self.gain - delta).max(self.target)
        }
    }

    /// Wet mix gain for sample index `sample_index` within the current block.
    fn gain_at(&self, sample_index: usize) -> f32 {
        self.value_after(sample_index)
    }

    fn advance(&mut self, samples: usize) {
        self.gain = self.value_after(samples);
    }
}

/// Information shown in the user interface for one graph node.
#[derive(Clone)]
pub struct NodeStatus {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    /// Channel count of each audio input port.
    pub audio_inputs: Vec<usize>,
    /// Channel count of each audio output port.
    pub audio_outputs: Vec<usize>,
    /// Plugin-provided name of each audio input bus (empty/fallback labels if unavailable).
    pub audio_input_names: Vec<String>,
    /// Plugin-provided name of each audio output bus (empty/fallback labels if unavailable).
    pub audio_output_names: Vec<String>,
    /// Number of MIDI input ports (0 or 1; the first declared port is used).
    pub midi_inputs: usize,
    /// Number of MIDI output ports (0 or 1; the first declared port is used).
    pub midi_outputs: usize,
    /// Plugin format ("VST3"/"CLAP") for plugin nodes.
    pub plugin_format: Option<String>,
    /// Plugin identifier inside its binary/bundle (VST3 class id or CLAP plugin id).
    pub plugin_id: Option<String>,
    pub plugin_path: Option<PathBuf>,
    /// Shared handle to the plugin editor window (main/UI thread only).
    pub editor: Option<Arc<dyn PluginEditor>>,
    /// Shared lane controls for mixer nodes.
    pub mixer: Option<Arc<MixerControl>>,
    /// Automatable parameters of this plugin node that macro assignments can target (empty for
    /// non-plugin and missing nodes). Shared via `Arc` so cloning the UI snapshot every frame
    /// stays cheap even for plugins exposing thousands of parameters.
    pub parameters: Arc<Vec<MacroParamInfo>>,
    /// Top-left position of the node on the canvas (canvas coordinates).
    pub position: (f32, f32),
    /// True when the plugin binary could not be loaded on restore; the node and its connections
    /// are kept and the node produces silence.
    pub missing: bool,
    /// Whether the plugin node is bypassed (audio and MIDI pass through unchanged).
    pub bypass: bool,
    /// Processing latency of this node in samples (0 for non-plugin, bypassed or missing nodes).
    pub latency_samples: u32,
    /// Built-in module kind when `kind == NodeKind::Module`.
    pub module_kind: Option<ModuleKind>,
    /// Shared lock-free module control block when `kind == NodeKind::Module` (live parameter
    /// values, modulation output and phase shown by module node widgets and modulators).
    pub module: Option<Arc<ModuleControl>>,
}

impl std::fmt::Debug for NodeStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeStatus")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("audio_inputs", &self.audio_inputs)
            .field("audio_outputs", &self.audio_outputs)
            .field("midi_inputs", &self.midi_inputs)
            .field("midi_outputs", &self.midi_outputs)
            .field("plugin_format", &self.plugin_format)
            .field("plugin_id", &self.plugin_id)
            .field("plugin_path", &self.plugin_path)
            .field("editor", &self.editor.is_some())
            .field("mixer", &self.mixer)
            .field("parameters", &self.parameters.len())
            .field("position", &self.position)
            .field("missing", &self.missing)
            .field("bypass", &self.bypass)
            .field("latency_samples", &self.latency_samples)
            .field("module_kind", &self.module_kind)
            .field("module", &self.module)
            .finish()
    }
}

/// Snapshot of the compiled graph shown in the user interface.
#[derive(Debug, Clone)]
pub struct GraphInfo {
    /// Patch title shown in the top bar (saved with the project in a later milestone).
    pub title: String,
    /// Monotonic identifier incremented at each successful build (lets the UI apply hosted
    /// parameter defaults once per build).
    pub generation: u64,
    /// Total graph latency in samples announced to the DAW (includes branch alignment delays).
    pub latency_samples: u32,
    /// DAW sample rate used for the current compiled graph (for latency display in ms).
    pub sample_rate: f64,
    pub nodes: Vec<NodeStatus>,
    pub connections: Vec<Connection>,
    /// Shared lock-free gain controls for each audio connection (missing = unity gain).
    pub connection_gains: HashMap<Connection, Arc<ConnectionGainControl>>,
    /// Shared lock-free MIDI channel filters for each MIDI connection (missing = all channels).
    pub connection_midi_filters: HashMap<Connection, Arc<ConnectionMidiFilter>>,
    /// Description of the 32 generic host parameters and their hosted bindings.
    pub params: Vec<ExposedParamInfo>,
    /// Macro definitions in display order, with shared value atomics.
    pub macros: Vec<MacroInfo>,
    /// Macro-to-parameter assignments (including rows whose target node/parameter is missing).
    pub macro_assignments: Vec<MacroAssignment>,
    /// Shared normalized values of incoming MIDI CCs (used as matrix modulation sources).
    pub midi_cc: Arc<MidiCcState>,
    /// Shared normalized values of incoming DAW aftertouch (channel and poly pressure).
    pub aftertouch: Arc<AftertouchState>,
}

/// Snapshot of the slot state for the user interface (never touched by the audio thread).
#[derive(Debug, Clone, Default)]
pub struct SlotStatus {
    pub graph: Option<GraphInfo>,
    pub loading: bool,
    pub error: Option<String>,
    /// Whether an undo / redo command on the graph plan is available.
    pub can_undo: bool,
    pub can_redo: bool,
}

/// Commands sent by the user interface / main thread to the loader thread.
// ModuleState embeds the fixed-size step-sequencer table and wavetable/sample fields, so command
// variants carrying it are larger than the simple commands; commands are queued off the audio
// thread, where the extra size is irrelevant.
#[allow(clippy::large_enum_variant)]
pub enum LoaderCommand {
    Activate {
        sample_rate: f64,
        max_block_size: usize,
    },
    Deactivate,
    AddPlugin {
        path: PathBuf,
        /// Scanned plugin class id (VST3 class id or CLAP plugin id); empty selects the first.
        plugin_id: String,
        position: Option<(f32, f32)>,
    },
    AddMixer {
        lanes: usize,
        position: Option<(f32, f32)>,
    },
    /// Adds a built-in module node at an explicit or automatic canvas position (undoable).
    AddModule {
        kind: ModuleKind,
        position: Option<(f32, f32)>,
    },
    /// Duplicates a plugin, mixer or module node with its settings/state at a nearby free canvas
    /// position (undoable).
    DuplicateNode {
        node: NodeId,
    },
    /// Updates one normalized module parameter live (without rebuilding the graph), persists and
    /// records an undo step (coalesced during knob drags).
    SetModuleParameter {
        node: NodeId,
        parameter: ParamId,
        normalized: f32,
    },
    /// Updates one step-sequencer step (`0..=63`) live, persists and records an undo step
    /// (coalesced while dragging across the step bars).
    SetSequencerStep {
        node: NodeId,
        index: usize,
        normalized: f32,
    },
    /// Replaces the module-specific state (channel mask / splitter rules) live, persists and
    /// records an undo step.
    SetModuleState {
        node: NodeId,
        state: ModuleState,
    },
    RemoveNode {
        node: NodeId,
    },
    Connect {
        from: PortRef,
        to: PortRef,
        kind: PortType,
    },
    Disconnect {
        from: PortRef,
        to: PortRef,
        kind: PortType,
    },
    SetMixerLane {
        node: NodeId,
        lane: usize,
        settings: MixerLaneSettings,
    },
    /// Changes the gain of one audio connection (linear, persisted and undoable without graph
    /// recompilation; the live atomic is updated immediately).
    SetConnectionGain {
        connection: Connection,
        gain: f32,
    },
    /// Changes the MIDI channel filter of one MIDI connection (`None` = all channels, `Some(1..=16)`
    /// = only that channel; persisted and undoable without graph recompilation).
    SetConnectionMidiFilter {
        connection: Connection,
        channel: Option<u8>,
    },
    MoveNode {
        node: NodeId,
        position: (f32, f32),
    },
    SetTitle {
        title: String,
    },
    /// Toggles the bypass flag of a plugin node (rebuilds the graph, undoable).
    SetBypass {
        node: NodeId,
        bypass: bool,
    },
    /// Changes the number of stereo audio outputs of the Output node to the DAW (`1..=32`,
    /// rebuilds the graph and is undoable). Connections to removed output ports are dropped.
    SetOutputPorts {
        node: NodeId,
        ports: usize,
    },
    /// Macro model edits (all undoable and persisted, compiled off the audio thread).
    AddMacro,
    RemoveMacro {
        macro_id: MacroId,
    },
    MoveMacro {
        macro_id: MacroId,
        to_index: usize,
    },
    RenameMacro {
        macro_id: MacroId,
        name: String,
    },
    SetMacroColor {
        macro_id: MacroId,
        color: [u8; 3],
    },
    AddMacroAssignment {
        macro_id: MacroId,
        node: NodeId,
        parameter: ParamId,
    },
    UpdateMacroAssignment {
        assignment: MacroAssignment,
    },
    RemoveMacroAssignment {
        assignment_id: MacroAssignmentId,
    },
    /// Restores a saved patch (nih-plug state load); handled on the loader thread.
    RestorePatch(SavedPatch),
    /// Rebuilds the UI snapshot in the active language (reusing live plugin instances).
    RefreshLocalization,
    Undo,
    Redo,
    /// A compiled graph handed back by the main thread or the audio thread for disposal.
    Recycle(Box<CompiledGraph>),
    /// Captures the live state of every hosted plugin into the persisted patch (used before a
    /// DAW save or preset export). The reply is sent once the patch is updated.
    CaptureStates {
        reply: Sender<bool>,
    },
    Shutdown,
}

/// State shared between the user interface, the main thread, the loader thread and the audio
/// thread.
///
/// `staging`, `active` and `retired` are the only fields touched by the audio thread, and only
/// through atomic operations.
pub struct SlotShared {
    staging: AtomicPtr<CompiledGraph>,
    active: AtomicPtr<CompiledGraph>,
    retired: AtomicPtr<CompiledGraph>,
    /// Loader request: the audio thread must stop touching hosted plugins (dry pass-through)
    /// until the flag is cleared so the loader can call `getState` safely.
    pause_requested: AtomicBool,
    /// Audio-thread acknowledgement that it is not accessing any hosted plugin (set after the
    /// previous block finished and before returning dry output; cleared on normal blocks).
    audio_paused: AtomicBool,
    /// True between `activate()` (host `initialize`) and `deactivate()`. While false the host is
    /// guaranteed not to be processing, so hosted plugin state can be captured without pausing.
    processing: AtomicBool,
    /// Serializes the loader's paused state-capture window (held while the audio thread is
    /// parked) with `PluginSlot::deactivate()`, which tears down the same hosted plugin cores on
    /// the DAW's thread. Never taken by the audio thread.
    pause_guard: Mutex<()>,
    /// Total latency (samples) of the currently published graph, read by the audio thread to
    /// report plugin delay compensation to the DAW (lock-free atomic).
    latency_samples: AtomicU32,
    /// Node ids of plugins/modules that returned a processing error, written lock-free by the
    /// audio thread and polled by the loader thread to display an error in the UI.
    faulted_nodes: ArrayQueue<NodeId>,
    /// UI request: release every MIDI note currently held by the hosted graph (Panic MIDI). Set
    /// lock-free by the main thread and consumed by the audio thread on its next processed block.
    midi_panic_requested: AtomicBool,
    /// Normalized values of incoming DAW MIDI control changes, shared between the audio thread
    /// (writes), the compiled macro plan and the matrix UI (reads).
    midi_cc: Arc<MidiCcState>,
    /// Normalized values of incoming DAW aftertouch (channel and poly pressure), shared like
    /// `midi_cc`.
    aftertouch: Arc<AftertouchState>,
    command_tx: Mutex<Sender<LoaderCommand>>,
    status: Mutex<SlotStatus>,
    /// Incremented after every `SlotStatus` update so the UI can reuse its snapshot instead of
    /// cloning the full graph description every frame (lock-free revision check).
    status_revision: AtomicU64,
    /// Bitmask of DAW macro-pool slots whose macro value was changed programmatically by the
    /// loader (for example when a new assignment adapts the macro to the plugin parameter value).
    /// Consumed once by the UI thread with `ParamSetter` so the host parameter follows.
    macro_pool_sync: AtomicU32,
}

impl SlotShared {
    fn lock_status(&self) -> MutexGuard<'_, SlotStatus> {
        // A poisoned status mutex only means a UI/loader panic happened; the data is still usable
        // and we must not panic (this is never the audio thread).
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sends a command to the loader thread. Called from the UI or main thread only.
    pub fn send(&self, command: LoaderCommand) {
        let tx = self
            .command_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // If the loader thread is gone (spawn failure or shutdown) there is nobody to receive the
        // command; ignoring the error keeps the host plugin functional as a pass-through.
        let _ = tx.send(command);
    }

    /// Snapshot of the slot status for the user interface.
    pub fn status(&self) -> SlotStatus {
        self.lock_status().clone()
    }

    fn set_latency_samples(&self, samples: u32) {
        self.latency_samples.store(samples, Ordering::Release);
    }

    /// Marks one DAW macro pool slot for resynchronisation by the UI thread. Loader thread only.
    fn mark_macro_pool_sync(&self, slot: usize) {
        if slot < MACRO_POOL_COUNT {
            self.macro_pool_sync.fetch_or(1u32 << slot, Ordering::Release);
        }
    }

    /// Returns and clears the macro pool slots whose values need to be pushed to the host
    /// parameters (`ParamSetter`). UI thread only.
    pub fn take_macro_pool_sync_mask(&self) -> u32 {
        self.macro_pool_sync.swap(0, Ordering::AcqRel)
    }

    /// Editor handles of every loaded plugin node, if any (UI/main thread only).
    pub fn current_editors(&self) -> Vec<Arc<dyn PluginEditor>> {
        self.lock_status()
            .graph
            .as_ref()
            .map(|graph| {
                graph
                    .nodes
                    .iter()
                    .filter_map(|node| node.editor.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Asks the loader thread to add a plugin node for `path` at an automatic canvas position.
    #[cfg(test)]
    pub fn request_add_plugin(&self, path: PathBuf) {
        self.request_add_plugin_at(path, None);
    }

    /// Asks the loader thread to add a plugin node for `path` at `position` (canvas coordinates,
    /// `None` for an automatic position).
    pub fn request_add_plugin_at(&self, path: PathBuf, position: Option<(f32, f32)>) {
        self.request_add_plugin_with_id(path, String::new(), position);
    }

    /// Asks the loader thread to add the plugin class `plugin_id` of `path` at `position`.
    /// Needed for shell modules (e.g. Waves WaveShell) that expose several classes from one file.
    pub fn request_add_plugin_with_id(
        &self,
        path: PathBuf,
        plugin_id: String,
        position: Option<(f32, f32)>,
    ) {
        self.send(LoaderCommand::AddPlugin {
            path,
            plugin_id,
            position,
        });
    }

    /// Asks the loader thread to add a mixer node with `lanes` lanes at an automatic position.
    #[cfg(test)]
    pub fn request_add_mixer(&self, lanes: usize) {
        self.request_add_mixer_at(lanes, None);
    }

    /// Asks the loader thread to add a mixer node with `lanes` lanes at `position`.
    pub fn request_add_mixer_at(&self, lanes: usize, position: Option<(f32, f32)>) {
        self.send(LoaderCommand::AddMixer { lanes, position });
    }

    /// Asks the loader thread to add a built-in module node at `position` (automatic if `None`).
    pub fn request_add_module_at(&self, kind: ModuleKind, position: Option<(f32, f32)>) {
        self.send(LoaderCommand::AddModule { kind, position });
    }

    /// Asks the loader thread to duplicate `node` with the same settings/state at a nearby free
    /// canvas position (undoable). Input/Output nodes are rejected.
    pub fn request_duplicate_node(&self, node: NodeId) {
        self.send(LoaderCommand::DuplicateNode { node });
    }

    /// Asks the loader thread to record a normalized module parameter edit (the live control is
    /// normally updated directly by the UI for immediate audible feedback).
    pub fn request_set_module_parameter(
        &self,
        node: NodeId,
        parameter: ParamId,
        normalized: f32,
    ) {
        self.send(LoaderCommand::SetModuleParameter {
            node,
            parameter,
            normalized,
        });
    }

    /// Asks the loader thread to record a live step-sequencer step edit.
    pub fn request_set_sequencer_step(&self, node: NodeId, index: usize, normalized: f32) {
        self.send(LoaderCommand::SetSequencerStep {
            node,
            index,
            normalized,
        });
    }

    /// Asks the loader thread to replace a module's state (filter mask, splitter rules...).
    pub fn request_set_module_state(&self, node: NodeId, state: ModuleState) {
        self.send(LoaderCommand::SetModuleState { node, state });
    }

    /// Asks the loader thread to remove `node` (and its connections).
    pub fn request_remove_node(&self, node: NodeId) {
        self.send(LoaderCommand::RemoveNode { node });
    }

    /// Asks the loader thread to connect `from` (output port) to `to` (input port).
    pub fn request_connect(&self, from: PortRef, to: PortRef, kind: PortType) {
        self.send(LoaderCommand::Connect { from, to, kind });
    }

    /// Asks the loader thread to remove a connection.
    pub fn request_disconnect(&self, from: PortRef, to: PortRef, kind: PortType) {
        self.send(LoaderCommand::Disconnect { from, to, kind });
    }

    /// Asks the loader thread to record a mixer lane change in the graph plan. The live audio
    /// settings are usually updated directly through the shared [`MixerControl`].
    pub fn request_set_mixer_lane(&self, node: NodeId, lane: usize, settings: MixerLaneSettings) {
        self.send(LoaderCommand::SetMixerLane {
            node,
            lane,
            settings,
        });
    }

    /// Asks the loader thread to record a cable gain change (linear, persisted and undoable). The
    /// audio thread normally receives the value directly through the shared [`ConnectionGainControl`].
    pub fn request_set_connection_gain(&self, connection: Connection, gain: f32) {
        self.send(LoaderCommand::SetConnectionGain { connection, gain });
    }

    /// Asks the loader thread to record a MIDI cable channel filter change (`None` = all channels,
    /// `Some(1..=16)` = only that channel; persisted and undoable). The audio thread normally
    /// receives the value directly through the shared [`ConnectionMidiFilter`].
    pub fn request_set_connection_midi_filter(
        &self,
        connection: Connection,
        channel: Option<u8>,
    ) {
        self.send(LoaderCommand::SetConnectionMidiFilter {
            connection,
            channel,
        });
    }

    /// Asks the loader thread to move `node` to `position` (canvas coordinates, undoable). Does
    /// not reload or rebuild any plugin.
    pub fn request_move_node(&self, node: NodeId, position: (f32, f32)) {
        self.send(LoaderCommand::MoveNode { node, position });
    }

    /// Asks the loader thread to rename the patch (not undoable).
    pub fn request_set_title(&self, title: String) {
        self.send(LoaderCommand::SetTitle { title });
    }

    /// Requests an immediate MIDI panic: the audio thread sends `NoteOff` for every note still
    /// held by the hosted graph on its next block (lock-free, no allocation).
    pub fn request_midi_panic(&self) {
        self.midi_panic_requested.store(true, Ordering::Release);
    }

    /// Asks the loader thread to refresh the UI snapshot (node/parameter labels) after a
    /// language change, reusing the live plugin instances.
    pub fn request_refresh_localization(&self) {
        self.send(LoaderCommand::RefreshLocalization);
    }

    /// Asks the loader thread to toggle the bypass state of plugin node `node` (undoable).
    pub fn request_set_bypass(&self, node: NodeId, bypass: bool) {
        self.send(LoaderCommand::SetBypass { node, bypass });
    }

    /// Asks the loader thread to set the number of stereo audio outputs of the Output node to
    /// `ports` (`1..=32`, undoable). Connections to removed output ports are dropped.
    pub fn request_set_output_ports(&self, node: NodeId, ports: usize) {
        self.send(LoaderCommand::SetOutputPorts { node, ports });
    }

    /// Adds a new macro at the end of the strip (undoable).
    pub fn request_add_macro(&self) {
        self.send(LoaderCommand::AddMacro);
    }

    /// Deletes macro `macro_id` and its assignments (undoable).
    pub fn request_remove_macro(&self, macro_id: MacroId) {
        self.send(LoaderCommand::RemoveMacro { macro_id });
    }

    /// Moves macro `macro_id` to display index `to_index` (undoable).
    pub fn request_move_macro(&self, macro_id: MacroId, to_index: usize) {
        self.send(LoaderCommand::MoveMacro { macro_id, to_index });
    }

    /// Renames macro `macro_id` (undoable).
    pub fn request_rename_macro(&self, macro_id: MacroId, name: String) {
        self.send(LoaderCommand::RenameMacro { macro_id, name });
    }

    /// Changes the color of macro `macro_id` (undoable).
    pub fn request_set_macro_color(&self, macro_id: MacroId, color: [u8; 3]) {
        self.send(LoaderCommand::SetMacroColor { macro_id, color });
    }

    /// Adds a macro-to-parameter assignment with default range `0..=1`, linear and enabled.
    pub fn request_add_macro_assignment(&self, macro_id: MacroId, node: NodeId, parameter: ParamId) {
        self.send(LoaderCommand::AddMacroAssignment {
            macro_id,
            node,
            parameter,
        });
    }

    /// Replaces one assignment (macro, target, range, curve, enabled); undoable.
    pub fn request_update_macro_assignment(&self, assignment: MacroAssignment) {
        self.send(LoaderCommand::UpdateMacroAssignment { assignment });
    }

    /// Deletes one assignment (undoable).
    pub fn request_remove_macro_assignment(&self, assignment_id: MacroAssignmentId) {
        self.send(LoaderCommand::RemoveMacroAssignment { assignment_id });
    }

    /// Asks the loader thread to replace the whole patch with a saved preset/state. The caller
    /// must have updated the generic host parameters beforehand.
    pub fn request_restore_patch(&self, patch: SavedPatch) {
        self.send(LoaderCommand::RestorePatch(patch));
    }

    /// Asks the loader thread to capture the current hosted plugin states into the persisted
    /// patch and waits (bounded) for completion. Main/UI thread only.
    pub fn request_capture_states(&self, timeout: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.send(LoaderCommand::CaptureStates { reply: tx });
        matches!(rx.recv_timeout(timeout), Ok(true))
    }

    /// Loader thread only: requests a short pause of hosted plugin processing so `getState` can
    /// be called safely. Returns `false` on timeout (the caller then keeps the previous blobs).
    fn pause_for_state_capture(&self, timeout: Duration) -> bool {
        if self.active.load(Ordering::Acquire).is_null()
            && self.staging.load(Ordering::Acquire).is_null()
        {
            return true;
        }
        if !self.processing.load(Ordering::Acquire) {
            // The host is not processing (between deactivate and activate): the loader is the
            // only owner of the hosted plugin cores, no pause handshake is needed.
            return true;
        }
        self.audio_paused.store(false, Ordering::Release);
        self.pause_requested.store(true, Ordering::Release);
        let started = Instant::now();
        let mut spins = 0u32;
        while !self.audio_paused.load(Ordering::Acquire) {
            if started.elapsed() >= timeout {
                self.pause_requested.store(false, Ordering::Release);
                return false;
            }
            if spins < 2048 {
                spins += 1;
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        true
    }

    /// Loader thread only: lets the audio thread resume normal processing.
    fn resume_after_state_capture(&self) {
        self.pause_requested.store(false, Ordering::Release);
    }

    /// Loader thread only: runs `f` while the audio thread cannot access the hosted plugin cores
    /// (no compiled graph installed, host not processing, or the audio thread acknowledged a
    /// short pause). `f` may call into the hosted plugins (`getState`, `getParamNormalized`,
    /// `getLatencySamples`). The pause guard is held for the whole paused window so that
    /// `PluginSlot::deactivate()` on the DAW thread cannot touch the same cores concurrently.
    /// Returns `None` when the audio thread did not pause in time (nothing was run).
    fn with_audio_paused<R>(&self, timeout: Duration, f: impl FnOnce() -> R) -> Option<R> {
        let _guard = self
            .pause_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.pause_for_state_capture(timeout) {
            return None;
        }
        let result = f();
        self.resume_after_state_capture();
        Some(result)
    }

    /// Undoes the last graph plan change (add/remove/connect/disconnect/move/mixer setting).
    pub fn request_undo(&self) {
        self.send(LoaderCommand::Undo);
    }

    /// Redoes the last undone graph plan change.
    pub fn request_redo(&self) {
        self.send(LoaderCommand::Redo);
    }

    fn update_status(&self, update: impl FnOnce(&mut SlotStatus)) {
        let mut status = self.lock_status();
        update(&mut status);
        self.status_revision.fetch_add(1, Ordering::Release);
    }

    /// Revision of the UI status snapshot; changes whenever [`SlotShared::status`] changed.
    pub fn status_revision(&self) -> u64 {
        self.status_revision.load(Ordering::Acquire)
    }

    /// Audio thread only: installs the staged graph as the active one, if the retired slot is
    /// free for the replaced graph. Returns `true` when a staged graph was installed.
    ///
    /// Lock-free and allocation-free; the retired slot is a single-slot mailbox drained by the
    /// loader thread, so the audio thread never waits for disposal.
    fn try_install(&self) -> bool {
        let active = self.active.load(Ordering::Acquire);
        if !active.is_null() && !self.retired.load(Ordering::Acquire).is_null() {
            // The loader has not disposed the previous graph yet; keep processing the current
            // graph and retry on the next block.
            return false;
        }
        let staged = self.staging.swap(null_mut(), Ordering::AcqRel);
        if staged.is_null() {
            return false;
        }
        let old = self.active.swap(staged, Ordering::AcqRel);
        if !old.is_null() {
            // Only the audio thread ever stores a non-null pointer in `retired` (the loader only
            // clears it), and this single-threaded audio code checked it was null above. If that
            // invariant were ever broken, leave the raw pointer leaked rather than dropping a
            // graph on the audio thread or panicking in a debug build.
            let _ = self
                .retired
                .compare_exchange(null_mut(), old, Ordering::AcqRel, Ordering::Acquire);
        }
        true
    }

    /// Loader thread only: publishes a ready graph for the audio thread.
    fn publish(&self, compiled: CompiledGraph) {
        let new_ptr = Box::into_raw(Box::new(compiled));
        let old = self.staging.swap(new_ptr, Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: the loader is the only thread publishing into `staging` and the audio thread
            // only takes a pointer out (an unconsumed staging pointer is never referenced by any
            // thread). A pointer returned by this swap was never consumed and is ours again.
            let mut old = unsafe { Box::from_raw(old) };
            old.stop();
        }
    }

    /// Loader thread only: takes back an unconsumed staged graph.
    fn take_staging(&self) -> Option<Box<CompiledGraph>> {
        let ptr = self.staging.swap(null_mut(), Ordering::AcqRel);
        if ptr.is_null() {
            None
        } else {
            // SAFETY: the pointer was published by the loader and removed from `staging` exactly
            // once; the audio thread only gets a pointer through that same atomic swap, so it
            // never saw this one. Ownership returns to the loader thread here.
            Some(unsafe { Box::from_raw(ptr) })
        }
    }

    /// Loader thread only: takes the graph retired by the audio thread, if any.
    fn take_retired(&self) -> Option<Box<CompiledGraph>> {
        let ptr = self.retired.swap(null_mut(), Ordering::AcqRel);
        if ptr.is_null() {
            None
        } else {
            // SAFETY: the audio thread put this pointer in `retired` once and will never touch it
            // again; ownership is transferred back to the loader thread by this swap.
            Some(unsafe { Box::from_raw(ptr) })
        }
    }
}

/// Loader-side description of the DAW audio configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Config {
    sample_rate: f64,
    max_block_size: usize,
}

/// Maximum number of undo steps kept in memory.
const MAX_HISTORY: usize = 64;

/// Largest node identifier accepted from a saved patch (leaves headroom for the `next_id`
/// counter so allocating new nodes can never wrap around to an existing identifier).
const MAX_NODE_ID: NodeId = u32::MAX >> 1;

/// Default patch title shown in the top bar in the active language.
pub(crate) fn default_patch_title() -> String {
    tr("My Patch", "Mon patch").to_string()
}

/// Splits a trailing copy suffix (` #2`, ` #3`, ...) from a default node name.
fn split_copy_suffix(name: &str) -> (&str, &str) {
    match name.rsplit_once(" #") {
        Some((prefix, suffix))
            if !prefix.trim().is_empty()
                && !suffix.is_empty()
                && suffix.chars().all(|ch| ch.is_ascii_digit()) =>
        {
            (prefix, &name[prefix.len()..])
        }
        _ => (name, ""),
    }
}

/// Rewrites a localized/default built-in node name to its canonical English storage name.
fn canonical_builtin_node_name(name: &str, kind: &PlanKind) -> String {
    let (base, suffix) = split_copy_suffix(name.trim());
    match kind {
        PlanKind::Input => "Input".to_string(),
        PlanKind::Output { .. } => "Output".to_string(),
        PlanKind::Mixer { .. } => {
            let rest = base
                .strip_prefix("Mixer")
                .or_else(|| base.strip_prefix("Mixeur"));
            match rest {
                Some(rest)
                    if rest.is_empty()
                        || (rest.starts_with(' ')
                            && (rest[1..].is_empty()
                                || rest[1..].chars().all(|ch| ch.is_ascii_digit()))) =>
                {
                    format!("Mixer{rest}{suffix}")
                }
                _ => name.to_string(),
            }
        }
        PlanKind::Module(module) => {
            let kind = module.kind;
            if base == kind.canonical_label()
                || base == kind.label_for(Language::En)
                || base == kind.label_for(Language::Fr)
            {
                format!("{}{suffix}", kind.canonical_label())
            } else {
                name.to_string()
            }
        }
        _ => name.to_string(),
    }
}

/// Produces the display name of a built-in node in the active language while keeping custom
/// plugin names untouched.
fn localize_status_node_name(
    name: &str,
    kind: NodeKind,
    module_kind: Option<ModuleKind>,
) -> String {
    let (base, suffix) = split_copy_suffix(name.trim());
    match kind {
        NodeKind::Input => tr("Input", "Entrée").to_string(),
        NodeKind::Output => tr("Output", "Sortie").to_string(),
        NodeKind::Mixer => {
            for prefix in ["Mixer", "Mixeur"] {
                if let Some(rest) = base.strip_prefix(prefix) {
                    if rest.is_empty()
                        || rest.starts_with(' ')
                        || rest.chars().all(|ch| ch.is_ascii_digit())
                    {
                        return format!("{}{}{}", tr("Mixer", "Mixeur"), rest, suffix);
                    }
                }
            }
            name.to_string()
        }
        NodeKind::Module => {
            if let Some(module_kind) = module_kind {
                if base == module_kind.canonical_label()
                    || base == module_kind.label_for(Language::En)
                    || base == module_kind.label_for(Language::Fr)
                {
                    return format!("{}{}", module_kind.label(), suffix);
                }
            }
            name.to_string()
        }
        NodeKind::Plugin => name.to_string(),
    }
}

/// Normalizes a user-provided patch title (trimmed, max 80 characters, non-empty default).
pub(crate) fn sanitize_patch_title(title: &str) -> String {
    let title: String = title.trim().chars().take(80).collect();
    if title.is_empty() {
        default_patch_title()
    } else {
        title
    }
}

/// Clamps a canvas position into a finite, reasonable range.
fn sanitize_position(position: (f32, f32)) -> (f32, f32) {
    let clamp = |value: f32| {
        if value.is_finite() {
            value.clamp(-20_000.0, 20_000.0)
        } else {
            0.0
        }
    };
    (clamp(position.0), clamp(position.1))
}

/// Minimum free gap kept between two node cards by the automatic overlap avoidance.
const NODE_LAYOUT_GAP: f32 = 16.0;

fn layout_port_grid_columns(count: usize) -> usize {
    if count <= 1 {
        return 1;
    }
    if count <= 4 {
        return count;
    }
    ((count as f32).sqrt().ceil() as usize).clamp(1, 6)
}

fn layout_port_grid_rows(count: usize) -> usize {
    let cols = layout_port_grid_columns(count).max(1);
    count.div_ceil(cols)
}

fn layout_port_strip_height(count: usize) -> f32 {
    if count <= 1 {
        0.0
    } else {
        12.0 + layout_port_grid_rows(count) as f32 * 22.0
    }
}

/// Card footprint (width, height) of the Output (Sortie) node with `ports` stereo audio outputs
/// and its MIDI input, matching the port grid painted by the canvas.
fn output_node_footprint(ports: usize) -> (f32, f32) {
    let count = ports.clamp(1, MAX_OUTPUT_PORTS) + 1; // stereo audio inputs + MIDI input
    let cols = layout_port_grid_columns(count);
    let width = 170.0f32.max(cols as f32 * 112.0 + 20.0);
    let height = 72.0 + layout_port_strip_height(count);
    (width, height)
}

/// Mirrors the node-card size used by the canvas so loader-side placement can avoid overlaps.
fn plan_node_footprint(node: &PlanNode) -> (f32, f32) {
    match &node.kind {
        PlanKind::Input => (356.0, 106.0),
        PlanKind::Output { ports } => output_node_footprint(*ports),
        PlanKind::Mixer { lanes, .. } => (32.0 + *lanes as f32 * 58.0, 298.0),
        PlanKind::Plugin(plugin) => {
            let input_count = plugin.audio_inputs.len() + plugin.midi_inputs;
            let output_count = plugin.audio_outputs.len() + plugin.midi_outputs;
            let cols = layout_port_grid_columns(input_count)
                .max(layout_port_grid_columns(output_count));
            let width = 240.0f32.max(cols as f32 * 112.0 + 20.0);
            let height = 200.0
                + layout_port_strip_height(input_count)
                + layout_port_strip_height(output_count);
            (width, height)
        }
        PlanKind::Module(module) => module_node_size_for(
            module.kind,
            module
                .state
                .splitter_rules
                .iter()
                .filter(|rule| rule.enabled)
                .count(),
        ),
    }
}

/// Card footprint (width, height) in canvas units of a built-in module node. Shared with the UI
/// node layout so loader-side overlap avoidance matches the painted card exactly.
pub(crate) fn module_node_size_for(kind: ModuleKind, splitter_outputs: usize) -> (f32, f32) {
    match kind {
        ModuleKind::Lfo => (260.0, 328.0),
        ModuleKind::Envelope => (300.0, 246.0),
        ModuleKind::StepSequencer => (560.0, 278.0),
        ModuleKind::Filter => (260.0, 332.0),
        ModuleKind::Utility => (344.0, 300.0),
        ModuleKind::MidSideSplitter => (260.0, 196.0),
        ModuleKind::AudioSidechain => (290.0, 196.0),
        ModuleKind::MidiChannelSelector => (380.0, 190.0),
        ModuleKind::MidiSplitter => (
            700.0,
            210.0 + 38.0 * splitter_outputs.clamp(1, MODULE_SPLITTER_RULE_COUNT) as f32,
        ),
        ModuleKind::MidiTransposeVelocity => (300.0, 238.0),
        ModuleKind::Arp => (584.0, 236.0),
        ModuleKind::Wavetable => (360.0, 900.0),
        ModuleKind::Oscillator => (360.0, 860.0),
        ModuleKind::FmSynth => (360.0, 1120.0),
        ModuleKind::Sampler => (360.0, 640.0),
        ModuleKind::Granular => (360.0, 560.0),
    }
}

fn layout_rects_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.0 < b.2 && a.2 > b.0 && a.1 < b.3 && a.3 > b.1
}

/// Finds the free top-left position nearest to `desired` for a node of `size`, keeping
/// `NODE_LAYOUT_GAP` between it and every obstacle rectangle.
fn resolve_free_position(
    desired: (f32, f32),
    size: (f32, f32),
    obstacles: &[(f32, f32, f32, f32)],
) -> (f32, f32) {
    let expanded: Vec<(f32, f32, f32, f32)> = obstacles
        .iter()
        .map(|&(x0, y0, x1, y1)| {
            (
                x0 - NODE_LAYOUT_GAP,
                y0 - NODE_LAYOUT_GAP,
                x1 + NODE_LAYOUT_GAP,
                y1 + NODE_LAYOUT_GAP,
            )
        })
        .collect();
    let collides = |x: f32, y: f32| {
        let rect = (x, y, x + size.0, y + size.1);
        expanded
            .iter()
            .any(|&obstacle| layout_rects_overlap(rect, obstacle))
    };
    if !collides(desired.0, desired.1) {
        return desired;
    }
    let mut xs = vec![desired.0];
    let mut ys = vec![desired.1];
    for &(ox0, oy0, ox1, oy1) in &expanded {
        xs.push(ox0 - size.0);
        xs.push(ox1);
        ys.push(oy0 - size.1);
        ys.push(oy1);
    }
    for step in 1..=24 {
        let offset = step as f32 * 64.0;
        xs.push(desired.0 + offset);
        xs.push(desired.0 - offset);
        ys.push(desired.1 + offset);
        ys.push(desired.1 - offset);
    }
    let mut best = desired;
    let mut best_distance = f32::INFINITY;
    for &x in &xs {
        for &y in &ys {
            if collides(x, y) {
                continue;
            }
            let dx = x - desired.0;
            let dy = y - desired.1;
            let distance = dx * dx + dy * dy;
            if distance < best_distance - 1e-6 {
                best_distance = distance;
                best = (x, y);
            }
        }
    }
    if best_distance.is_finite() {
        best
    } else {
        desired
    }
}

/// Moves overlapping nodes to free spots (used when loading pre-v4 patches, whose automatic
/// placement did not account for card sizes).
fn separate_plan_overlaps(plan: &mut GraphPlan) {
    for index in 0..plan.nodes.len() {
        // Keep the fixed Entrée/Sortie anchor cards where the user placed them and move the
        // added plugin/mixer cards away from them instead.
        if matches!(
            plan.nodes[index].kind,
            PlanKind::Input | PlanKind::Output { .. }
        ) {
            continue;
        }
        let node_id = plan.nodes[index].id;
        let desired = plan.nodes[index].position;
        let size = plan_node_footprint(&plan.nodes[index]);
        let obstacles: Vec<(f32, f32, f32, f32)> = plan
            .nodes
            .iter()
            .enumerate()
            .filter(|(other_index, _)| *other_index != index)
            .map(|(_, other)| {
                let (width, height) = plan_node_footprint(other);
                (
                    other.position.0,
                    other.position.1,
                    other.position.0 + width,
                    other.position.1 + height,
                )
            })
            .collect();
        let resolved = sanitize_position(resolve_free_position(desired, size, &obstacles));
        if let Some(node) = plan.nodes.iter_mut().find(|node| node.id == node_id) {
            node.position = resolved;
        }
    }
}

/// Default canvas position of the `Entrée` node.
const INPUT_NODE_POSITION: (f32, f32) = (110.0, 36.0);
/// Default canvas position of the `Sortie` node.
const OUTPUT_NODE_POSITION: (f32, f32) = (110.0, 520.0);

/// Loader-side plan of one built-in module node.
#[derive(Debug, Clone, PartialEq)]
struct ModulePlan {
    kind: ModuleKind,
    state: ModuleState,
}

impl ModulePlan {
    fn from_saved(saved: &SavedModule, patch_version: u32) -> Option<Self> {
        let kind = ModuleKind::from_id(saved.kind.trim())?;
        let mut state = ModuleState::default_for(kind);
        state.params = saved.params.clone();
        if kind == ModuleKind::Lfo && patch_version < 7 {
            // Version 6 had five waveforms (Sine, Triangle, Square, Saw, Random). Map them to the
            // seven-entry version 7 list (Saw Up/Down split, S&H for the old stepped random).
            if let Some(waveform) = state.params.first_mut() {
                let old_index = (waveform.clamp(0.0, 1.0) * 4.0).round() as usize;
                let new_index = match old_index {
                    0 => 0,
                    1 => 1,
                    2 => 4,
                    3 => 2,
                    _ => 5,
                };
                *waveform = new_index as f32 / 6.0;
            }
        }
        if kind == ModuleKind::Lfo && patch_version < 8 {
            // Version 6 had 8 divisions and version 7 had 13; version 8 appends six faster
            // divisions, so keep the saved division index over the new 19-entry enum.
            if let Some(division) = state.params.get_mut(3) {
                let max_old_index = if patch_version < 7 { 7.0 } else { 12.0 };
                let old_index = (division.clamp(0.0, 1.0) * max_old_index).round() as usize;
                *division = old_index.min(max_old_index as usize) as f32 / 18.0;
            }
        }
        if kind == ModuleKind::Filter && patch_version < 9 {
            // Version 8 had four filter types (LP/HP/BP/Notch); version 9 appends eleven new
            // models, so keep the saved type index over the new 15-entry enum.
            if let Some(filter_type) = state.params.first_mut() {
                let old_index = (filter_type.clamp(0.0, 1.0) * 3.0).round() as usize;
                *filter_type = old_index.min(3) as f32 / 14.0;
            }
        }
        let descriptors = kind.parameters();
        while state.params.len() < descriptors.len() {
            let index = state.params.len();
            state.params.push(descriptors[index].default_normalized);
        }
        if kind == ModuleKind::Utility && patch_version < 11 {
            // Versions <= 10 had one stereo phase-invert flag; map it to both independent
            // Ø L / Ø R switches. The new controls keep their defaults.
            if state.params.get(2).copied().unwrap_or(0.0) >= 0.5 {
                state.params[5] = 1.0;
            }
        }
        if kind == ModuleKind::Sampler && patch_version < 14 {
            // Versions <= 13 had a 2-entry play mode (One-shot = 0, Loop = 1). Version 14
            // inserts ADSR after Loop (One-shot = 0, Loop = 0.5, ADSR = 1.0).
            if let Some(mode) = state.params.first_mut() {
                let was_loop = *mode >= 0.5;
                *mode = if was_loop { 0.5 } else { 0.0 };
            }
        }
        if kind == ModuleKind::Sampler && patch_version < 15 {
            // Versions <= 14 had a 3-entry glide mode (Off = 0, On notes = 0.5, Overlap = 1).
            // Version 15 keeps two entries: Glide Off = 0, Glide On = 1.
            if let Some(mode) = state.params.get_mut(15) {
                *mode = if *mode >= 0.25 { 1.0 } else { 0.0 };
            }
        }
        if kind == ModuleKind::Granular && patch_version < 16 {
            // Versions <= 15 had 13 parameters: id 5 was Freeze (2-state) and id 9 was Size
            // randomization. Version 16 repurposes those ids for the Phase align and Warm start
            // toggles; an old frozen scan is migrated to Scan speed 0 instead.
            let defaults = ModuleState::default_for(ModuleKind::Granular);
            let was_frozen = state.params.get(4).copied().unwrap_or(0.0) >= 0.5;
            if let Some(mode) = state.params.get_mut(4) {
                *mode = defaults.params[4];
            }
            if let Some(mode) = state.params.get_mut(8) {
                *mode = defaults.params[8];
            }
            if was_frozen {
                if let Some(scan) = state.params.get_mut(3) {
                    *scan = defaults.params[3];
                }
            }
        }
        if kind == ModuleKind::StepSequencer && !saved.sequencer_steps.is_empty() {
            for (index, value) in saved
                .sequencer_steps
                .iter()
                .take(MODULE_SEQUENCER_MAX_STEPS)
                .enumerate()
            {
                state.sequencer_steps[index] = *value;
            }
        }
        state.channel_mask = saved.channel_mask;
        if matches!(
            kind,
            ModuleKind::Wavetable | ModuleKind::Oscillator | ModuleKind::FmSynth
        ) {
            if kind == ModuleKind::Wavetable && !saved.wavetable.trim().is_empty() {
                state.wavetable = saved.wavetable.clone();
            }
            if kind == ModuleKind::FmSynth {
                for (index, key) in saved
                    .fm_wavetables
                    .iter()
                    .take(host_core::modules::FM_OPERATOR_COUNT)
                    .enumerate()
                {
                    if !key.trim().is_empty() {
                        state.fm_wavetables[index] = key.clone();
                    }
                }
            }
            state.theme_color = saved.theme_color;
        }
        if matches!(kind, ModuleKind::Sampler | ModuleKind::Granular) {
            for (index, slot) in state.samples.iter_mut().enumerate() {
                *slot = saved.samples.get(index).cloned().unwrap_or_default();
            }
            if state.samples[0].trim().is_empty() && !saved.sample.trim().is_empty() {
                state.samples[0] = saved.sample.clone();
            }
            state.sample = state.samples[0].clone();
        }
        state.splitter_rest_enabled = if saved.splitter_rules.is_empty() && kind == ModuleKind::MidiSplitter {
            // Older/partial payloads without splitter fields keep the module parameter default.
            state.splitter_rest_enabled
        } else {
            saved.splitter_rest_enabled
        };
        if kind == ModuleKind::MidiSplitter && state.splitter_rest_enabled {
            // Older/partial payloads may carry the legacy boolean without the matching exposed
            // parameter: the parameter is now the single source of truth.
            if let Some(rest) = state.params.first_mut() {
                *rest = 1.0;
            }
        }
        if kind == ModuleKind::MidiSplitter && !saved.splitter_names.is_empty() {
            for (index, name) in saved
                .splitter_names
                .iter()
                .take(MODULE_SPLITTER_RULE_COUNT)
                .enumerate()
            {
                state.splitter_names[index] = name.clone();
            }
        }
        for (index, rule) in saved
            .splitter_rules
            .iter()
            .take(MODULE_SPLITTER_RULE_COUNT)
            .enumerate()
        {
            state.splitter_rules[index] = SplitterRule {
                enabled: rule.enabled,
                key_min: rule.key_min,
                key_max: rule.key_max,
                velocity_min: rule.velocity_min,
                velocity_max: rule.velocity_max,
                channel_mask: rule.channel_mask,
                notes: rule.notes,
                cc: rule.cc,
                pitch_bend: rule.pitch_bend,
            };
        }
        Some(Self {
            kind,
            state: state.sanitized(),
        })
    }

    fn to_saved(&self) -> SavedModule {
        let state = self.state.clone().sanitized();
        SavedModule {
            kind: self.kind.id().to_string(),
            params: state.params,
            channel_mask: state.channel_mask,
            splitter_rules: state
                .splitter_rules
                .iter()
                .map(|rule| SavedSplitterRule {
                    enabled: rule.enabled,
                    key_min: rule.key_min,
                    key_max: rule.key_max,
                    velocity_min: rule.velocity_min,
                    velocity_max: rule.velocity_max,
                    channel_mask: rule.channel_mask,
                    notes: rule.notes,
                    cc: rule.cc,
                    pitch_bend: rule.pitch_bend,
                })
                .collect(),
            splitter_rest_enabled: state.splitter_rest_enabled,
            splitter_names: if self.kind == ModuleKind::MidiSplitter {
                state.splitter_names.to_vec()
            } else {
                Vec::new()
            },
            sequencer_steps: if self.kind == ModuleKind::StepSequencer {
                state.sequencer_steps.to_vec()
            } else {
                Vec::new()
            },
            wavetable: if self.kind == ModuleKind::Wavetable {
                state.wavetable
            } else {
                String::new()
            },
            fm_wavetables: if self.kind == ModuleKind::FmSynth {
                state.fm_wavetables.to_vec()
            } else {
                Vec::new()
            },
            theme_color: if matches!(
                self.kind,
                ModuleKind::Wavetable | ModuleKind::Oscillator | ModuleKind::FmSynth
            ) {
                state.theme_color
            } else {
                None
            },
            sample: if matches!(self.kind, ModuleKind::Sampler | ModuleKind::Granular) {
                state.sample
            } else {
                String::new()
            },
            samples: if self.kind == ModuleKind::Sampler {
                state.samples.to_vec()
            } else {
                Vec::new()
            },
        }
    }
}

/// Loader-side plan of one plugin node.
#[derive(Debug, Clone, PartialEq)]
struct PluginPlan {
    path: PathBuf,
    /// Plugin format ("VST3"/"CLAP"); informational, also kept when the plugin is missing.
    format: String,
    /// Plugin identifier inside its binary/bundle (VST3 class id, CLAP plugin id).
    plugin_id: String,
    /// Last captured complete plugin state blob (restored before the host parameters).
    state: Option<Vec<u8>>,
    /// Last known audio/MIDI port layout, kept so connections survive a missing plugin file.
    audio_inputs: Vec<usize>,
    audio_outputs: Vec<usize>,
    midi_inputs: usize,
    midi_outputs: usize,
    /// True when the plugin could not be loaded on restore.
    missing: bool,
    /// Keep the saved display name during rebuilds (restored nodes).
    keep_name: bool,
    /// A restored node stays in the graph as "missing" if its plugin cannot be loaded. New
    /// nodes added by the user keep the strict behaviour (load error reported).
    allow_missing: bool,
}

/// Editable node of the graph plan (owned by the loader thread).
#[derive(Debug, Clone)]
struct PlanNode {
    id: NodeId,
    name: String,
    kind: PlanKind,
    /// Top-left position on the node canvas (canvas coordinates).
    position: (f32, f32),
    /// Bypass flag (plugin nodes pass audio/MIDI through unchanged when set).
    bypass: bool,
}

// `Module(ModulePlan)` is larger than the other variants because `ModuleState` holds the
// step-sequencer table and module-specific fields; plan nodes live on the loader/UI side only.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
enum PlanKind {
    Input,
    /// Output (Sortie) node with `ports` stereo audio outputs to the DAW (`1..=MAX_OUTPUT_PORTS`).
    Output { ports: usize },
    Plugin(PluginPlan),
    Mixer { lanes: usize, settings: Vec<MixerLaneSettings> },
    Module(ModulePlan),
}

/// Editable graph plan (owned by the loader thread; never touched by the audio thread).
#[derive(Debug, Clone)]
struct GraphPlan {
    title: String,
    nodes: Vec<PlanNode>,
    connections: Vec<Connection>,
    /// Linear gain of each connection (missing = unity).
    connection_gains: HashMap<Connection, f32>,
    /// MIDI channel filter of each MIDI connection (`None` = all channels, `Some(1..=16)`).
    connection_midi_filters: HashMap<Connection, Option<u8>>,
    next_id: NodeId,
    /// Macro definitions in display order (value atomics are shared across undo snapshots).
    macros: Vec<MacroDefinition>,
    /// Macro-to-parameter assignments; kept even when the target node/parameter disappears.
    macro_assignments: Vec<MacroAssignment>,
    next_macro_id: MacroId,
    next_macro_assignment_id: MacroAssignmentId,
}

impl GraphPlan {
    fn default_patch() -> Self {
        let mut plan = Self {
            title: default_patch_title(),
            nodes: Vec::new(),
            connections: Vec::new(),
            connection_gains: HashMap::new(),
            connection_midi_filters: HashMap::new(),
            next_id: 3,
            macros: default_macros(),
            macro_assignments: Vec::new(),
            next_macro_id: DEFAULT_MACRO_COUNT as MacroId + 1,
            next_macro_assignment_id: 1,
        };
        plan.nodes.push(PlanNode {
            id: INPUT_NODE_ID,
            name: "Input".to_string(),
            kind: PlanKind::Input,
            position: INPUT_NODE_POSITION,
            bypass: false,
        });
        plan.nodes.push(PlanNode {
            id: OUTPUT_NODE_ID,
            name: "Output".to_string(),
            kind: PlanKind::Output { ports: 1 },
            position: OUTPUT_NODE_POSITION,
            bypass: false,
        });
        let connection = Connection {
            kind: PortType::Audio,
            from: PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            to: PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
        };
        plan.connections.push(connection);
        plan.connection_gains.insert(connection, 1.0);
        plan
    }

    /// Automatic cascade position for a newly added node.
    fn auto_position(&self) -> (f32, f32) {
        let index = self
            .nodes
            .iter()
            .filter(|node| match node.kind {
                PlanKind::Input | PlanKind::Output { .. } => false,
                PlanKind::Plugin(_) | PlanKind::Mixer { .. } | PlanKind::Module(_) => true,
            })
            .count();
        let column = (index % 3) as f32;
        let row = (index / 3) as f32;
        (360.0 + column * 280.0, 70.0 + row * 250.0)
    }

    /// Next free node identifier at or after `next_id` (wraps once through `3..=MAX_NODE_ID`).
    fn next_free_id(&self) -> Option<NodeId> {
        let start = self.next_id.clamp(3, MAX_NODE_ID);
        let mut candidate = start;
        loop {
            if self.node(candidate).is_none() {
                return Some(candidate);
            }
            candidate = if candidate >= MAX_NODE_ID {
                3
            } else {
                candidate + 1
            };
            if candidate == start {
                return None;
            }
        }
    }

    fn allocate_id(&mut self) -> Option<NodeId> {
        let id = self.next_free_id()?;
        self.next_id = if id >= MAX_NODE_ID { 3 } else { id + 1 };
        Some(id)
    }

    fn allocate_macro_id(&mut self) -> Option<MacroId> {
        let mut id = self.next_macro_id.max(1);
        loop {
            if !self.macros.iter().any(|entry| entry.id == id) {
                self.next_macro_id = id.checked_add(1).unwrap_or(1);
                return Some(id);
            }
            id = id.checked_add(1)?;
        }
    }

    fn allocate_macro_assignment_id(&mut self) -> Option<MacroAssignmentId> {
        let mut id = self.next_macro_assignment_id.max(1);
        loop {
            if !self
                .macro_assignments
                .iter()
                .any(|assignment| assignment.id == id)
            {
                self.next_macro_assignment_id = id.checked_add(1).unwrap_or(1);
                return Some(id);
            }
            id = id.checked_add(1)?;
        }
    }

    fn unique_macro_name(&self, base: &str, exclude: Option<MacroId>) -> String {
        let base = base.trim();
        let base = if base.is_empty() { "Macro" } else { base };
        let mut candidate = base.to_string();
        let mut suffix = 2u32;
        while self
            .macros
            .iter()
            .any(|entry| Some(entry.id) != exclude && entry.name.eq_ignore_ascii_case(&candidate))
        {
            candidate = format!("{base} #{suffix}");
            suffix = suffix.saturating_add(1);
        }
        candidate
    }

    fn macro_index(&self, macro_id: MacroId) -> Option<usize> {
        self.macros.iter().position(|entry| entry.id == macro_id)
    }

    fn macro_exists(&self, macro_id: MacroId) -> bool {
        self.macro_index(macro_id).is_some()
    }

    /// Whether `source_id` refers to an existing macro, a modulator module node, a MIDI CC or
    /// aftertouch.
    fn valid_modulation_source(&self, source_id: MacroId) -> bool {
        if self.macro_exists(source_id)
            || is_midi_cc_source_id(source_id)
            || is_aftertouch_source_id(source_id)
        {
            return true;
        }
        modulator_source_node(source_id).is_some_and(|node_id| {
            self.node(node_id).is_some_and(|node| {
                matches!(&node.kind, PlanKind::Module(module) if module.kind.is_modulator())
            })
        })
    }

    fn node(&self, id: NodeId) -> Option<&PlanNode> {
        self.nodes.iter().find(|node| node.id == id)
    }

    fn node_name(&self, id: NodeId) -> String {
        self.node(id)
            .map(|node| node.name.clone())
            .unwrap_or_else(|| tr_fmt!("node {id}", "nœud {id}"))
    }

    fn connection_gain(&self, connection: &Connection) -> f32 {
        sanitize_connection_gain(
            self.connection_gains
                .get(connection)
                .copied()
                .unwrap_or(1.0),
        )
    }

    fn connection_midi_channel(&self, connection: &Connection) -> Option<u8> {
        if connection.kind != PortType::Midi {
            return None;
        }
        sanitize_midi_channel_filter(
            self.connection_midi_filters
                .get(connection)
                .copied()
                .flatten(),
        )
    }

    fn unique_name(&self, base: &str, exclude: Option<NodeId>) -> String {
        let base = base.trim();
        let base = if base.is_empty() { "Plugin" } else { base };
        let mut candidate = base.to_string();
        let mut suffix = 2u32;
        while self
            .nodes
            .iter()
            .any(|node| Some(node.id) != exclude && node.name == candidate)
        {
            candidate = format!("{base} #{suffix}");
            suffix = suffix.saturating_add(1);
        }
        candidate
    }

    /// Name for a duplicated node: strips an existing " #N" copy suffix so duplicating a copy
    /// yields "Node #3" instead of "Node #2 #2".
    fn unique_copy_name(&self, source: &str) -> String {
        let trimmed = source.trim();
        let base = match trimmed.rsplit_once(" #") {
            Some((prefix, suffix))
                if !prefix.trim().is_empty()
                    && !suffix.is_empty()
                    && suffix.chars().all(|ch| ch.is_ascii_digit()) =>
            {
                prefix
            }
            _ => trimmed,
        };
        self.unique_name(base, None)
    }

    fn mixer_count(&self) -> usize {
        self.nodes
            .iter()
            .filter(|node| matches!(node.kind, PlanKind::Mixer { .. }))
            .count()
    }

    /// Serializes this plan to the versioned save format (state blobs are base64-encoded).
    fn to_saved_patch(&self) -> SavedPatch {
        let nodes = self
            .nodes
            .iter()
            .map(|node| {
                let kind = match node.kind {
                    PlanKind::Input => SavedNodeKind::Input,
                    PlanKind::Output { .. } => SavedNodeKind::Output,
                    PlanKind::Plugin(_) => SavedNodeKind::Plugin,
                    PlanKind::Mixer { .. } => SavedNodeKind::Mixer,
                    PlanKind::Module(_) => SavedNodeKind::Module,
                };
                let plugin = match &node.kind {
                    PlanKind::Plugin(plan) => Some(SavedPluginNode {
                        format: if plan.format.trim().is_empty() {
                            host_core::plugin_format_from_path(&plan.path)
                                .map(|format| format.as_str().to_string())
                                .unwrap_or_default()
                        } else {
                            plan.format.clone()
                        },
                        path: plan.path.to_string_lossy().into_owned(),
                        plugin_id: plan.plugin_id.clone(),
                        state: plan
                            .state
                            .as_deref()
                            .filter(|blob| !blob.is_empty())
                            .map(encode_blob),
                        audio_inputs: plan.audio_inputs.clone(),
                        audio_outputs: plan.audio_outputs.clone(),
                        midi_inputs: plan.midi_inputs,
                        midi_outputs: plan.midi_outputs,
                    }),
                    _ => None,
                };
                let mixer = match &node.kind {
                    PlanKind::Mixer { lanes, settings } => Some(SavedMixerNode {
                        lanes: *lanes,
                        settings: settings
                            .iter()
                            .map(|settings| {
                                let settings = settings.sanitized();
                                SavedMixerLane {
                                    gain: settings.gain,
                                    pan: settings.pan,
                                    mute: settings.mute,
                                    solo: settings.solo,
                                }
                            })
                            .collect(),
                    }),
                    _ => None,
                };
                let module = match &node.kind {
                    PlanKind::Module(plan) => Some(plan.to_saved()),
                    _ => None,
                };
                let output = match &node.kind {
                    PlanKind::Output { ports } => Some(SavedOutputNode { ports: *ports }),
                    _ => None,
                };
                SavedNode {
                    id: node.id,
                    kind,
                    name: node.name.clone(),
                    position: [node.position.0, node.position.1],
                    bypass: node.bypass,
                    plugin,
                    mixer,
                    module,
                    output,
                }
            })
            .collect();
        let connections = self
            .connections
            .iter()
            .map(|connection| SavedConnection {
                kind: match connection.kind {
                    PortType::Audio => SavedPortType::Audio,
                    PortType::Midi => SavedPortType::Midi,
                },
                from_node: connection.from.node,
                from_port: connection.from.port,
                to_node: connection.to.node,
                to_port: connection.to.port,
                gain: self.connection_gain(connection),
                midi_channel: self.connection_midi_channel(connection),
            })
            .collect();
        let macros = self
            .macros
            .iter()
            .map(|definition| SavedMacro {
                id: definition.id,
                name: definition.name.clone(),
                color: definition.color,
                value: definition.value(),
            })
            .collect();
        let macro_assignments = self
            .macro_assignments
            .iter()
            .map(|assignment| {
                let sanitized = assignment.sanitized();
                SavedMacroAssignment {
                    id: sanitized.id,
                    macro_id: sanitized.macro_id,
                    node: sanitized.node,
                    parameter: sanitized.parameter,
                    min: sanitized.min,
                    max: sanitized.max,
                    curve: match sanitized.curve {
                        MacroCurve::Linear => SavedMacroCurve::Linear,
                        MacroCurve::Inverted => SavedMacroCurve::Inverted,
                    },
                    enabled: sanitized.enabled,
                }
            })
            .collect();
        SavedPatch {
            version: PATCH_FORMAT_VERSION,
            title: self.title.clone(),
            nodes,
            connections,
            host_params_touched: 0,
            host_params_values: Vec::new(),
            macros,
            macro_assignments,
            next_macro_id: self.next_macro_id,
            next_macro_assignment_id: self.next_macro_assignment_id,
        }
    }

    /// Rebuilds a sanitized plan from a saved patch. Returns the plan and non-fatal warnings
    /// (unsupported version, invalid blobs, dropped connections...).
    fn from_saved_patch(saved: &SavedPatch) -> (GraphPlan, Vec<String>) {
        let mut warnings = Vec::new();
        if saved.version == 0 {
            warnings.push(tr("Patch without a version number: reading in compatibility mode", "Patch sans numéro de version : lecture en mode compatible").to_string());
        } else if saved.version > PATCH_FORMAT_VERSION {
            warnings.push(tr_fmt!(
                "Patch saved with a newer version ({} > {PATCH_FORMAT_VERSION}): best-effort loading", "Patch enregistré avec une version plus récente ({} > {PATCH_FORMAT_VERSION}) : lecture best-effort",
                saved.version
            ));
        }
        let title = sanitize_patch_title(&saved.title);
        let mut plan = GraphPlan {
            title,
            nodes: Vec::new(),
            connections: Vec::new(),
            connection_gains: HashMap::new(),
            connection_midi_filters: HashMap::new(),
            next_id: 3,
            macros: Vec::new(),
            macro_assignments: Vec::new(),
            next_macro_id: 1,
            next_macro_assignment_id: 1,
        };
        // Old projects (version < 3) have no macros: give them the same default eight macros as
        // a new patch. A version 3+ patch with an explicit empty list keeps zero macros.
        let saved_macros: Vec<SavedMacro> =
            if saved.version < 3 && saved.macros.is_empty() {
                default_macros()
                    .into_iter()
                    .map(|definition| SavedMacro {
                        id: definition.id,
                        name: definition.name.clone(),
                        color: definition.color,
                        value: definition.value(),
                    })
                    .collect()
            } else {
                saved.macros.clone()
            };
        let mut seen_macro_ids: Vec<MacroId> = Vec::new();
        for saved_macro in &saved_macros {
            if seen_macro_ids.contains(&saved_macro.id) {
                warnings.push(tr_fmt!("Duplicate macro {} ignored", "Macro {} en double ignorée", saved_macro.id));
                continue;
            }
            seen_macro_ids.push(saved_macro.id);
            let name: String = saved_macro.name.trim().chars().take(40).collect();
            let name = if name.is_empty() {
                format!("Macro {}", saved_macro.id)
            } else {
                name
            };
            let value = if saved_macro.value.is_finite() {
                saved_macro.value.clamp(0.0, 1.0)
            } else {
                0.0
            };
            plan.macros.push(MacroDefinition::new(
                saved_macro.id,
                name,
                saved_macro.color,
                value,
            ));
        }
        let max_macro_id = seen_macro_ids.iter().copied().max().unwrap_or(0);
        plan.next_macro_id = saved
            .next_macro_id
            .max(max_macro_id.saturating_add(1))
            .max(1);
        let mut seen_assignment_ids: Vec<MacroAssignmentId> = Vec::new();
        for saved_assignment in &saved.macro_assignments {
            if seen_assignment_ids.contains(&saved_assignment.id) {
                warnings.push(tr_fmt!(
                    "Duplicate macro assignment {} ignored", "Assignation de macro {} en double ignorée",
                    saved_assignment.id
                ));
                continue;
            }
            if !seen_macro_ids.contains(&saved_assignment.macro_id)
                && !is_modulator_source_id(saved_assignment.macro_id)
                && !is_midi_cc_source_id(saved_assignment.macro_id)
                && !is_aftertouch_source_id(saved_assignment.macro_id)
            {
                warnings.push(tr_fmt!(
                    "Modulation assignment {} ignored (missing source {})", "Assignation de modulation {} ignorée (source {} absente)",
                    saved_assignment.id, saved_assignment.macro_id
                ));
                continue;
            }
            seen_assignment_ids.push(saved_assignment.id);
            let assignment = MacroAssignment {
                id: saved_assignment.id,
                macro_id: saved_assignment.macro_id,
                node: saved_assignment.node,
                parameter: saved_assignment.parameter,
                min: saved_assignment.min,
                max: saved_assignment.max,
                curve: match saved_assignment.curve {
                    SavedMacroCurve::Linear => MacroCurve::Linear,
                    SavedMacroCurve::Inverted => MacroCurve::Inverted,
                },
                enabled: saved_assignment.enabled,
            }
            .sanitized();
            plan.macro_assignments.push(assignment);
        }
        let max_assignment_id = seen_assignment_ids.iter().copied().max().unwrap_or(0);
        plan.next_macro_assignment_id = saved
            .next_macro_assignment_id
            .max(max_assignment_id.saturating_add(1))
            .max(1);
        let mut seen_ids: Vec<NodeId> = Vec::new();
        for saved_node in &saved.nodes {
            if saved_node.id == 0 || saved_node.id > MAX_NODE_ID {
                warnings.push(tr_fmt!(
                    "Node with invalid identifier {} ignored", "Nœud d'identifiant {} invalide ignoré",
                    saved_node.id
                ));
                continue;
            }
            if seen_ids.contains(&saved_node.id) {
                warnings.push(tr_fmt!("Duplicate node {} ignored", "Nœud {} en double ignoré", saved_node.id));
                continue;
            }
            let position = sanitize_position((saved_node.position[0], saved_node.position[1]));
            let name = saved_node.name.trim().chars().take(80).collect::<String>();
            let kind = match saved_node.kind {
                SavedNodeKind::Input => {
                    if plan.nodes.iter().any(|node| matches!(node.kind, PlanKind::Input)) {
                        warnings.push(tr("Duplicate Input node ignored", "Nœud Entrée en double ignoré").to_string());
                        continue;
                    }
                    plan.nodes.push(PlanNode {
                        id: saved_node.id,
                        name: "Input".to_string(),
                        kind: PlanKind::Input,
                        position,
                        bypass: false,
                    });
                    seen_ids.push(saved_node.id);
                    continue;
                }
                SavedNodeKind::Output => {
                    if plan
                        .nodes
                        .iter()
                        .any(|node| matches!(node.kind, PlanKind::Output { .. }))
                    {
                        warnings.push(tr("Duplicate Output node ignored", "Nœud Sortie en double ignoré").to_string());
                        continue;
                    }
                    let ports = saved_node
                        .output
                        .as_ref()
                        .map(|output| output.ports)
                        .unwrap_or(1)
                        .clamp(1, MAX_OUTPUT_PORTS);
                    plan.nodes.push(PlanNode {
                        id: saved_node.id,
                        name: "Output".to_string(),
                        kind: PlanKind::Output { ports },
                        position,
                        bypass: false,
                    });
                    seen_ids.push(saved_node.id);
                    continue;
                }
                SavedNodeKind::Plugin => {
                    let Some(plugin) = &saved_node.plugin else {
                        warnings.push(tr_fmt!("Plugin node {} without description ignored", "Nœud plugin {} sans description ignoré", saved_node.id));
                        continue;
                    };
                    let path_text = plugin.path.trim();
                    if path_text.is_empty() {
                        warnings.push(tr_fmt!("Plugin node {} without path ignored", "Nœud plugin {} sans chemin ignoré", saved_node.id));
                        continue;
                    }
                    let path = PathBuf::from(path_text);
                    let format = if plugin.format.trim().is_empty() {
                        host_core::plugin_format_from_path(&path)
                            .map(|format| format.as_str().to_string())
                            .unwrap_or_default()
                    } else {
                        plugin.format.trim().to_string()
                    };
                    let state = match plugin.state.as_deref() {
                        Some(encoded) if !encoded.trim().is_empty() => {
                            match decode_blob(encoded) {
                                Ok(bytes) if !bytes.is_empty() => Some(bytes),
                                Ok(_) => None,
                                Err(err) => {
                                    warnings.push(tr_fmt!(
                                        "Node {} state unreadable ({err}): state ignored", "État du nœud {} illisible ({err}) : état ignoré",
                                        saved_node.id
                                    ));
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    let audio_inputs: Vec<usize> = plugin
                        .audio_inputs
                        .iter()
                        .take(MAX_BUSES)
                        .map(|&channels| channels.clamp(1, MAX_CHANNELS))
                        .collect();
                    let audio_outputs: Vec<usize> = plugin
                        .audio_outputs
                        .iter()
                        .take(MAX_BUSES)
                        .map(|&channels| channels.clamp(1, MAX_CHANNELS))
                        .collect();
                    PlanKind::Plugin(PluginPlan {
                        path,
                        format,
                        plugin_id: plugin.plugin_id.clone(),
                        state,
                        audio_inputs,
                        audio_outputs,
                        midi_inputs: plugin.midi_inputs.min(1),
                        midi_outputs: plugin.midi_outputs.min(1),
                        missing: false,
                        keep_name: true,
                        allow_missing: true,
                    })
                }
                SavedNodeKind::Module => {
                    let Some(module) = &saved_node.module else {
                        warnings.push(tr_fmt!(
                            "Module node {} without description ignored", "Nœud module {} sans description ignoré",
                            saved_node.id
                        ));
                        continue;
                    };
                    let Some(module_plan) = ModulePlan::from_saved(module, saved.version) else {
                        warnings.push(tr_fmt!(
                            "Module node {} with unknown type \"{}\" ignored", "Nœud module {} de type inconnu « {} » ignoré",
                            saved_node.id, module.kind
                        ));
                        continue;
                    };
                    let kind = PlanKind::Module(module_plan.clone());
                    let display_name = if name.is_empty() {
                        module_plan.kind.canonical_label().to_string()
                    } else {
                        canonical_builtin_node_name(&name, &kind)
                    };
                    plan.nodes.push(PlanNode {
                        id: saved_node.id,
                        name: display_name,
                        kind,
                        position,
                        bypass: false,
                    });
                    seen_ids.push(saved_node.id);
                    continue;
                }
                SavedNodeKind::Mixer => {
                    let Some(mixer) = &saved_node.mixer else {
                        warnings.push(tr_fmt!("Mixer node {} without settings ignored", "Nœud mixeur {} sans réglages ignoré", saved_node.id));
                        continue;
                    };
                    let lanes = mixer.lanes.clamp(1, MAX_MIXER_LANES);
                    let settings: Vec<MixerLaneSettings> = (0..lanes)
                        .map(|lane| {
                            mixer
                                .settings
                                .get(lane)
                                .map(|settings| {
                                    MixerLaneSettings {
                                        gain: settings.gain,
                                        pan: settings.pan,
                                        mute: settings.mute,
                                        solo: settings.solo,
                                    }
                                    .sanitized()
                                })
                                .unwrap_or_default()
                        })
                        .collect();
                    let mixer_kind = PlanKind::Mixer {
                        lanes,
                        settings: settings.clone(),
                    };
                    let display_name = if name.is_empty() {
                        format!("Mixer {}", plan.mixer_count() + 1)
                    } else {
                        canonical_builtin_node_name(&name, &mixer_kind)
                    };
                    plan.nodes.push(PlanNode {
                        id: saved_node.id,
                        name: display_name,
                        kind: mixer_kind,
                        position,
                        bypass: false,
                    });
                    seen_ids.push(saved_node.id);
                    continue;
                }
            };
            let display_name = match &kind {
                PlanKind::Plugin(plugin) if name.is_empty() => plugin
                    .path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Plugin".to_string()),
                _ => name,
            };
            plan.nodes.push(PlanNode {
                id: saved_node.id,
                name: display_name,
                kind,
                position,
                bypass: saved_node.bypass,
            });
            seen_ids.push(saved_node.id);
        }
        let mut next_id = saved
            .nodes
            .iter()
            .map(|node| node.id)
            .filter(|&id| id > 0 && id <= MAX_NODE_ID)
            .max()
            .unwrap_or(0)
            .max(OUTPUT_NODE_ID)
            .saturating_add(1)
            .min(MAX_NODE_ID);
        let allocate_repair_id = |used: &[NodeId], next_id: &mut NodeId| -> NodeId {
            // Bounded: stop at MAX_NODE_ID (a hostile patch cannot make this loop forever).
            while used.contains(next_id) && *next_id < MAX_NODE_ID {
                *next_id = next_id.saturating_add(1);
            }
            let id = *next_id;
            *next_id = next_id.saturating_add(1).min(MAX_NODE_ID);
            id
        };
        if !plan.nodes.iter().any(|node| matches!(node.kind, PlanKind::Input)) {
            let id = if !seen_ids.contains(&INPUT_NODE_ID) {
                INPUT_NODE_ID
            } else {
                allocate_repair_id(&seen_ids, &mut next_id)
            };
            seen_ids.push(id);
            plan.nodes.insert(
                0,
                PlanNode {
                    id,
                    name: "Input".to_string(),
                    kind: PlanKind::Input,
                    position: INPUT_NODE_POSITION,
                    bypass: false,
                },
            );
            warnings.push(tr("Input node missing from patch: added", "Nœud Entrée absent du patch : ajouté").to_string());
        }
        if !plan.nodes.iter().any(|node| matches!(node.kind, PlanKind::Output { .. })) {
            let id = if !seen_ids.contains(&OUTPUT_NODE_ID) {
                OUTPUT_NODE_ID
            } else {
                allocate_repair_id(&seen_ids, &mut next_id)
            };
            seen_ids.push(id);
            plan.nodes.push(PlanNode {
                id,
                name: "Output".to_string(),
                kind: PlanKind::Output { ports: 1 },
                position: OUTPUT_NODE_POSITION,
                bypass: false,
            });
            warnings.push(tr("Output node missing from patch: added", "Nœud Sortie absent du patch : ajouté").to_string());
        }
        plan.next_id = next_id.clamp(3, MAX_NODE_ID);
        for saved_connection in &saved.connections {
            if !seen_ids.contains(&saved_connection.from_node)
                || !seen_ids.contains(&saved_connection.to_node)
            {
                warnings.push(tr_fmt!(
                    "Connection {}:{} → {}:{} ignored (missing node)", "Connexion {}:{} → {}:{} ignorée (nœud absent)",
                    saved_connection.from_node,
                    saved_connection.from_port,
                    saved_connection.to_node,
                    saved_connection.to_port
                ));
                continue;
            }
            let connection = Connection {
                kind: match saved_connection.kind {
                    SavedPortType::Audio => PortType::Audio,
                    SavedPortType::Midi => PortType::Midi,
                },
                from: PortRef {
                    node: saved_connection.from_node,
                    port: saved_connection.from_port,
                },
                to: PortRef {
                    node: saved_connection.to_node,
                    port: saved_connection.to_port,
                },
            };
            if !plan.connections.contains(&connection) {
                plan.connections.push(connection);
                plan.connection_gains
                    .insert(connection, sanitize_connection_gain(saved_connection.gain));
                if connection.kind == PortType::Midi {
                    plan.connection_midi_filters.insert(
                        connection,
                        sanitize_midi_channel_filter(saved_connection.midi_channel),
                    );
                }
            }
        }
        if saved.version < 4 {
            separate_plan_overlaps(&mut plan);
        }
        (plan, warnings)
    }
}

/// Whether two plans have the same macro model (identity, order, names, colors, assignments and
/// id counters). Macro values are shared atomics and are not compared.
fn same_macro_model(a: &GraphPlan, b: &GraphPlan) -> bool {
    a.next_macro_id == b.next_macro_id
        && a.next_macro_assignment_id == b.next_macro_assignment_id
        && a.macros.len() == b.macros.len()
        && a.macros.iter().zip(b.macros.iter()).all(|(left, right)| {
            left.id == right.id && left.name == right.name && left.color == right.color
        })
        && a.macro_assignments == b.macro_assignments
}

/// Whether two graph plans compile to the same audio graph and plugin set. Positions, names,
/// state blobs and the patch title are deliberately ignored: changing only those does not
/// require a rebuild. FM Synth operator wavetables are also ignored because they are hot-swapped
/// through `ModuleControl` without recreating the processor or resetting voices. Bypass flags
/// are part of the audio behaviour and do force a rebuild.
fn same_audio_structure(a: &GraphPlan, b: &GraphPlan) -> bool {
    if a.connections != b.connections || a.nodes.len() != b.nodes.len() {
        return false;
    }
    a.nodes.iter().zip(b.nodes.iter()).all(|(left, right)| {
        if left.id != right.id || left.bypass != right.bypass {
            return false;
        }
        match (&left.kind, &right.kind) {
            (PlanKind::Input, PlanKind::Input) => true,
            (
                PlanKind::Output { ports: left },
                PlanKind::Output { ports: right },
            ) => left == right,
            (PlanKind::Module(left), PlanKind::Module(right)) => {
                left.kind == right.kind
                    && (left.kind != ModuleKind::Wavetable
                        || left.state.wavetable == right.state.wavetable)
                    && (!matches!(left.kind, ModuleKind::Sampler | ModuleKind::Granular)
                        || (left.state.sample == right.state.sample
                            && (left.kind != ModuleKind::Sampler
                                || left.state.samples == right.state.samples)))
            }
            (PlanKind::Plugin(left), PlanKind::Plugin(right)) => {
                left.path == right.path && left.missing == right.missing
            }
            // Mixer lane settings are shared live through `MixerControl` atomics: changing them
            // (or undoing/redoing a change) never requires rebuilding the compiled graph.
            (
                PlanKind::Mixer {
                    lanes: left_lanes, ..
                },
                PlanKind::Mixer {
                    lanes: right_lanes, ..
                },
            ) => left_lanes == right_lanes,
            _ => false,
        }
    })
}

/// Metadata kept for a loaded plugin node after the graph was built.
struct PluginMeta {
    node_id: NodeId,
    display_name: String,
    format: String,
    plugin_id: String,
    path: PathBuf,
    editor: Option<Arc<dyn PluginEditor>>,
    input_counts: Vec<usize>,
    output_counts: Vec<usize>,
    input_names: Vec<String>,
    output_names: Vec<String>,
    midi_inputs: usize,
    midi_outputs: usize,
    exposed: Vec<ExposedParamInfo>,
    /// Every automatable parameter of this plugin node (macro assignment targets), shared with
    /// the `NodeStatus` snapshot to avoid cloning huge parameter lists on every UI frame.
    macro_params: Arc<Vec<MacroParamInfo>>,
    /// Processing latency reported by the plugin (samples, 0 when bypassed).
    latency_samples: u32,
}

/// Metadata kept for a built-in module node after the graph was built.
struct ModuleMeta {
    node_id: NodeId,
    kind: ModuleKind,
    control: Arc<ModuleControl>,
    macro_params: Arc<Vec<MacroParamInfo>>,
    exposed: Vec<ExposedParamInfo>,
}

/// UI/macro metadata of one mixer node (lane parameters exposed like module parameters).
struct MixerMeta {
    node_id: NodeId,
    macro_params: Arc<Vec<MacroParamInfo>>,
    exposed: Vec<ExposedParamInfo>,
}

/// Metadata kept for a restored plugin node whose binary could not be loaded.
struct MissingPluginMeta {
    node_id: NodeId,
    display_name: String,
    format: String,
    plugin_id: String,
    path: PathBuf,
    input_counts: Vec<usize>,
    output_counts: Vec<usize>,
    midi_inputs: usize,
    midi_outputs: usize,
}

/// One live plugin instance kept by the loader across graph rebuilds.
struct LivePlugin {
    path: PathBuf,
    plugin_id: String,
    format: String,
    plugin_name: String,
    config: Config,
    input_counts: Vec<usize>,
    output_counts: Vec<usize>,
    input_names: Vec<String>,
    output_names: Vec<String>,
    midi_inputs: usize,
    midi_outputs: usize,
    param_infos: Vec<PluginParamInfo>,
    /// Eligible macro target parameters, computed once per loaded instance (shared across
    /// graph rebuilds and UI snapshots).
    macro_params: Arc<Vec<MacroParamInfo>>,
    /// Last exposed parameter values/displays read at the last fresh build, keyed by hosted id.
    param_values: Vec<(ParamId, f64, String)>,
    /// Latency reported by the plugin (samples), refreshed when the plugin signals a change.
    latency_samples: AtomicU32,
    editor: Option<Arc<dyn PluginEditor>>,
    core: Arc<HostedPluginCore>,
    param_mapping: Arc<HostedParamMapping>,
    /// Shared live parameter values and UI-to-audio edit queue.
    parameters: PluginParameterHandle,
}

impl LivePlugin {
    fn matches_plan(&self, plan: &PluginPlan, config: Config) -> bool {
        self.config == config
            && self.path == plan.path
            && (plan.plugin_id.is_empty() || plan.plugin_id == self.plugin_id)
    }
}

/// Loader-side source of one plugin node during a graph build.
enum PendingPluginSource {
    Fresh {
        instance: Box<dyn PluginInstance>,
        state_blob: Option<Vec<u8>>,
        param_mapping: Arc<HostedParamMapping>,
    },
    Reused {
        live: Arc<LivePlugin>,
    },
}

/// Loader-side state of one plugin node during a graph build.
struct PendingPlugin {
    node_id: NodeId,
    plugin_name: String,
    display_name: String,
    format: String,
    plugin_id: String,
    path: PathBuf,
    editor: Option<Arc<dyn PluginEditor>>,
    input_counts: Vec<usize>,
    output_counts: Vec<usize>,
    input_names: Vec<String>,
    output_names: Vec<String>,
    midi_inputs: usize,
    midi_outputs: usize,
    param_infos: Vec<PluginParamInfo>,
    macro_params: Arc<Vec<MacroParamInfo>>,
    parameters: PluginParameterHandle,
    bindings: [Option<HostedParamBinding>; EXPOSED_PARAMETER_COUNT],
    exposed: Vec<ExposedParamInfo>,
    keep_name: bool,
    bypass: bool,
    /// Latency reported by the plugin (samples) used for graph compensation and DAW reporting.
    latency_samples: u32,
    /// Bitmask of generic host slots whose current touched value changed since the reused plugin
    /// last received it: resend those values on the first block of the new graph.
    resend_mask: u32,
    source: PendingPluginSource,
}

fn format_connect_error(plan: &GraphPlan, error: GraphError) -> String {
    match error {
        GraphError::Cycle { nodes } => {
            let names: Vec<String> = nodes.iter().map(|id| plan.node_name(*id)).collect();
            tr_fmt!(
                "Connection refused: cycle detected: {}", "Connexion refusée : cycle détecté : {}",
                names.join(" → ")
            )
        }
        other => tr_fmt!("Connection refused: {other}", "Connexion refusée : {other}"),
    }
}

fn format_mutation_error(plan: &GraphPlan, prefix: &str, error: GraphError) -> String {
    match error {
        GraphError::Cycle { nodes } => {
            let names: Vec<String> = nodes.iter().map(|id| plan.node_name(*id)).collect();
            tr_fmt!("{prefix}: cycle detected: {}", "{prefix} : cycle détecté : {}", names.join(" → "))
        }
        other => format!("{prefix} : {other}"),
    }
}

/// Identity of one exposed host generic parameter binding, stable across graph rebuilds even
/// when the sequential host slot index changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExposedBindingKey {
    node_id: NodeId,
    parameter: ParamId,
}

/// Background thread that owns the editable graph plan and every hosted plugin outside of the
/// audio callback.
struct Loader {
    shared: Arc<SlotShared>,
    rx: Receiver<LoaderCommand>,
    host_params: Arc<HostParamState>,
    on_hosted_edit: HostEditCallback,
    persist: PersistedPatch,
    generation: u64,
    host_active: bool,
    config: Option<Config>,
    plan: GraphPlan,
    /// Plugin instances currently alive, indexed by node id. Existing entries are reused across
    /// graph rebuilds so unrelated edits never reload/reinitialize their plugins.
    live_plugins: HashMap<NodeId, Arc<LivePlugin>>,
    /// Plan currently compiled and published (positions/title may lag slightly behind `plan`
    /// after a move/title change, which do not rebuild).
    built_plan: Option<GraphPlan>,
    undo_stack: Vec<GraphPlan>,
    redo_stack: Vec<GraphPlan>,
    mixer_controls: HashMap<NodeId, Arc<MixerControl>>,
    /// Shared lock-free module control blocks, reused across graph rebuilds.
    module_controls: HashMap<NodeId, Arc<ModuleControl>>,
    /// Coalesces rapid module parameter drags into a single undo step.
    last_module_update: Option<(NodeId, ParamId, Instant)>,
    /// Coalesces rapid step-sequencer bar drags into a single undo step.
    last_sequencer_update: Option<(NodeId, Instant)>,
    /// Shared lock-free gain controls per connection, reused across graph rebuilds.
    connection_gains: HashMap<Connection, Arc<ConnectionGainControl>>,
    /// Shared lock-free MIDI channel filters per MIDI connection, reused across graph rebuilds.
    connection_midi_filters: HashMap<Connection, Arc<ConnectionMidiFilter>>,
    /// Recently edited connection (for coalescing slider drags into one undo step).
    last_connection_gain: Option<(Connection, Instant)>,
    /// Nodes that must be moved to a free spot once their loaded plugin footprint is known.
    pending_place_nodes: Vec<NodeId>,
    /// Warnings and next rebuild leniency waiting for `Activate` after a restore that arrived
    /// before the host was activated.
    pending_warnings: Vec<String>,
    lenient_next_rebuild: bool,
    macro_router: Arc<MacroPoolRouter>,
    /// Lock-free log of every hosted-plugin parameter edit (all parameters, all formats).
    hosted_edit_log: Arc<HostedEditLog>,
    /// Coalesces rapid consecutive edits of the same matrix assignment (drag gestures) into a
    /// single undo step.
    last_macro_update: Option<(MacroAssignmentId, Instant)>,
    /// Identity bound to each generic host parameter slot in the last published graph. Used to
    /// avoid carrying stale host slot values over to a different node/parameter after the
    /// sequential slot layout shifts (for example when a plugin is added before modules).
    last_exposed: [Option<ExposedBindingKey>; EXPOSED_PARAMETER_COUNT],
    /// True right after a patch restore: the restored generic host parameters belong to the
    /// restored bindings and may be applied to the fresh nodes.
    accept_host_snapshot: bool,
}

impl Loader {
    #[allow(clippy::too_many_arguments)]
    fn new(
        shared: Arc<SlotShared>,
        rx: Receiver<LoaderCommand>,
        host_params: Arc<HostParamState>,
        on_hosted_edit: HostEditCallback,
        persist: PersistedPatch,
        macro_router: Arc<MacroPoolRouter>,
        hosted_edit_log: Arc<HostedEditLog>,
    ) -> Self {
        Self {
            shared,
            rx,
            host_params,
            on_hosted_edit,
            persist,
            generation: 0,
            host_active: false,
            config: None,
            plan: GraphPlan::default_patch(),
            live_plugins: HashMap::new(),
            built_plan: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            mixer_controls: HashMap::new(),
            module_controls: HashMap::new(),
            last_module_update: None,
            last_sequencer_update: None,
            connection_gains: HashMap::new(),
            connection_midi_filters: HashMap::new(),
            last_connection_gain: None,
            pending_place_nodes: Vec::new(),
            pending_warnings: Vec::new(),
            lenient_next_rebuild: false,
            macro_router,
            hosted_edit_log,
            last_macro_update: None,
            last_exposed: [None; EXPOSED_PARAMETER_COUNT],
            accept_host_snapshot: false,
        }
    }

    /// Points the fixed DAW macro pool slots at the value atomics of the current plan's macros.
    fn route_macro_pool(&self) {
        self.macro_router.clear();
        for (index, definition) in self.plan.macros.iter().enumerate() {
            if index >= MACRO_POOL_COUNT {
                break;
            }
            self.macro_router.route(index, Some(&definition.value));
        }
    }

    /// Publishes the current plan to the shared nih-plug persisted field (never the audio thread).
    fn persist_plan(&self) {
        self.persist
            .replace_from_loader(self.plan.to_saved_patch());
    }

    /// Drops superseded FM wavetable banks once the audio thread has moved past them.
    fn reclaim_fm_wavetables(&self) {
        let audio_idle = !self.shared.processing.load(Ordering::Acquire)
            || self.shared.active.load(Ordering::Acquire).is_null();
        for control in self.module_controls.values() {
            control.reclaim_fm_wavetables(audio_idle);
        }
    }

    fn run(mut self) {
        loop {
            // This thread owns the hosted plugin instances, so plugin editors are created and
            // destroyed here (same thread/toolkit context as the plugin instances) and their
            // Win32 messages (Qt, Win32, OLE) are pumped here.
            host_core::service_editor_host_thread();
            let mut faulted_names: Vec<String> = Vec::new();
            while let Some(node_id) = self.shared.faulted_nodes.pop() {
                let name = self.plan.node_name(node_id);
                if !faulted_names.contains(&name) {
                    faulted_names.push(name);
                }
            }
            if !faulted_names.is_empty() {
                let names = faulted_names.join(", ");
                self.shared.update_status(|status| {
                    status.error = Some(tr_fmt!(
                        "Plugin error; node(s) isolated (pass-through): {names}",
                        "Erreur de plugin ; nœud(s) isolé(s) (pass-through) : {names}"
                    ));
                });
            }
            match self.rx.recv_timeout(Duration::from_millis(5)) {
                Ok(LoaderCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => {
                    self.handle(command);
                    // Keep the DAW macro pool routing consistent with the current plan even when
                    // the host is inactive or a command did not rebuild the graph.
                    self.route_macro_pool();
                    host_core::service_editor_host_thread();
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.poll_latency_changes();
            self.drain_retired();
            self.reclaim_fm_wavetables();
        }
        // Make sure nothing is leaked on shutdown, including a graph the audio thread retired
        // just before the host deactivated/destroyed the plugin.
        host_core::service_editor_host_thread();
        self.dispose_staging();
        self.drain_retired();
        // Stop and release every remaining hosted plugin (closing its editor window) on this
        // loader thread before uninstalling the editor host thread.
        self.live_plugins.clear();
        self.macro_router.clear();
        self.macro_router.clear_retired();
        host_core::service_editor_host_thread();
    }

    /// Current normalized value of a macro assignment target. Used when a macro is assigned to a
    /// parameter so the macro knob adapts to the parameter's present value instead of moving the
    /// parameter to the macro's previous value.
    fn current_target_parameter_value(&mut self, node: NodeId, parameter: ParamId) -> Option<f32> {
        let plan_node = self.plan.node(node)?;
        match &plan_node.kind {
            PlanKind::Module(module) => {
                module_parameter_descriptor(module.kind, parameter)?;
                Some(sanitize_unit(module.state.parameter(parameter)))
            }
            PlanKind::Mixer { lanes, settings } => {
                let (lane, kind) = mixer_parameter_lane_kind(parameter)?;
                if lane >= *lanes {
                    return None;
                }
                let lane_settings = settings.get(lane).copied().unwrap_or_default();
                Some(sanitize_unit(mixer_parameter_from_settings(
                    lane_settings,
                    kind,
                )))
            }
            PlanKind::Plugin(_) => {
                let live = self.live_plugins.get(&node).cloned()?;
                if let Some(Some(value)) = self.shared.with_audio_paused(
                    Duration::from_millis(120),
                    || live.core.parameter_value(parameter),
                ) {
                    return Some(sanitize_unit(value as f32));
                }
                // Audio thread did not pause in time (or the plugin rejected the query): fall
                // back to the value cached by the last build, then to the parameter default.
                live.param_values
                    .iter()
                    .find(|(id, _, _)| *id == parameter)
                    .map(|(_, value, _)| sanitize_unit(*value as f32))
                    .or_else(|| {
                        live.macro_params
                            .iter()
                            .find(|param| param.id == parameter)
                            .map(|param| sanitize_unit(param.default_normalized as f32))
                    })
            }
            _ => None,
        }
    }

    /// Asks the UI thread to push the adapted macro value back to the matching DAW macro pool
    /// parameter on its next frame.
    fn request_macro_pool_sync(&self, macro_id: MacroId) {
        if let Some(slot) = self.plan.macro_index(macro_id) {
            self.shared.mark_macro_pool_sync(slot);
        }
    }

    fn handle(&mut self, command: LoaderCommand) {
        match command {
            LoaderCommand::Activate {
                sample_rate,
                max_block_size,
            } => {
                let new_config = Config {
                    sample_rate,
                    max_block_size,
                };
                // nih-plug calls `initialize()` again right after restoring state; when the graph
                // was already rebuilt by that restore for the same audio configuration there is
                // nothing to reload.
                let up_to_date = self.host_active
                    && self.config == Some(new_config)
                    && self.built_plan.as_ref().is_some_and(|built| {
                        same_audio_structure(built, &self.plan)
                            && same_macro_model(built, &self.plan)
                            && self.shared.status().graph.is_some()
                    });
                let same_config = self.host_active && self.config == Some(new_config);
                if self.host_active && !same_config && !self.live_plugins.is_empty() {
                    // A configuration change reloads fresh plugin instances: capture their live
                    // state into the plan before rebuilding for the new sample rate/block size.
                    self.capture_live_states();
                }
                self.host_active = true;
                self.config = Some(new_config);
                let lenient = std::mem::take(&mut self.lenient_next_rebuild);
                if !up_to_date {
                    // A different audio configuration requires fresh plugin instances; a
                    // reactivation with the same configuration can reuse any live instances.
                    if let Err(message) = self.rebuild(lenient, same_config) {
                        self.report_error(message);
                    }
                }
                self.update_history_flags();
            }
            LoaderCommand::Deactivate => {
                self.host_active = false;
                self.shared.set_latency_samples(0);
                self.built_plan = None;
                self.dispose_staging();
                self.drain_retired();
                // The audio thread cannot store macro values anymore (no graph is installed):
                // release the value atomics kept alive for stale callbacks.
                self.macro_router.clear();
                self.macro_router.clear_retired();
                // The active graph was recycled before this command: no compiled graph can
                // process the live cores anymore, so capture their latest state before stopping
                // them (restoring the project or reactivating then keeps the presets).
                if !self.live_plugins.is_empty() {
                    let (updates, _) = self.collect_live_states();
                    self.apply_captured_states(updates);
                    self.live_plugins.clear();
                    self.persist_plan();
                }
                self.shared.update_status(|status| {
                    status.loading = false;
                    status.error = None;
                    status.graph = None;
                });
            }
            LoaderCommand::AddPlugin {
                path,
                plugin_id,
                position,
            } => {
                let Some(format) = host_core::plugin_format_from_path(&path) else {
                    self.report_error(tr_fmt!(
                        "Unsupported format (VST3 and CLAP only): {}", "Format non pris en charge (VST3 et CLAP seulement) : {}",
                        path.display()
                    ));
                    return;
                };
                let stem = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Plugin".to_string());
                let position = position.map(sanitize_position);
                let Some(planned_id) = self.plan.next_free_id() else {
                    self.report_error(tr(
                        "Maximum number of nodes reached",
                        "Nombre maximal de nœuds atteint",
                    ).to_string());
                    return;
                };
                self.pending_place_nodes.push(planned_id);
                self.mutate_plan(|plan| {
                    let Some(id) = plan.allocate_id() else {
                        return Err(tr(
                            "Maximum number of nodes reached",
                            "Nombre maximal de nœuds atteint",
                        ).to_string());
                    };
                    let name = plan.unique_name(&stem, Some(id));
                    let position = position.unwrap_or_else(|| plan.auto_position());
                    plan.nodes.push(PlanNode {
                        id,
                        name,
                        kind: PlanKind::Plugin(PluginPlan {
                            path,
                            format: format.as_str().to_string(),
                            plugin_id,
                            state: None,
                            audio_inputs: Vec::new(),
                            audio_outputs: Vec::new(),
                            midi_inputs: 0,
                            midi_outputs: 0,
                            missing: false,
                            keep_name: false,
                            allow_missing: false,
                        }),
                        position,
                        bypass: false,
                    });
                    Ok(())
                });
                if self.plan.node(planned_id).is_none() {
                    self.pending_place_nodes.retain(|id| *id != planned_id);
                }
            }
            LoaderCommand::AddMixer { lanes, position } => {
                if lanes == 0 || lanes > MAX_MIXER_LANES {
                    self.report_error(tr_fmt!(
                        "Invalid mixer lane count ({lanes}, expected 1..={MAX_MIXER_LANES})", "Nombre de voies du mixeur invalide ({lanes}, attendu 1..={MAX_MIXER_LANES})"
                    ));
                    return;
                }
                let position = position.map(sanitize_position);
                let Some(planned_id) = self.plan.next_free_id() else {
                    self.report_error(tr(
                        "Maximum number of nodes reached",
                        "Nombre maximal de nœuds atteint",
                    ).to_string());
                    return;
                };
                self.pending_place_nodes.push(planned_id);
                self.mutate_plan(|plan| {
                    let Some(id) = plan.allocate_id() else {
                        return Err(tr(
                            "Maximum number of nodes reached",
                            "Nombre maximal de nœuds atteint",
                        ).to_string());
                    };
                    let name = plan.unique_name(&format!("Mixer {}", plan.mixer_count() + 1), Some(id));
                    let position = position.unwrap_or_else(|| plan.auto_position());
                    plan.nodes.push(PlanNode {
                        id,
                        name,
                        kind: PlanKind::Mixer {
                            lanes,
                            settings: vec![MixerLaneSettings::default(); lanes],
                        },
                        position,
                        bypass: false,
                    });
                    Ok(())
                });
                if self.plan.node(planned_id).is_none() {
                    self.pending_place_nodes.retain(|id| *id != planned_id);
                }
            }
            LoaderCommand::AddModule { kind, position } => {
                let position = position.map(sanitize_position);
                let Some(planned_id) = self.plan.next_free_id() else {
                    self.report_error(tr(
                        "Maximum number of nodes reached",
                        "Nombre maximal de nœuds atteint",
                    ).to_string());
                    return;
                };
                self.pending_place_nodes.push(planned_id);
                self.mutate_plan(|plan| {
                    let Some(id) = plan.allocate_id() else {
                        return Err(tr(
                            "Maximum number of nodes reached",
                            "Nombre maximal de nœuds atteint",
                        ).to_string());
                    };
                    let name = plan.unique_name(kind.canonical_label(), Some(id));
                    let position = position.unwrap_or_else(|| plan.auto_position());
                    plan.nodes.push(PlanNode {
                        id,
                        name,
                        kind: PlanKind::Module(ModulePlan {
                            kind,
                            state: ModuleState::default_for(kind),
                        }),
                        position,
                        bypass: false,
                    });
                    Ok(())
                });
                if self.plan.node(planned_id).is_none() {
                    self.pending_place_nodes.retain(|id| *id != planned_id);
                }
            }
            LoaderCommand::DuplicateNode { node } => {
                let Some(source) = self.plan.node(node).cloned() else {
                    self.report_error(tr_fmt!("Unknown node {node}", "Nœud {node} inconnu"));
                    return;
                };
                let mut kind = source.kind.clone();
                if !matches!(
                    kind,
                    PlanKind::Plugin(_) | PlanKind::Mixer { .. } | PlanKind::Module(_)
                ) {
                    self.report_error(tr("This node cannot be duplicated", "Ce nœud ne peut pas être dupliqué").to_string());
                    return;
                }
                // A duplicated plugin starts from the source's *live* preset, not from the state
                // blob captured at its last build/save.
                if let PlanKind::Plugin(plugin_plan) = &mut kind {
                    if let Some(live) = self.live_plugins.get(&node) {
                        let captured = if self.host_active {
                            self.shared
                                .with_audio_paused(Duration::from_millis(120), || {
                                    live.core.capture_state().ok()
                                })
                                .flatten()
                        } else {
                            live.core.capture_state().ok()
                        };
                        if let Some(bytes) = captured.filter(|bytes| !bytes.is_empty()) {
                            plugin_plan.state = Some(bytes);
                        }
                    }
                }
                let source_name = source.name.clone();
                let source_position = source.position;
                let bypass = source.bypass;
                let size = plan_node_footprint(&PlanNode {
                    id: node,
                    name: source_name.clone(),
                    kind: kind.clone(),
                    position: source_position,
                    bypass,
                });
                let Some(planned_id) = self.plan.next_free_id() else {
                    self.report_error(tr(
                        "Maximum number of nodes reached",
                        "Nombre maximal de nœuds atteint",
                    ).to_string());
                    return;
                };
                self.pending_place_nodes.push(planned_id);
                self.mutate_plan(move |plan| {
                    let Some(id) = plan.allocate_id() else {
                        return Err(tr(
                            "Maximum number of nodes reached",
                            "Nombre maximal de nœuds atteint",
                        ).to_string());
                    };
                    let name = plan.unique_copy_name(&source_name);
                    let desired = sanitize_position((
                        source_position.0 + 40.0,
                        source_position.1 + 40.0,
                    ));
                    let obstacles: Vec<(f32, f32, f32, f32)> = plan
                        .nodes
                        .iter()
                        .map(|entry| {
                            let (width, height) = plan_node_footprint(entry);
                            (
                                entry.position.0,
                                entry.position.1,
                                entry.position.0 + width,
                                entry.position.1 + height,
                            )
                        })
                        .collect();
                    let position =
                        sanitize_position(resolve_free_position(desired, size, &obstacles));
                    plan.nodes.push(PlanNode {
                        id,
                        name,
                        kind,
                        position,
                        bypass,
                    });
                    Ok(())
                });
                if self.plan.node(planned_id).is_none() {
                    self.pending_place_nodes.retain(|id| *id != planned_id);
                }
            }
            LoaderCommand::SetModuleParameter {
                node,
                parameter,
                normalized,
            } => {
                let Some(plan_node) = self.plan.node(node) else {
                    return;
                };
                let PlanKind::Module(module_plan) = &plan_node.kind else {
                    self.report_error(tr("The target node is not a module", "Le nœud ciblé n'est pas un module").to_string());
                    return;
                };
                let kind = module_plan.kind;
                if module_parameter_descriptor(kind, parameter).is_none() {
                    self.report_error(tr("Unknown module parameter", "Paramètre de module inconnu").to_string());
                    return;
                }
                let normalized = if normalized.is_finite() {
                    normalized.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let previous = module_plan.state.parameter(parameter);
                if (previous - normalized).abs() < 1e-6 {
                    return;
                }
                let backup = self.plan.clone();
                let mut updated_state = module_plan.state.clone();
                updated_state.set_parameter(parameter, normalized);
                if let Some(entry) = self
                    .plan
                    .nodes
                    .iter_mut()
                    .find(|entry| entry.id == node)
                {
                    if let PlanKind::Module(plan) = &mut entry.kind {
                        plan.state = updated_state.clone();
                    }
                }
                let control = self
                    .module_controls
                    .entry(node)
                    .or_insert_with(|| Arc::new(ModuleControl::new(&updated_state)))
                    .clone();
                control.set_parameter(parameter, normalized);
                let now = Instant::now();
                let coalesce = self.last_module_update.is_some_and(|(last_node, last_param, at)| {
                    last_node == node
                        && last_param == parameter
                        && now.duration_since(at) < Duration::from_millis(800)
                });
                if coalesce {
                    self.redo_stack.clear();
                    self.update_history_flags();
                } else {
                    self.push_undo(backup);
                }
                self.last_module_update = Some((node, parameter, now));
                self.shared.update_status(|status| {
                    status.error = None;
                });
                self.persist_plan();
                if kind == ModuleKind::Sampler && parameter == 7 {
                    // Toggling time stretch changes the Sampler latency (Stretch engine input +
                    // output latency): recompile so the graph reports the new delay compensation.
                    if let Err(message) = self.rebuild(false, true) {
                        self.report_error(message);
                    }
                }
            }
            LoaderCommand::SetSequencerStep {
                node,
                index,
                normalized,
            } => {
                let Some(plan_node) = self.plan.node(node) else {
                    return;
                };
                let PlanKind::Module(module_plan) = &plan_node.kind else {
                    return;
                };
                if module_plan.kind != ModuleKind::StepSequencer
                    || index >= MODULE_SEQUENCER_MAX_STEPS
                {
                    return;
                }
                let normalized = if normalized.is_finite() {
                    normalized.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let previous = module_plan.state.sequencer_step(index);
                if (previous - normalized).abs() < 1e-6 {
                    return;
                }
                let backup = self.plan.clone();
                let mut updated_state = module_plan.state.clone();
                updated_state.set_sequencer_step(index, normalized);
                if let Some(entry) = self.plan.nodes.iter_mut().find(|entry| entry.id == node) {
                    if let PlanKind::Module(plan) = &mut entry.kind {
                        plan.state = updated_state.clone();
                    }
                }
                let control = self
                    .module_controls
                    .entry(node)
                    .or_insert_with(|| Arc::new(ModuleControl::new(&updated_state)))
                    .clone();
                control.set_sequencer_step(index, normalized);
                let now = Instant::now();
                let coalesce = self.last_sequencer_update.is_some_and(|(last_node, at)| {
                    last_node == node && now.duration_since(at) < Duration::from_millis(800)
                });
                if coalesce {
                    self.redo_stack.clear();
                    self.update_history_flags();
                } else {
                    self.push_undo(backup);
                }
                self.last_sequencer_update = Some((node, now));
                self.last_module_update = None;
                self.shared.update_status(|status| {
                    status.error = None;
                });
                self.persist_plan();
            }
            LoaderCommand::SetModuleState { node, state } => {
                let Some(plan_node) = self.plan.node(node) else {
                    return;
                };
                let PlanKind::Module(module_plan) = &plan_node.kind else {
                    self.report_error(tr("The target node is not a module", "Le nœud ciblé n'est pas un module").to_string());
                    return;
                };
                if state.kind != module_plan.kind {
                    self.report_error(tr("Incompatible module state", "État de module incompatible").to_string());
                    return;
                }
                let kind = module_plan.kind;
                let state = state.sanitized();
                if module_plan.state == state {
                    return;
                }
                let sample_changed = matches!(kind, ModuleKind::Sampler | ModuleKind::Granular)
                    && (module_plan.state.sample != state.sample
                        || (kind == ModuleKind::Sampler
                            && module_plan.state.samples != state.samples));
                let wavetable_changed = kind == ModuleKind::Wavetable
                    && module_plan.state.wavetable != state.wavetable;
                let backup = self.plan.clone();
                if let Some(entry) = self.plan.nodes.iter_mut().find(|entry| entry.id == node) {
                    if let PlanKind::Module(plan) = &mut entry.kind {
                        plan.state = state.clone();
                    }
                }
                let control = self
                    .module_controls
                    .entry(node)
                    .or_insert_with(|| Arc::new(ModuleControl::new(&state)))
                    .clone();
                control.set_state(&state);
                if kind == ModuleKind::FmSynth {
                    // Hot-swap the operator wavetables: the audio thread picks up the new bank
                    // on its next block without rebuilding the graph or resetting voices.
                    control.ensure_fm_wavetables_loaded();
                }
                self.last_module_update = None;
                self.last_sequencer_update = None;
                self.push_undo(backup);
                self.shared.update_status(|status| {
                    status.error = None;
                });
                if (wavetable_changed || sample_changed) && self.host_active && self.config.is_some() {
                    if let Err(message) = self.rebuild(false, true) {
                        self.report_error(message);
                    }
                }
                self.persist_plan();
            }
            LoaderCommand::RemoveNode { node } => {
                // Capture live plugin states into the plan first so the undo snapshot contains
                // the current state of a removed (or adjacent) plugin before its core is dropped.
                self.capture_live_states();
                self.mutate_plan(|plan| {
                    let Some(plan_node) = plan.node(node) else {
                        return Err(tr_fmt!("Unknown node {node}", "Nœud {node} inconnu"));
                    };
                    match plan_node.kind {
                        PlanKind::Input => {
                            return Err(tr("The Input node cannot be deleted", "Le nœud Entrée ne peut pas être supprimé").to_string())
                        }
                        PlanKind::Output { .. } => {
                            return Err(tr("The Output node cannot be deleted", "Le nœud Sortie ne peut pas être supprimé").to_string())
                        }
                        PlanKind::Plugin(_) | PlanKind::Mixer { .. } | PlanKind::Module(_) => {}
                    }
                    plan.nodes.retain(|entry| entry.id != node);
                    let removed: Vec<Connection> = plan
                        .connections
                        .iter()
                        .copied()
                        .filter(|connection| {
                            connection.from.node == node || connection.to.node == node
                        })
                        .collect();
                    plan.connections
                        .retain(|connection| connection.from.node != node && connection.to.node != node);
                    for connection in removed {
                        plan.connection_gains.remove(&connection);
                        plan.connection_midi_filters.remove(&connection);
                    }
                    Ok(())
                });
            }
            LoaderCommand::Connect { from, to, kind } => {
                self.mutate_plan(|plan| {
                    let connection = Connection { kind, from, to };
                    if plan.connections.contains(&connection) {
                        return Err(tr("This connection already exists", "Cette connexion existe déjà").to_string());
                    }
                    if plan.node(from.node).is_none() {
                        return Err(tr_fmt!("Unknown node {}", "Nœud {} inconnu", from.node));
                    }
                    if plan.node(to.node).is_none() {
                        return Err(tr_fmt!("Unknown node {}", "Nœud {} inconnu", to.node));
                    }
                    plan.connections.push(connection);
                    plan.connection_gains.insert(connection, 1.0);
                    if kind == PortType::Midi {
                        plan.connection_midi_filters.insert(connection, None);
                    }
                    Ok(())
                });
            }
            LoaderCommand::Disconnect { from, to, kind } => {
                self.mutate_plan(|plan| {
                    let connection = Connection { kind, from, to };
                    let Some(position) = plan
                        .connections
                        .iter()
                        .position(|existing| *existing == connection)
                    else {
                        return Err(tr("Connection not found", "Connexion introuvable").to_string());
                    };
                    plan.connections.remove(position);
                    plan.connection_gains.remove(&connection);
                    plan.connection_midi_filters.remove(&connection);
                    Ok(())
                });
            }
            LoaderCommand::SetMixerLane {
                node,
                lane,
                settings,
            } => {
                let settings = settings.sanitized();
                let backup = self.plan.clone();
                let mut changed = false;
                if let Some(plan_node) = self
                    .plan
                    .nodes
                    .iter_mut()
                    .find(|node_entry| node_entry.id == node)
                {
                    if let PlanKind::Mixer {
                        lanes,
                        settings: lanes_settings,
                    } = &mut plan_node.kind
                    {
                        if lane < *lanes {
                            if let Some(slot) = lanes_settings.get_mut(lane) {
                                if *slot != settings {
                                    *slot = settings;
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                if !changed {
                    return;
                }
                if let Some(control) = self.mixer_controls.get(&node) {
                    control.set_lane(lane, settings);
                }
                self.push_undo(backup);
                self.shared.update_status(|status| {
                    status.error = None;
                });
                self.persist_plan();
            }
            LoaderCommand::SetConnectionGain { connection, gain } => {
                if connection.kind != PortType::Audio
                    || !self.plan.connections.contains(&connection)
                {
                    return;
                }
                let gain = sanitize_connection_gain(gain);
                let previous = self.plan.connection_gain(&connection);
                if (previous - gain).abs() < 1e-6 {
                    return;
                }
                let backup = self.plan.clone();
                self.plan.connection_gains.insert(connection, gain);
                let control = self
                    .connection_gains
                    .entry(connection)
                    .or_insert_with(|| Arc::new(ConnectionGainControl::new(previous)))
                    .clone();
                control.set(gain);
                let now = Instant::now();
                let coalesce = self.last_connection_gain.is_some_and(|(last, at)| {
                    last == connection && now.duration_since(at) < Duration::from_millis(800)
                });
                if coalesce {
                    self.redo_stack.clear();
                    self.update_history_flags();
                } else {
                    self.push_undo(backup);
                }
                self.last_connection_gain = Some((connection, now));
                let control_for_status = Arc::clone(&control);
                self.shared.update_status(|status| {
                    status.error = None;
                    if let Some(graph) = status.graph.as_mut() {
                        graph
                            .connection_gains
                            .insert(connection, control_for_status);
                    }
                });
                self.persist_plan();
            }
            LoaderCommand::SetConnectionMidiFilter { connection, channel } => {
                if connection.kind != PortType::Midi
                    || !self.plan.connections.contains(&connection)
                {
                    return;
                }
                let channel = sanitize_midi_channel_filter(channel);
                let previous = self.plan.connection_midi_channel(&connection);
                if previous == channel {
                    return;
                }
                let backup = self.plan.clone();
                self.plan.connection_midi_filters.insert(connection, channel);
                let control = self
                    .connection_midi_filters
                    .entry(connection)
                    .or_insert_with(|| Arc::new(ConnectionMidiFilter::new(previous)))
                    .clone();
                control.set(channel);
                self.push_undo(backup);
                let control_for_status = Arc::clone(&control);
                self.shared.update_status(|status| {
                    status.error = None;
                    if let Some(graph) = status.graph.as_mut() {
                        graph
                            .connection_midi_filters
                            .insert(connection, control_for_status);
                    }
                });
                self.persist_plan();
            }
            LoaderCommand::MoveNode { node, position } => {
                let position = sanitize_position(position);
                let Some(plan_node) = self.plan.node(node) else {
                    return;
                };
                if plan_node.position == position {
                    return;
                }
                let backup = self.plan.clone();
                if let Some(plan_node) = self
                    .plan
                    .nodes
                    .iter_mut()
                    .find(|entry| entry.id == node)
                {
                    plan_node.position = position;
                }
                self.push_undo(backup);
                // A move never changes the audio graph: only update the UI snapshot.
                self.shared.update_status(|status| {
                    status.error = None;
                    if let Some(graph) = status.graph.as_mut() {
                        if let Some(node_status) =
                            graph.nodes.iter_mut().find(|entry| entry.id == node)
                        {
                            node_status.position = position;
                        }
                    }
                });
                self.persist_plan();
            }
            LoaderCommand::SetTitle { title } => {
                let title = sanitize_patch_title(&title);
                self.plan.title = title.clone();
                self.shared.update_status(|status| {
                    if let Some(graph) = status.graph.as_mut() {
                        graph.title = title;
                    }
                });
                self.persist_plan();
            }
            LoaderCommand::SetOutputPorts { node, ports } => {
                if ports == 0 || ports > MAX_OUTPUT_PORTS {
                    self.report_error(tr_fmt!(
                        "Invalid number of audio outputs to the DAW ({}, expected 1..={})",
                        "Nombre de sorties audio vers le DAW invalide ({}, attendu 1..={})",
                        ports,
                        MAX_OUTPUT_PORTS
                    ));
                    return;
                }
                let Some(current_ports) = self
                    .plan
                    .nodes
                    .iter()
                    .find(|entry| entry.id == node)
                    .and_then(|entry| match &entry.kind {
                        PlanKind::Output { ports } => Some(*ports),
                        _ => None,
                    })
                else {
                    self.report_error(tr_fmt!(
                        "Output node {} not found",
                        "Nœud Sortie {} introuvable",
                        node
                    ));
                    return;
                };
                if current_ports == ports {
                    return;
                }
                self.pending_place_nodes.push(node);
                let updated = self.mutate_plan_with_history(
                    |plan| {
                        let Some(plan_node) = plan.nodes.iter_mut().find(|entry| entry.id == node)
                        else {
                            return Err(tr_fmt!("Unknown node {}", "Nœud {} inconnu", node));
                        };
                        if let PlanKind::Output { ports: current } = &mut plan_node.kind {
                            *current = ports;
                        } else {
                            return Err(tr(
                                "This node is not the Output node",
                                "Ce nœud n'est pas le nœud Sortie",
                            )
                            .to_string());
                        }
                        // Drop audio cables targeting output pairs that no longer exist.
                        let removed: Vec<Connection> = plan
                            .connections
                            .iter()
                            .copied()
                            .filter(|connection| {
                                connection.kind == PortType::Audio
                                    && connection.to.node == node
                                    && connection.to.port >= ports
                            })
                            .collect();
                        plan.connections
                            .retain(|connection| !removed.contains(connection));
                        for connection in removed {
                            plan.connection_gains.remove(&connection);
                        }
                        Ok(())
                    },
                    true,
                );
                if !updated {
                    self.pending_place_nodes.retain(|id| *id != node);
                }
            }
            LoaderCommand::SetBypass { node, bypass } => {
                let Some(plan_node) = self.plan.node(node) else {
                    return;
                };
                if !matches!(plan_node.kind, PlanKind::Plugin(_)) {
                    self.report_error(tr("Only plugin nodes can be bypassed", "Seuls les nœuds plugin peuvent être contournés").to_string());
                    return;
                }
                if plan_node.bypass == bypass {
                    return;
                }
                self.mutate_plan(|plan| {
                    if let Some(plan_node) = plan.nodes.iter_mut().find(|entry| entry.id == node) {
                        plan_node.bypass = bypass;
                    }
                    Ok(())
                });
            }
            LoaderCommand::AddMacro => {
                self.mutate_plan(|plan| {
                    let Some(id) = plan.allocate_macro_id() else {
                        return Err(tr(
                            "Macro identifier space exhausted",
                            "Espace d'identifiants de macro épuisé",
                        ).to_string());
                    };
                    let name = plan.unique_macro_name(&format!("Macro {id}"), None);
                    let color = default_macro_color(plan.macros.len());
                    plan.macros.push(MacroDefinition::new(id, name, color, 0.0));
                    Ok(())
                });
            }
            LoaderCommand::RemoveMacro { macro_id } => {
                if !self.plan.macro_exists(macro_id) {
                    self.report_error(tr("Macro not found", "Macro introuvable").to_string());
                    return;
                }
                self.mutate_plan(|plan| {
                    plan.macros.retain(|entry| entry.id != macro_id);
                    plan.macro_assignments
                        .retain(|assignment| assignment.macro_id != macro_id);
                    Ok(())
                });
            }
            LoaderCommand::MoveMacro { macro_id, to_index } => {
                let Some(from) = self.plan.macro_index(macro_id) else {
                    self.report_error(tr("Macro not found", "Macro introuvable").to_string());
                    return;
                };
                let to = to_index.min(self.plan.macros.len().saturating_sub(1));
                if from == to {
                    return;
                }
                self.mutate_plan(|plan| {
                    if let Some(current) = plan.macro_index(macro_id) {
                        let entry = plan.macros.remove(current);
                        let target = to.min(plan.macros.len());
                        plan.macros.insert(target, entry);
                    }
                    Ok(())
                });
            }
            LoaderCommand::RenameMacro { macro_id, name } => {
                let Some(index) = self.plan.macro_index(macro_id) else {
                    self.report_error(tr("Macro not found", "Macro introuvable").to_string());
                    return;
                };
                let new_name: String = name.trim().chars().take(40).collect();
                if new_name.is_empty() {
                    self.report_error(tr("Macro name cannot be empty", "Le nom de la macro ne peut pas être vide").to_string());
                    return;
                }
                if self
                    .plan
                    .macros
                    .iter()
                    .any(|entry| entry.id != macro_id && entry.name.eq_ignore_ascii_case(&new_name))
                {
                    self.report_error(tr_fmt!("A macro is already named \"{new_name}\"", "Une macro s'appelle déjà « {new_name} »"));
                    return;
                }
                if self.plan.macros[index].name == new_name {
                    return;
                }
                self.mutate_plan(|plan| {
                    if let Some(index) = plan.macro_index(macro_id) {
                        plan.macros[index].name = new_name;
                    }
                    Ok(())
                });
            }
            LoaderCommand::SetMacroColor { macro_id, color } => {
                let Some(entry) = self.plan.macros.iter().find(|entry| entry.id == macro_id) else {
                    self.report_error(tr("Macro not found", "Macro introuvable").to_string());
                    return;
                };
                if entry.color == color {
                    return;
                }
                self.mutate_plan(|plan| {
                    if let Some(entry) = plan.macros.iter_mut().find(|entry| entry.id == macro_id) {
                        entry.color = color;
                    }
                    Ok(())
                });
            }
            LoaderCommand::AddMacroAssignment {
                macro_id,
                node,
                parameter,
            } => {
                // Assigning a macro to a parameter starts the macro at the parameter's current
                // value, so the plugin sound does not jump to the macro button's previous value.
                let adapted_value = if parameter != UNSET_TARGET_PARAMETER
                    && self.plan.macro_exists(macro_id)
                {
                    self.current_target_parameter_value(node, parameter)
                } else {
                    None
                };
                let previous_macro_value = self
                    .plan
                    .macros
                    .iter()
                    .find(|definition| definition.id == macro_id)
                    .map(MacroDefinition::value);
                let succeeded = self.mutate_plan_with_history(
                    |plan| {
                        if !plan.valid_modulation_source(macro_id) {
                            return Err(tr("Modulation source not found", "Source de modulation introuvable").to_string());
                        }
                        let Some(plan_node) = plan.node(node) else {
                            return Err(tr_fmt!("Unknown target node {node}", "Nœud cible {node} inconnu"));
                        };
                        match &plan_node.kind {
                            PlanKind::Plugin(_) => {}
                            PlanKind::Module(module) => {
                                if parameter != UNSET_TARGET_PARAMETER
                                    && module_parameter_descriptor(module.kind, parameter).is_none()
                                {
                                    return Err(tr("Unknown target parameter on this module", "Paramètre cible inconnu sur ce module").to_string());
                                }
                            }
                            PlanKind::Mixer { lanes, .. } => {
                                if parameter != UNSET_TARGET_PARAMETER {
                                    let Some((lane, _)) = mixer_parameter_lane_kind(parameter)
                                    else {
                                        return Err(tr("Unknown target parameter on this mixer", "Paramètre cible inconnu sur ce mixeur").to_string());
                                    };
                                    if lane >= *lanes {
                                        return Err(tr("Unknown target parameter on this mixer", "Paramètre cible inconnu sur ce mixeur").to_string());
                                    }
                                }
                            }
                            _ => {
                                return Err(
                                    tr("A modulation target must be a plugin, module or mixer node", "La cible d'une modulation doit être un nœud plugin, module ou mixeur")
                                        .to_string(),
                                )
                            }
                        }
                        if parameter != UNSET_TARGET_PARAMETER
                            && plan.macro_assignments.iter().any(|assignment| {
                                assignment.macro_id == macro_id
                                    && assignment.node == node
                                    && assignment.parameter == parameter
                            })
                        {
                            return Err(tr("This assignment already exists", "Cette assignation existe déjà").to_string());
                        }
                        let count = plan
                            .macro_assignments
                            .iter()
                            .filter(|assignment| assignment.macro_id == macro_id)
                            .count();
                        if count >= MAX_ASSIGNMENTS_PER_MACRO {
                            return Err(tr_fmt!(
                                "This macro already has {MAX_ASSIGNMENTS_PER_MACRO} assignments (maximum {MAX_ASSIGNMENTS_PER_MACRO})", "Cette macro a déjà {MAX_ASSIGNMENTS_PER_MACRO} assignations (maximum {MAX_ASSIGNMENTS_PER_MACRO})"
                            ));
                        }
                        let Some(id) = plan.allocate_macro_assignment_id() else {
                            return Err(tr(
                                "Macro assignment identifier space exhausted",
                                "Espace d'identifiants d'assignation épuisé",
                            ).to_string());
                        };
                        plan.macro_assignments.push(MacroAssignment {
                            id,
                            macro_id,
                            node,
                            parameter,
                            min: 0.0,
                            max: 1.0,
                            curve: MacroCurve::Linear,
                            enabled: true,
                        });
                        if let Some(value) = adapted_value {
                            if let Some(definition) = plan
                                .macros
                                .iter()
                                .find(|definition| definition.id == macro_id)
                            {
                                definition.set_value(value);
                            }
                        }
                        Ok(())
                    },
                    true,
                );
                if succeeded {
                    if adapted_value.is_some() {
                        self.request_macro_pool_sync(macro_id);
                    }
                } else if adapted_value.is_some() {
                    if let Some(previous) = previous_macro_value {
                        if let Some(definition) = self
                            .plan
                            .macros
                            .iter()
                            .find(|definition| definition.id == macro_id)
                        {
                            definition.set_value(previous);
                        }
                    }
                }
            }
            LoaderCommand::UpdateMacroAssignment { assignment } => {
                let sanitized = assignment.sanitized();
                let Some(existing) = self
                    .plan
                    .macro_assignments
                    .iter()
                    .find(|entry| entry.id == sanitized.id)
                else {
                    self.report_error(tr("Macro assignment not found", "Assignation de macro introuvable").to_string());
                    return;
                };
                if *existing == sanitized {
                    return;
                }
                let previous_assignment = existing.clone();
                let new_assignment = previous_assignment.macro_id != sanitized.macro_id
                    || previous_assignment.node != sanitized.node
                    || previous_assignment.parameter != sanitized.parameter;
                let adapted_macro_id = sanitized.macro_id;
                let adapted_value = if new_assignment
                    && sanitized.parameter != UNSET_TARGET_PARAMETER
                    && self.plan.macro_exists(adapted_macro_id)
                {
                    self.current_target_parameter_value(sanitized.node, sanitized.parameter)
                } else {
                    None
                };
                let previous_macro_value = self
                    .plan
                    .macros
                    .iter()
                    .find(|definition| definition.id == adapted_macro_id)
                    .map(MacroDefinition::value);
                let now = Instant::now();
                let coalesce = !self.undo_stack.is_empty()
                    && self.last_macro_update.is_some_and(|(id, at)| {
                        id == sanitized.id
                            && now.duration_since(at) < Duration::from_millis(800)
                    });
                let assignment_id = sanitized.id;
                let sanitized_for_closure = sanitized.clone();
                let succeeded = self.mutate_plan_with_history(
                    |plan| {
                        if !plan.valid_modulation_source(sanitized.macro_id) {
                            return Err(tr("Modulation source not found", "Source de modulation introuvable").to_string());
                        }
                        let Some(position) = plan
                            .macro_assignments
                            .iter()
                            .position(|entry| entry.id == sanitized.id)
                        else {
                            return Err(tr("Macro assignment not found", "Assignation de macro introuvable").to_string());
                        };
                        let previous = plan.macro_assignments[position].clone();
                        if previous.node != sanitized.node
                            || previous.parameter != sanitized.parameter
                        {
                            let Some(plan_node) = plan.node(sanitized.node) else {
                                return Err(tr_fmt!("Unknown target node {}", "Nœud cible {} inconnu", sanitized.node));
                            };
                            match &plan_node.kind {
                                PlanKind::Plugin(_) => {}
                                PlanKind::Module(module) => {
                                    if sanitized.parameter != UNSET_TARGET_PARAMETER
                                        && module_parameter_descriptor(module.kind, sanitized.parameter)
                                            .is_none()
                                    {
                                        return Err(
                                            tr("Unknown target parameter on this module", "Paramètre cible inconnu sur ce module").to_string()
                                        );
                                    }
                                }
                                _ => {
                                    return Err(
                                        tr("A modulation target must be a plugin or module node", "La cible d'une modulation doit être un nœud plugin ou module")
                                            .to_string(),
                                    )
                                }
                            }
                        }
                        if sanitized.parameter != UNSET_TARGET_PARAMETER
                            && plan.macro_assignments.iter().any(|entry| {
                                entry.id != sanitized.id
                                    && entry.macro_id == sanitized.macro_id
                                    && entry.node == sanitized.node
                                    && entry.parameter == sanitized.parameter
                            })
                        {
                            return Err(tr("This assignment already exists", "Cette assignation existe déjà").to_string());
                        }
                        if previous.macro_id != sanitized.macro_id {
                            let target_count = plan
                                .macro_assignments
                                .iter()
                                .filter(|entry| entry.macro_id == sanitized.macro_id)
                                .count();
                            if target_count >= MAX_ASSIGNMENTS_PER_MACRO {
                                return Err(tr_fmt!(
                                    "This macro already has {MAX_ASSIGNMENTS_PER_MACRO} assignments (maximum {MAX_ASSIGNMENTS_PER_MACRO})", "Cette macro a déjà {MAX_ASSIGNMENTS_PER_MACRO} assignations (maximum {MAX_ASSIGNMENTS_PER_MACRO})"
                                ));
                            }
                        }
                        plan.macro_assignments[position] = sanitized_for_closure;
                        if let Some(value) = adapted_value {
                            if let Some(definition) = plan
                                .macros
                                .iter()
                                .find(|definition| definition.id == adapted_macro_id)
                            {
                                definition.set_value(value);
                            }
                        }
                        Ok(())
                    },
                    !coalesce,
                );
                if succeeded {
                    self.last_macro_update = Some((assignment_id, Instant::now()));
                    if adapted_value.is_some() {
                        self.request_macro_pool_sync(adapted_macro_id);
                    }
                } else if adapted_value.is_some() {
                    if let Some(previous) = previous_macro_value {
                        if let Some(definition) = self
                            .plan
                            .macros
                            .iter()
                            .find(|definition| definition.id == adapted_macro_id)
                        {
                            definition.set_value(previous);
                        }
                    }
                }
            }
            LoaderCommand::RemoveMacroAssignment { assignment_id } => {
                if !self
                    .plan
                    .macro_assignments
                    .iter()
                    .any(|entry| entry.id == assignment_id)
                {
                    return;
                }
                self.mutate_plan(|plan| {
                    plan.macro_assignments
                        .retain(|entry| entry.id != assignment_id);
                    Ok(())
                });
            }
            LoaderCommand::RestorePatch(saved) => {
                let (restored, warnings) = GraphPlan::from_saved_patch(&saved);
                let backup_plan = self.plan.clone();
                let backup_built_plan = self.built_plan.clone();
                let previous_macro_values: Vec<Arc<AtomicU32>> = self
                    .plan
                    .macros
                    .iter()
                    .map(|definition| Arc::clone(&definition.value))
                    .collect();
                self.plan = restored;
                self.pending_place_nodes.clear();
                self.accept_host_snapshot = true;
                self.last_connection_gain = None;
                self.last_module_update = None;
                self.last_sequencer_update = None;
                // Re-route immediately so callbacks use the restored macros; the previous value
                // atomics stay alive in the router's retired list for callbacks that loaded an
                // old slot pointer just before the rerouting.
                self.route_macro_pool();
                self.macro_router.retire(previous_macro_values);
                self.built_plan = None;
                self.pending_warnings = warnings;
                let mut restored_ok = true;
                if self.host_active && self.config.is_some() {
                    self.shared.update_status(|status| {
                        status.loading = true;
                        status.error = None;
                    });
                    if let Err(message) = self.rebuild(true, false) {
                        restored_ok = false;
                        // The restored macros were routed into the pool above; keep their value
                        // atomics alive until the audio thread is parked before dropping them,
                        // because lock-free router callbacks may still hold a pointer to them.
                        let failed_macro_values: Vec<Arc<AtomicU32>> = self
                            .plan
                            .macros
                            .iter()
                            .map(|definition| Arc::clone(&definition.value))
                            .collect();
                        self.plan = backup_plan;
                        self.built_plan = backup_built_plan;
                        self.accept_host_snapshot = false;
                        self.pending_warnings.clear();
                        self.route_macro_pool();
                        self.macro_router.retire(failed_macro_values);
                        self.report_error(message);
                    }
                } else {
                    self.lenient_next_rebuild = true;
                    self.persist_plan();
                }
                if restored_ok {
                    self.undo_stack.clear();
                    self.redo_stack.clear();
                }
                self.update_history_flags();
            }
            LoaderCommand::RefreshLocalization => {
                if let Err(message) = self.rebuild(true, true) {
                    self.report_error(message);
                }
            }
            LoaderCommand::Undo => self.undo(),
            LoaderCommand::Redo => self.redo(),
            LoaderCommand::Recycle(mut compiled) => {
                compiled.stop();
            }
            LoaderCommand::CaptureStates { reply } => {
                let ok = self.capture_live_states();
                let _ = reply.send(ok);
            }
            LoaderCommand::Shutdown => {}
        }
    }

    /// Serializes the current state of every live hosted plugin (must only be called while the
    /// audio thread is paused or no compiled graph references the live cores).
    fn collect_live_states(&self) -> (Vec<(NodeId, Vec<u8>)>, bool) {
        let mut updates = Vec::with_capacity(self.live_plugins.len());
        let mut all_captured = true;
        for (node_id, live) in &self.live_plugins {
            match live.core.capture_state() {
                Ok(bytes) => {
                    if !bytes.is_empty() {
                        updates.push((*node_id, bytes));
                    }
                }
                Err(_) => all_captured = false,
            }
        }
        (updates, all_captured)
    }

    fn apply_captured_states(&mut self, updates: Vec<(NodeId, Vec<u8>)>) {
        for (node_id, bytes) in updates {
            if let Some(plan_node) = self.plan.nodes.iter_mut().find(|node| node.id == node_id) {
                if let PlanKind::Plugin(plugin_plan) = &mut plan_node.kind {
                    plugin_plan.state = Some(bytes);
                }
            }
        }
    }

    /// Refreshes the state blobs stored in the persisted patch from the live plugin instances.
    /// Returns `false` when the audio thread could not be paused or a plugin failed to serialize
    /// its state (the previous blobs are kept in that case).
    fn capture_live_states(&mut self) -> bool {
        let mut success = true;
        if self.host_active && !self.live_plugins.is_empty() {
            let captured = self
                .shared
                .with_audio_paused(Duration::from_millis(120), || self.collect_live_states());
            match captured {
                Some((updates, all_captured)) => {
                    self.apply_captured_states(updates);
                    success = all_captured;
                }
                // The audio thread never parked inside the timeout: the hosted plugin states
                // could not be read safely. Keep the previous blobs but tell the user instead of
                // silently saving a project without their latest plugin settings.
                None => {
                    success = false;
                    self.report_error(
                        tr(
                            "Hosted plugin states could not be captured (audio still running): the saved project may miss the latest plugin settings",
                            "L'état des plugins hébergés n'a pas pu être capturé (audio toujours actif) : le projet enregistré peut ne pas contenir leurs derniers réglages",
                        )
                        .to_string(),
                    );
                }
            }
        }
        self.persist_plan();
        success
    }

    fn report_error(&self, message: String) {
        self.shared.update_status(|status| {
            status.loading = false;
            status.error = Some(message);
        });
    }

    /// Records `previous` as the state to restore on undo and clears the redo stack.
    fn push_undo(&mut self, previous: GraphPlan) {
        self.undo_stack.push(previous);
        if self.undo_stack.len() > MAX_HISTORY {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.last_macro_update = None;
        self.last_connection_gain = None;
        self.last_module_update = None;
        self.last_sequencer_update = None;
        self.update_history_flags();
    }

    fn update_history_flags(&self) {
        let can_undo = !self.undo_stack.is_empty();
        let can_redo = !self.redo_stack.is_empty();
        self.shared.update_status(|status| {
            status.can_undo = can_undo;
            status.can_redo = can_redo;
        });
    }

    /// Applies `mutation` to the plan and rebuilds/publishes the graph. On any error the plan is
    /// rolled back and the current compiled graph keeps playing.
    fn mutate_plan(&mut self, mutation: impl FnOnce(&mut GraphPlan) -> Result<(), String>) {
        let _ = self.mutate_plan_with_history(mutation, true);
    }

    /// Same as [`Loader::mutate_plan`], optionally without recording a new undo step (used to
    /// coalesce consecutive slider drags on the same matrix assignment). Returns `true` on
    /// success.
    fn mutate_plan_with_history(
        &mut self,
        mutation: impl FnOnce(&mut GraphPlan) -> Result<(), String>,
        record_undo: bool,
    ) -> bool {
        let backup = self.plan.clone();
        self.last_connection_gain = None;
        if let Err(message) = mutation(&mut self.plan) {
            self.report_error(message);
            self.last_macro_update = None;
            return false;
        }
        if self.host_active && self.config.is_some() {
            self.shared.update_status(|status| {
                status.loading = true;
                status.error = None;
            });
            if let Err(message) = self.rebuild(false, true) {
                self.plan = backup;
                self.report_error(message);
                self.last_macro_update = None;
                self.last_connection_gain = None;
                return false;
            }
        }
        if record_undo {
            self.push_undo(backup);
        } else {
            // The existing undo snapshot (before the drag started) stays the step to restore.
            self.redo_stack.clear();
            self.update_history_flags();
        }
        self.persist_plan();
        true
    }

    fn undo(&mut self) {
        let Some(previous) = self.undo_stack.pop() else {
            return;
        };
        // Persist the live plugin states into the current plan so the redo snapshot (and any
        // removed node restored later) carries the latest plugin state.
        self.capture_live_states();
        self.last_macro_update = None;
        self.last_connection_gain = None;
        self.last_module_update = None;
        self.last_sequencer_update = None;
        let current = std::mem::replace(&mut self.plan, previous);
        self.redo_stack.push(current);
        self.finish_restore(true);
    }

    fn redo(&mut self) {
        let Some(next) = self.redo_stack.pop() else {
            return;
        };
        self.capture_live_states();
        self.last_macro_update = None;
        self.last_connection_gain = None;
        self.last_module_update = None;
        self.last_sequencer_update = None;
        let current = std::mem::replace(&mut self.plan, next);
        self.undo_stack.push(current);
        self.finish_restore(false);
    }

    /// Applies the plan restored by undo/redo (`self.plan` already holds it): rebuilds the audio
    /// graph only when the audio structure changed, otherwise updates positions/mixer settings
    /// live without reloading any plugin.
    fn finish_restore(&mut self, was_undo: bool) {
        let mut failed = None;
        if self.host_active && self.config.is_some() {
            let needs_rebuild = self.built_plan.as_ref().is_none_or(|built| {
                !same_audio_structure(built, &self.plan) || !same_macro_model(built, &self.plan)
            });
            if needs_rebuild {
                self.shared.update_status(|status| {
                    status.loading = true;
                    status.error = None;
                });
                if let Err(message) = self.rebuild(false, true) {
                    failed = Some(message);
                }
            } else {
                self.apply_live_plan_to_status();
            }
        }
        if let Some(message) = failed {
            // Pop the restored (failed) plan back onto its stack and restore the current state.
            let failed_plan = std::mem::replace(
                &mut self.plan,
                if was_undo {
                    self.redo_stack.pop().unwrap_or_else(GraphPlan::default_patch)
                } else {
                    self.undo_stack.pop().unwrap_or_else(GraphPlan::default_patch)
                },
            );
            if was_undo {
                self.undo_stack.push(failed_plan);
            } else {
                self.redo_stack.push(failed_plan);
            }
            self.report_error(message);
        }
        self.persist_plan();
        self.update_history_flags();
    }

    /// Applies a plan whose audio structure did not change (positions, names, mixer lane settings,
    /// module parameters/state, title) to the live controls and the UI snapshot without
    /// rebuilding the graph.
    fn apply_live_plan_to_status(&mut self) {
        let mut mixer_ids: Vec<NodeId> = Vec::new();
        let mut module_ids: Vec<NodeId> = Vec::new();
        for plan_node in &self.plan.nodes {
            match &plan_node.kind {
                PlanKind::Mixer { lanes, settings } => {
                    mixer_ids.push(plan_node.id);
                    let control = match self
                        .mixer_controls
                        .get(&plan_node.id)
                        .filter(|control| control.lane_count() == *lanes)
                        .cloned()
                    {
                        Some(control) => control,
                        None => {
                            let control = Arc::new(MixerControl::new(*lanes));
                            self.mixer_controls
                                .insert(plan_node.id, Arc::clone(&control));
                            control
                        }
                    };
                    control.set_all(settings);
                }
                PlanKind::Module(module) => {
                    module_ids.push(plan_node.id);
                    let control = self
                        .module_controls
                        .entry(plan_node.id)
                        .or_insert_with(|| Arc::new(ModuleControl::new(&module.state)))
                        .clone();
                    control.set_state(&module.state);
                    if module.kind == ModuleKind::FmSynth {
                        control.ensure_fm_wavetables_loaded();
                    }
                }
                _ => {}
            }
        }
        self.mixer_controls.retain(|id, _| mixer_ids.contains(id));
        self.module_controls.retain(|id, _| module_ids.contains(id));
        let connections = self.plan.connections.clone();
        self.connection_gains
            .retain(|connection, _| connections.contains(connection));
        for connection in &connections {
            let gain = self.plan.connection_gain(connection);
            let control = self
                .connection_gains
                .entry(*connection)
                .or_insert_with(|| Arc::new(ConnectionGainControl::new(gain)));
            control.set(gain);
        }
        self.connection_midi_filters
            .retain(|connection, _| connections.contains(connection));
        for connection in connections
            .iter()
            .filter(|connection| connection.kind == PortType::Midi)
        {
            let channel = self.plan.connection_midi_channel(connection);
            let control = self
                .connection_midi_filters
                .entry(*connection)
                .or_insert_with(|| Arc::new(ConnectionMidiFilter::new(channel)));
            control.set(channel);
        }
        let connection_gains = self.connection_gains.clone();
        let connection_midi_filters = self.connection_midi_filters.clone();
        let title = self.plan.title.clone();
        let nodes: Vec<(NodeId, String, (f32, f32))> = self
            .plan
            .nodes
            .iter()
            .map(|node| {
                let kind = match node.kind {
                    PlanKind::Input => NodeKind::Input,
                    PlanKind::Output { .. } => NodeKind::Output,
                    PlanKind::Plugin(_) => NodeKind::Plugin,
                    PlanKind::Mixer { .. } => NodeKind::Mixer,
                    PlanKind::Module(_) => NodeKind::Module,
                };
                let module_kind = match &node.kind {
                    PlanKind::Module(module) => Some(module.kind),
                    _ => None,
                };
                (
                    node.id,
                    localize_status_node_name(&node.name, kind, module_kind),
                    node.position,
                )
            })
            .collect();
        let module_nodes: Vec<(NodeId, ModuleKind, Arc<ModuleControl>)> = self
            .plan
            .nodes
            .iter()
            .filter_map(|node| match &node.kind {
                PlanKind::Module(module) => Some((
                    node.id,
                    module.kind,
                    self.module_controls
                        .get(&node.id)
                        .cloned()
                        .unwrap_or_else(|| Arc::new(ModuleControl::new(&module.state))),
                )),
                _ => None,
            })
            .collect();
        let module_params: HashMap<(NodeId, ParamId), (ModuleKind, f32)> = self
            .plan
            .nodes
            .iter()
            .filter_map(|node| match &node.kind {
                PlanKind::Module(module) => Some((
                    node.id,
                    module.kind,
                    module.state.clone(),
                )),
                _ => None,
            })
            .flat_map(|(node_id, kind, state)| {
                kind.parameters()
                    .iter()
                    .map(move |descriptor| {
                        (
                            (node_id, descriptor.id),
                            (kind, state.parameter(descriptor.id)),
                        )
                    })
            })
            .collect();
        // Bump the graph generation only when a module parameter value changed (module undo/redo)
        // so the UI resynchronizes generic host parameters; pure moves/title/mixer edits keep the
        // same generation and do not force a host-parameter sync.
        let module_params_changed = self.shared.status().graph.as_ref().is_some_and(|graph| {
            graph.params.iter().any(|entry| {
                let (Some(node_id), Some(hosted_id)) = (entry.node_id, entry.hosted_id) else {
                    return false;
                };
                module_params
                    .get(&(node_id, hosted_id))
                    .is_some_and(|(_, value)| {
                        (entry.current_value - f64::from(*value)).abs() > 1e-9
                    })
            })
        });
        if module_params_changed {
            self.generation = self.generation.saturating_add(1);
        }
        let generation = self.generation;
        self.shared.update_status(|status| {
            status.loading = false;
            status.error = None;
            if let Some(graph) = status.graph.as_mut() {
                graph.title = title;
                graph.generation = generation;
                graph.connection_gains = connection_gains;
                graph.connection_midi_filters = connection_midi_filters;
                for node in &mut graph.nodes {
                    if let Some((_, name, position)) =
                        nodes.iter().find(|(id, _, _)| *id == node.id)
                    {
                        node.name = name.clone();
                        node.position = *position;
                    }
                    if let Some((_, kind, control)) =
                        module_nodes.iter().find(|(id, _, _)| *id == node.id)
                    {
                        node.module_kind = Some(*kind);
                        node.module = Some(Arc::clone(control));
                    }
                }
                // Refresh module parameter current values/displays in the exposed parameter list.
                for entry in &mut graph.params {
                    let (Some(node_id), Some(hosted_id)) = (entry.node_id, entry.hosted_id) else {
                        continue;
                    };
                    if let Some((kind, value)) = module_params.get(&(node_id, hosted_id)) {
                        entry.current_value = f64::from(*value);
                        entry.display = module_parameter_display(*kind, hosted_id, *value);
                    }
                }
            }
        });
        self.built_plan = Some(self.plan.clone());
    }

    /// Re-reads hosted plugin latency when a plugin signalled a latency change (VST3
    /// `restartComponent(kLatencyChanged)`, CLAP `host_latency.changed()`), then rebuilds the
    /// compiled graph (reusing live plugins) so branch delay compensation and the latency
    /// reported to the DAW match the new value. Runs on the loader thread only; the audio thread
    /// is briefly paused while the plugin instance is queried.
    fn poll_latency_changes(&mut self) {
        if !self.host_active || self.live_plugins.is_empty() {
            return;
        }
        // Main-thread callbacks use the CLAP main handle and do not need the audio thread to be
        // paused, so service them immediately without disturbing processing.
        for live in self.live_plugins.values() {
            if live.core.host_callback_pending() {
                live.core.service_host_callback();
            }
        }
        let restart_requested = self
            .live_plugins
            .values()
            .any(|live| live.core.restart_request_pending());
        let latency_pending = self
            .live_plugins
            .values()
            .any(|live| live.core.latency_change_pending());
        let refresh_pending = self
            .live_plugins
            .values()
            .any(|live| live.core.parameter_refresh_pending());
        if !restart_requested && !latency_pending && !refresh_pending {
            return;
        }
        let outcome = self
            .shared
            .with_audio_paused(Duration::from_millis(120), || {
                let mut changed = false;
                let mut restart = false;
                let mut refresh = false;
                for live in self.live_plugins.values() {
                    if live.core.restart_request_pending() && live.core.take_restart_request() {
                        restart = true;
                    }
                    if live.core.parameter_refresh_pending() && live.core.take_parameter_refresh() {
                        live.core.refresh_parameter_values(&live.param_infos);
                        refresh = true;
                    }
                    if !live.core.take_latency_changed() {
                        continue;
                    }
                    let latency = live.core.latency_samples().min(MAX_LATENCY_SAMPLES);
                    if latency != live.latency_samples.load(Ordering::Acquire) {
                        live.latency_samples.store(latency, Ordering::Release);
                        changed = true;
                    }
                }
                (changed, restart, refresh)
            });
        // Audio thread did not acknowledge in time: the flags stay set and we retry next tick.
        let Some((changed, restart, refresh)) = outcome else {
            return;
        };
        if restart {
            // A CLAP plugin asked the host to restart it (or rescan parameters / ports): its
            // parameter and bus lists must be re-queried, which only happens when the instance
            // is re-created. Capture the live states first so no preset edit is lost.
            self.capture_live_states();
            if let Err(message) = self.rebuild(false, false) {
                self.report_error(message);
            }
        } else if changed || refresh {
            if let Err(message) = self.rebuild(false, true) {
                self.report_error(message);
            }
        }
    }

    /// Builds, compiles and publishes the graph described by the plan (does not roll back the
    /// plan on error; callers handle rollback). In lenient mode (restored patch), connections
    /// that no longer match the loaded plugins' ports are dropped with a warning instead of
    /// failing the whole restore.
    /// Rebuilds the graph from the current plan. Shared control blocks (module controls, mixer
    /// lanes, connection gains/filters) are mutated while preparing the new graph; if anything
    /// fails before publication they are restored to their previous values so the still-active
    /// graph and the UI never observe a half-applied plan.
    fn rebuild(&mut self, lenient: bool, reuse_existing: bool) -> Result<(), String> {
        let module_snapshot: Vec<(NodeId, Arc<ModuleControl>, ModuleState)> = self
            .module_controls
            .iter()
            .map(|(id, control)| (*id, Arc::clone(control), control.state()))
            .collect();
        let mixer_snapshot: Vec<(NodeId, Arc<MixerControl>, Vec<MixerLaneSettings>)> = self
            .mixer_controls
            .iter()
            .map(|(id, control)| {
                let settings = (0..control.lane_count())
                    .map(|lane| control.lane(lane))
                    .collect();
                (*id, Arc::clone(control), settings)
            })
            .collect();
        let gain_snapshot: Vec<(Connection, Arc<ConnectionGainControl>, f32)> = self
            .connection_gains
            .iter()
            .map(|(connection, control)| (*connection, Arc::clone(control), control.get()))
            .collect();
        let filter_snapshot: Vec<(Connection, Arc<ConnectionMidiFilter>, Option<u8>)> = self
            .connection_midi_filters
            .iter()
            .map(|(connection, control)| (*connection, Arc::clone(control), control.get()))
            .collect();
        let result = self.rebuild_inner(lenient, reuse_existing);
        if result.is_err() {
            self.module_controls
                .retain(|id, _| module_snapshot.iter().any(|(snapshot_id, _, _)| snapshot_id == id));
            for (id, control, state) in module_snapshot {
                control.set_state(&state);
                self.module_controls.insert(id, control);
            }
            self.mixer_controls
                .retain(|id, _| mixer_snapshot.iter().any(|(snapshot_id, _, _)| snapshot_id == id));
            for (id, control, settings) in mixer_snapshot {
                control.set_all(&settings);
                self.mixer_controls.insert(id, control);
            }
            self.connection_gains.retain(|connection, _| {
                gain_snapshot
                    .iter()
                    .any(|(snapshot_connection, _, _)| snapshot_connection == connection)
            });
            for (connection, control, gain) in gain_snapshot {
                control.set(gain);
                self.connection_gains.insert(connection, control);
            }
            self.connection_midi_filters.retain(|connection, _| {
                filter_snapshot
                    .iter()
                    .any(|(snapshot_connection, _, _)| snapshot_connection == connection)
            });
            for (connection, control, channel) in filter_snapshot {
                control.set(channel);
                self.connection_midi_filters.insert(connection, control);
            }
        }
        result
    }

    fn rebuild_inner(&mut self, lenient: bool, reuse_existing: bool) -> Result<(), String> {
        let config = self
            .config
            .ok_or_else(|| tr("Audio configuration unavailable", "Configuration audio indisponible").to_string())?;
        if config.max_block_size == 0 || config.max_block_size > MAX_BLOCK_SIZE_LIMIT {
            return Err(tr_fmt!(
                "Invalid maximum block size ({}, expected 1..={MAX_BLOCK_SIZE_LIMIT})", "Taille de bloc maximale invalide ({}, attendu 1..={MAX_BLOCK_SIZE_LIMIT})",
                config.max_block_size
            ));
        }
        if !config.sample_rate.is_finite() || config.sample_rate <= 0.0 {
            return Err(tr_fmt!(
                "Invalid sample rate ({})", "Fréquence d'échantillonnage invalide ({})",
                config.sample_rate
            ));
        }
        let mut warnings = std::mem::take(&mut self.pending_warnings);
        let host_snapshot = self.host_params.snapshot();
        let accept_host_snapshot = self.accept_host_snapshot;
        self.accept_host_snapshot = false;
        let previous_exposed = self.last_exposed;
        let mut new_exposed = [None; EXPOSED_PARAMETER_COUNT];
        let host_binding_current = |slot: usize, node_id: NodeId, parameter: ParamId| -> bool {
            accept_host_snapshot
                || previous_exposed.get(slot).copied().flatten()
                    == Some(ExposedBindingKey { node_id, parameter })
        };

        // Phase 1: reuse live plugin instances that are unaffected by this edit; load every new
        // plugin node (without configuring it yet), restoring its saved state blob when present.
        // Restored nodes whose plugin file is missing are marked "missing" and keep their saved
        // port layout so their connections remain valid.
        let mut pending: Vec<PendingPlugin> = Vec::new();
        let mut missing_meta: Vec<MissingPluginMeta> = Vec::new();
        let mut new_live: HashMap<NodeId, Arc<LivePlugin>> = HashMap::new();
        for plan_node in &self.plan.nodes {
            let PlanKind::Plugin(plugin_plan) = &plan_node.kind else {
                continue;
            };
            let node_id = plan_node.id;
            let node_name = plan_node.name.clone();
            let bypass = plan_node.bypass;
            if reuse_existing {
                if let Some(live) = self
                    .live_plugins
                    .get(&node_id)
                    .filter(|live| live.matches_plan(plugin_plan, config))
                    .cloned()
                {
                    new_live.insert(node_id, Arc::clone(&live));
                    pending.push(PendingPlugin {
                        node_id,
                        plugin_name: live.plugin_name.clone(),
                        display_name: String::new(),
                        format: live.format.clone(),
                        plugin_id: live.plugin_id.clone(),
                        path: live.path.clone(),
                        editor: live.editor.clone(),
                        input_counts: live.input_counts.clone(),
                        output_counts: live.output_counts.clone(),
                        input_names: live.input_names.clone(),
                        output_names: live.output_names.clone(),
                        midi_inputs: live.midi_inputs,
                        midi_outputs: live.midi_outputs,
                        param_infos: live.param_infos.clone(),
                        macro_params: Arc::clone(&live.macro_params),
                        parameters: live.parameters.clone(),
                        bindings: [None; EXPOSED_PARAMETER_COUNT],
                        exposed: Vec::new(),
                        keep_name: plugin_plan.keep_name,
                        bypass,
                        latency_samples: live.latency_samples.load(Ordering::Acquire),
                        resend_mask: 0,
                        source: PendingPluginSource::Reused { live },
                    });
                    continue;
                }
            }
            match host_core::load_plugin_with_id(&plugin_plan.path, &plugin_plan.plugin_id) {
                Ok(mut instance) => {
                    if let Some(blob) = plugin_plan.state.as_deref() {
                        if let Err(err) = instance.set_state(blob) {
                            warnings.push(tr_fmt!(
                                "State of \"{node_name}\" not restored: {err}", "État de « {node_name} » non restauré : {err}"
                            ));
                        }
                    }
                    let info: InstanceInfo = instance.info().clone();
                    // Keep the candidate editor handle; `has_editor()` is probed after configure
                    // (when the plugin is active) so views can be created by more plug-ins.
                    let editor = instance.editor();
                    let input_buses: Vec<AudioBusInfo> = instance.audio_input_buses().to_vec();
                    let output_buses: Vec<AudioBusInfo> = instance.audio_output_buses().to_vec();
                    if input_buses.len() > MAX_BUSES {
                        return Err(tr_fmt!(
                            "\"{}\": too many audio input buses ({} > {MAX_BUSES})", "« {} » : trop de bus d'entrée audio ({} > {MAX_BUSES})",
                            info.name,
                            input_buses.len()
                        ));
                    }
                    if output_buses.len() > MAX_BUSES {
                        return Err(tr_fmt!(
                            "\"{}\": too many audio output buses ({} > {MAX_BUSES})", "« {} » : trop de bus de sortie audio ({} > {MAX_BUSES})",
                            info.name,
                            output_buses.len()
                        ));
                    }
                    let mut input_counts = Vec::with_capacity(input_buses.len());
                    for (index, bus) in input_buses.iter().enumerate() {
                        if bus.channel_count > MAX_CHANNELS {
                            return Err(tr_fmt!(
                                "\"{}\": input bus {index} has {} channels (maximum {MAX_CHANNELS})", "« {} » : bus d'entrée {index} à {} canaux (maximum {MAX_CHANNELS})",
                                info.name, bus.channel_count
                            ));
                        }
                        input_counts.push(bus.channel_count);
                    }
                    let mut output_counts = Vec::with_capacity(output_buses.len());
                    for (index, bus) in output_buses.iter().enumerate() {
                        if bus.channel_count > MAX_CHANNELS {
                            return Err(tr_fmt!(
                                "\"{}\": output bus {index} has {} channels (maximum {MAX_CHANNELS})", "« {} » : bus de sortie {index} à {} canaux (maximum {MAX_CHANNELS})",
                                info.name, bus.channel_count
                            ));
                        }
                        output_counts.push(bus.channel_count);
                    }
                    let input_names: Vec<String> = input_buses
                        .iter()
                        .map(|bus| bus.name.trim().to_string())
                        .collect();
                    let output_names: Vec<String> = output_buses
                        .iter()
                        .map(|bus| bus.name.trim().to_string())
                        .collect();
                    let mut param_infos = Vec::with_capacity(instance.parameter_count());
                    for param_index in 0..instance.parameter_count() {
                        let param = instance.parameter_info(param_index).map_err(|err| {
                            tr_fmt!("\"{}\": parameter {param_index} unreadable: {err}", "« {} » : paramètre {param_index} illisible : {err}", info.name)
                        })?;
                        param_infos.push(param);
                    }
                    let midi_inputs = usize::from(!instance.midi_input_ports().is_empty());
                    let midi_outputs = usize::from(!instance.midi_output_ports().is_empty());
                    let parameters = PluginParameterHandle::new(&param_infos);
                    let macro_params = Arc::new(
                        param_infos
                            .iter()
                            .filter_map(|param| macro_param_info(param, &parameters))
                            .collect::<Vec<_>>(),
                    );
                    pending.push(PendingPlugin {
                        node_id,
                        plugin_name: info.name.clone(),
                        display_name: String::new(),
                        format: info.format.as_str().to_string(),
                        plugin_id: info.plugin_id.clone(),
                        path: plugin_plan.path.clone(),
                        editor,
                        input_counts,
                        output_counts,
                        input_names,
                        output_names,
                        midi_inputs,
                        midi_outputs,
                        param_infos,
                        macro_params,
                        parameters,
                        bindings: [None; EXPOSED_PARAMETER_COUNT],
                        exposed: Vec::new(),
                        keep_name: plugin_plan.keep_name,
                        bypass,
                        latency_samples: 0,
                        resend_mask: 0,
                        source: PendingPluginSource::Fresh {
                            instance,
                            state_blob: plugin_plan.state.clone(),
                            param_mapping: Arc::new(HostedParamMapping::new()),
                        },
                    });
                }
                Err(err) => {
                    if plugin_plan.allow_missing {
                        missing_meta.push(MissingPluginMeta {
                            node_id,
                            display_name: node_name,
                            format: plugin_plan.format.clone(),
                            plugin_id: plugin_plan.plugin_id.clone(),
                            path: plugin_plan.path.clone(),
                            input_counts: plugin_plan.audio_inputs.clone(),
                            output_counts: plugin_plan.audio_outputs.clone(),
                            midi_inputs: plugin_plan.midi_inputs,
                            midi_outputs: plugin_plan.midi_outputs,
                        });
                    } else {
                        return Err(tr_fmt!(
                            "Could not load '{}': {err}", "Chargement de '{}' impossible : {err}",
                            plugin_plan.path.display()
                        ));
                    }
                }
            }
        }

        // Resolve unique display names for the plugin nodes (restored nodes keep their saved
        // name when possible) and record them in the plan.
        let mut used_names: Vec<String> = self
            .plan
            .nodes
            .iter()
            .filter(|node| !matches!(node.kind, PlanKind::Plugin(_)))
            .map(|node| node.name.clone())
            .collect();
        for plugin in &mut pending {
            let existing = self
                .plan
                .node(plugin.node_id)
                .map(|node| node.name.trim().to_string())
                .unwrap_or_default();
            let base = if plugin.plugin_name.trim().is_empty() {
                plugin
                    .path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Plugin".to_string())
            } else {
                plugin.plugin_name.clone()
            };
            let name = if plugin.keep_name
                && !existing.is_empty()
                && !used_names.iter().any(|used| used == &existing)
            {
                existing
            } else {
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while used_names.iter().any(|used| used == &candidate) {
                    candidate = format!("{base} #{suffix}");
                    suffix = suffix.saturating_add(1);
                }
                candidate
            };
            used_names.push(name.clone());
            plugin.display_name = name;
        }
        for missing in &mut missing_meta {
            let existing = self
                .plan
                .node(missing.node_id)
                .map(|node| node.name.trim().to_string())
                .unwrap_or_default();
            let base = if existing.is_empty() {
                missing
                    .path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Plugin".to_string())
            } else {
                existing
            };
            let mut candidate = base.clone();
            let mut suffix = 2u32;
            while used_names.iter().any(|used| used == &candidate) {
                candidate = format!("{base} #{suffix}");
                suffix = suffix.saturating_add(1);
            }
            used_names.push(candidate.clone());
            missing.display_name = candidate;
        }
        for plugin in &pending {
            if let Some(plan_node) = self
                .plan
                .nodes
                .iter_mut()
                .find(|node| node.id == plugin.node_id)
            {
                plan_node.name = plugin.display_name.clone();
            }
        }
        for missing in &missing_meta {
            if let Some(plan_node) = self
                .plan
                .nodes
                .iter_mut()
                .find(|node| node.id == missing.node_id)
            {
                plan_node.name = missing.display_name.clone();
                if let PlanKind::Plugin(plugin_plan) = &mut plan_node.kind {
                    plugin_plan.missing = true;
                }
            }
        }

        // Phase 2: bind the 32 generic host parameters sequentially across plugin nodes.
        // Reused plugins share their mapping with the running audio graph/editor callbacks, so
        // their new bindings are only stored once compilation succeeds (see below).
        let mut reused_bindings: Vec<(
            Arc<HostedParamMapping>,
            [Option<HostedParamBinding>; EXPOSED_PARAMETER_COUNT],
        )> = Vec::new();
        let mut next_slot = 0usize;
        for plugin in &mut pending {
            for param in &plugin.param_infos {
                if next_slot >= EXPOSED_PARAMETER_COUNT {
                    break;
                }
                if param.hidden || param.read_only || !param.can_automate || param.is_bypass {
                    continue;
                }
                let (current_value, display) = match &plugin.source {
                    PendingPluginSource::Fresh { .. } => {
                        (param.default_normalized, String::new())
                    }
                    PendingPluginSource::Reused { live } => {
                        let cached = live
                            .param_values
                            .iter()
                            .find(|(id, _, _)| *id == param.id)
                            .map(|(_, value, display)| (*value, display.clone()))
                            .unwrap_or((param.default_normalized, String::new()));
                        let previous_slot = previous_exposed.iter().position(|entry| {
                            *entry
                                == Some(ExposedBindingKey {
                                    node_id: plugin.node_id,
                                    parameter: param.id,
                                })
                        });
                        previous_slot
                            .filter(|slot| host_snapshot.is_touched(*slot))
                            .map(|slot| {
                                (f64::from(host_snapshot.value(slot)), cached.1.clone())
                            })
                            .unwrap_or(cached)
                    }
                };
                plugin.bindings[next_slot] = Some(HostedParamBinding { hosted_id: param.id });
                new_exposed[next_slot] = Some(ExposedBindingKey {
                    node_id: plugin.node_id,
                    parameter: param.id,
                });
                plugin.exposed.push(ExposedParamInfo {
                    index: next_slot,
                    node_id: Some(plugin.node_id),
                    hosted_id: Some(param.id),
                    title: param.title.clone(),
                    default_normalized: param.default_normalized,
                    current_value,
                    display,
                });
                next_slot += 1;
            }
            match &plugin.source {
                PendingPluginSource::Fresh { param_mapping, .. } => {
                    param_mapping.store_bindings(&plugin.bindings);
                }
                PendingPluginSource::Reused { live } => {
                    let mut mask = 0u32;
                    for entry in &plugin.exposed {
                        let Some(hosted_id) = entry.hosted_id else {
                            continue;
                        };
                        if !host_binding_current(entry.index, plugin.node_id, hosted_id)
                            || !host_snapshot.is_touched(entry.index)
                        {
                            continue;
                        }
                        let last = live.param_mapping.host_last_for(hosted_id);
                        let current = host_snapshot.value(entry.index);
                        if !last.is_finite() || (last - current).abs() > f32::EPSILON {
                            mask |= 1u32 << entry.index;
                        }
                    }
                    plugin.resend_mask = mask;
                    reused_bindings.push((Arc::clone(&live.param_mapping), plugin.bindings));
                }
            }
        }

        // Phase 2b: prepare built-in module control blocks (reused across rebuilds), bind their
        // parameters to the remaining generic host slots and create their processors.
        let mut module_meta: Vec<ModuleMeta> = Vec::new();
        let mut module_host_bindings: HashMap<NodeId, Vec<ModuleHostBinding>> = HashMap::new();
        let mut module_processors: HashMap<NodeId, Box<dyn BuiltinModule>> = HashMap::new();
        let mut module_ids: Vec<NodeId> = Vec::new();
        for plan_node in &self.plan.nodes {
            let PlanKind::Module(module_plan) = &plan_node.kind else {
                continue;
            };
            let kind = module_plan.kind;
            let state = module_plan.state.clone().sanitized();
            module_ids.push(plan_node.id);
            let control = self
                .module_controls
                .get(&plan_node.id)
                .filter(|control| control.kind() == kind)
                .cloned()
                .unwrap_or_else(|| Arc::new(ModuleControl::new(&state)));
            control.set_state(&state);
            self.module_controls
                .insert(plan_node.id, Arc::clone(&control));

            let macro_params: Arc<Vec<MacroParamInfo>> = Arc::new(
                kind.parameters()
                    .iter()
                    .map(|descriptor| MacroParamInfo {
                        id: descriptor.id,
                        title: descriptor.title().to_string(),
                        short_title: descriptor.short_title().to_string(),
                        units: descriptor.units.to_string(),
                        step_count: descriptor.step_count,
                        default_normalized: f64::from(descriptor.default_normalized),
                        plugin_params: None,
                    })
                    .collect(),
            );
            let mut exposed = Vec::new();
            let mut bindings = Vec::new();
            for descriptor in kind.parameters() {
                if next_slot >= EXPOSED_PARAMETER_COUNT {
                    break;
                }
                let id = descriptor.id;
                let mut current = control.parameter(id);
                if host_binding_current(next_slot, plan_node.id, id)
                    && host_snapshot.is_touched(next_slot)
                {
                    current = host_snapshot.value(next_slot).clamp(0.0, 1.0);
                    control.set_parameter(id, current);
                }
                let binding_key = ExposedBindingKey {
                    node_id: plan_node.id,
                    parameter: id,
                };
                new_exposed[next_slot] = Some(binding_key);
                bindings.push(ModuleHostBinding {
                    parameter: id,
                    host_slot: next_slot,
                    initial_host_value: host_snapshot.value(next_slot),
                    host_owned: host_binding_current(next_slot, plan_node.id, id)
                        && host_snapshot.is_touched(next_slot),
                });
                exposed.push(ExposedParamInfo {
                    index: next_slot,
                    node_id: Some(plan_node.id),
                    hosted_id: Some(id),
                    title: descriptor.title().to_string(),
                    default_normalized: f64::from(descriptor.default_normalized),
                    current_value: f64::from(current),
                    display: module_parameter_display(kind, id, current),
                });
                next_slot += 1;
            }
            let mut processor = create_builtin_module(kind, Arc::clone(&control));
            processor
                .configure(config.sample_rate, config.max_block_size)
                .map_err(|err| {
                    tr_fmt!(
                        "Could not configure module \"{}\": {err}", "Configuration du module « {} » impossible : {err}",
                        plan_node.name
                    )
                })?;
            module_processors.insert(plan_node.id, processor);
            module_host_bindings.insert(plan_node.id, bindings);
            module_meta.push(ModuleMeta {
                node_id: plan_node.id,
                kind,
                control,
                macro_params,
                exposed,
            });
        }

        // Phase 2c: expose mixer lane parameters (Gain, Pan, Mute, Solo per lane) like module
        // parameters: parameter browser/macro matrix metadata plus generic host slots after
        // plugin and module parameters.
        let mut mixer_meta: Vec<MixerMeta> = Vec::new();
        let mut mixer_host_bindings: HashMap<NodeId, Vec<MixerHostBinding>> = HashMap::new();
        for plan_node in &self.plan.nodes {
            let PlanKind::Mixer { lanes, settings } = &plan_node.kind else {
                continue;
            };
            let lane_count = (*lanes).min(MIXER_PARAMETER_MAX_LANES);
            let mut macro_params = Vec::with_capacity(lane_count * 4);
            let mut exposed = Vec::new();
            let mut bindings = Vec::new();
            for lane in 0..lane_count {
                let lane_settings = settings
                    .get(lane)
                    .copied()
                    .unwrap_or_default()
                    .sanitized();
                for kind in MixerParamKind::ALL {
                    let id = mixer_parameter_id(lane, kind);
                    let (kind_title, short_kind, units, step_count) = match kind {
                        MixerParamKind::Gain => (tr("Gain", "Gain"), "Gain", "dB", 0),
                        MixerParamKind::Pan => (tr("Pan", "Pan"), "Pan", "", 0),
                        MixerParamKind::Mute => (tr("Mute", "Mute"), "M", "", 1),
                        MixerParamKind::Solo => (tr("Solo", "Solo"), "S", "", 1),
                    };
                    let title = tr_fmt!("Lane {} {}", "Voie {} {}", lane + 1, kind_title);
                    let short_title = format!("L{} {short_kind}", lane + 1);
                    let default_normalized = mixer_parameter_default_normalized(kind);
                    macro_params.push(MacroParamInfo {
                        id,
                        title: title.clone(),
                        short_title,
                        units: units.to_string(),
                        step_count,
                        default_normalized: f64::from(default_normalized),
                        plugin_params: None,
                    });
                    if next_slot < EXPOSED_PARAMETER_COUNT {
                        let mut current = mixer_parameter_from_settings(lane_settings, kind);
                        let host_owned = host_binding_current(next_slot, plan_node.id, id)
                            && host_snapshot.is_touched(next_slot);
                        if host_owned {
                            current = host_snapshot.value(next_slot).clamp(0.0, 1.0);
                        }
                        bindings.push(MixerHostBinding {
                            lane,
                            kind,
                            host_slot: next_slot,
                            initial_host_value: host_snapshot.value(next_slot),
                            host_owned,
                        });
                        exposed.push(ExposedParamInfo {
                            index: next_slot,
                            node_id: Some(plan_node.id),
                            hosted_id: Some(id),
                            title,
                            default_normalized: f64::from(default_normalized),
                            current_value: f64::from(current),
                            display: mixer_parameter_display(kind, current),
                        });
                        next_slot += 1;
                    }
                }
            }
            if !bindings.is_empty() {
                mixer_host_bindings.insert(plan_node.id, bindings);
            }
            mixer_meta.push(MixerMeta {
                node_id: plan_node.id,
                macro_params: Arc::new(macro_params),
                exposed,
            });
        }

        // Compile the macro plan off the audio thread: keep only assignments whose macro/source
        // exists and whose target node + parameter currently exist. Rows with missing targets
        // stay in the UI model/plan but are not sent to any plugin/module.
        let valid_macro_assignments: Vec<MacroAssignment> = self
            .plan
            .macro_assignments
            .iter()
            .filter(|assignment| {
                if assignment.parameter == UNSET_TARGET_PARAMETER {
                    return false;
                }
                let source_ok = self.plan.macro_exists(assignment.macro_id)
                    || is_midi_cc_source_id(assignment.macro_id)
                    || is_aftertouch_source_id(assignment.macro_id)
                    || (is_modulator_source_id(assignment.macro_id)
                        && modulator_source_node(assignment.macro_id).is_some_and(|source_node| {
                            self.plan.node(source_node).is_some_and(|node| {
                                matches!(&node.kind, PlanKind::Module(module)
                                    if module.kind.is_modulator())
                            })
                        }));
                let target_ok = pending.iter().any(|plugin| {
                    plugin.node_id == assignment.node
                        && plugin
                            .macro_params
                            .iter()
                            .any(|param| param.id == assignment.parameter)
                }) || module_meta.iter().any(|module| {
                    module.node_id == assignment.node
                        && module
                            .macro_params
                            .iter()
                            .any(|param| param.id == assignment.parameter)
                }) || mixer_meta.iter().any(|mixer| {
                    mixer.node_id == assignment.node
                        && mixer
                            .macro_params
                            .iter()
                            .any(|param| param.id == assignment.parameter)
                });
                source_ok && target_ok
            })
            .cloned()
            .collect();
        let mut macro_targets_by_node: HashMap<NodeId, Vec<ParamId>> = HashMap::new();
        for assignment in &valid_macro_assignments {
            macro_targets_by_node
                .entry(assignment.node)
                .or_default()
                .push(assignment.parameter);
        }
        for targets in macro_targets_by_node.values_mut() {
            targets.sort_unstable();
            targets.dedup();
        }
        let mut cc_sources: Vec<u8> = valid_macro_assignments
            .iter()
            .filter_map(|assignment| midi_cc_source_controller(assignment.macro_id))
            .collect();
        cc_sources.sort_unstable();
        cc_sources.dedup();
        let mut used_aftertouch: [bool; 2] = [false; 2];
        for assignment in &valid_macro_assignments {
            if is_aftertouch_source_id(assignment.macro_id) {
                let poly = aftertouch_source_is_poly(assignment.macro_id);
                used_aftertouch[usize::from(poly)] = true;
            }
        }
        let mut macro_plan = MacroPlan::new(self.plan.macros.clone(), valid_macro_assignments);
        for module in &module_meta {
            if module.kind.is_modulator() {
                macro_plan.add_modulator_source(
                    modulator_source_id(module.node_id),
                    module.control.modulation_handle(),
                );
            }
        }
        for controller in cc_sources {
            macro_plan.add_modulator_source(
                midi_cc_source_id(controller),
                self.shared.midi_cc.handle(controller),
            );
        }
        for (poly, used) in used_aftertouch.into_iter().enumerate() {
            if used {
                macro_plan.add_modulator_source(
                    aftertouch_source_id(poly == 1),
                    self.shared.aftertouch.handle(poly == 1),
                );
            }
        }

        // Phase 3: fresh plugins get their touched host values, state blob, edit callback,
        // configuration and start; reused plugins keep their live instance (preset, editor,
        // held notes) and only get a new wrapper with the current bindings/bypass flag.
        let mut processors: HashMap<NodeId, Box<dyn GraphPluginNode>> = HashMap::new();
        let mut plugin_meta: Vec<PluginMeta> = Vec::new();
        for mut plugin in pending {
            let bindings = plugin.bindings;
            let macro_targets = macro_targets_by_node
                .get(&plugin.node_id)
                .cloned()
                .unwrap_or_default();
            match plugin.source {
                PendingPluginSource::Reused { live } => {
                    let hosted = HostedPlugin::new(
                        Arc::clone(&live.core),
                        bindings,
                        host_snapshot,
                        Arc::clone(&live.param_mapping),
                        plugin.bypass,
                        plugin.resend_mask,
                        macro_targets,
                        plugin.latency_samples,
                    );
                    processors.insert(plugin.node_id, Box::new(hosted));
                    if let Some(plan_node) = self
                        .plan
                        .nodes
                        .iter_mut()
                        .find(|node| node.id == plugin.node_id)
                    {
                        plan_node.name = plugin.display_name.clone();
                        if let PlanKind::Plugin(plugin_plan) = &mut plan_node.kind {
                            plugin_plan.missing = false;
                            plugin_plan.keep_name = true;
                            plugin_plan.allow_missing = true;
                        }
                    }
                    plugin_meta.push(PluginMeta {
                        node_id: plugin.node_id,
                        display_name: plugin.display_name,
                        format: plugin.format,
                        plugin_id: plugin.plugin_id,
                        path: plugin.path,
                        editor: plugin.editor.take(),
                        input_counts: plugin.input_counts,
                        output_counts: plugin.output_counts,
                        input_names: plugin.input_names,
                        output_names: plugin.output_names,
                        midi_inputs: plugin.midi_inputs,
                        midi_outputs: plugin.midi_outputs,
                        exposed: plugin.exposed,
                        macro_params: plugin.macro_params,
                        latency_samples: if plugin.bypass {
                            0
                        } else {
                            plugin.latency_samples
                        },
                    });
                }
                PendingPluginSource::Fresh {
                    mut instance,
                    state_blob,
                    param_mapping,
                } => {
                    for entry in &plugin.exposed {
                        let Some(hosted_id) = entry.hosted_id else {
                            continue;
                        };
                        if host_binding_current(
                            entry.index,
                            plugin.node_id,
                            hosted_id,
                        ) && host_snapshot.is_touched(entry.index)
                        {
                            let value = host_snapshot.value(entry.index).clamp(0.0, 1.0) as f64;
                            instance.set_parameter(hosted_id, value).map_err(|err| {
                                tr_fmt!(
                                    "Could not set parameter \"{}\" (P{}) on \"{}\": {err}", "Réglage du paramètre « {} » (P{}) de « {} » impossible : {err}",
                                    entry.title,
                                    entry.index + 1,
                                    plugin.display_name
                                )
                            })?;
                        }
                    }
                    // Capture the complete plugin state after applying the host parameters and
                    // before configuring: it is saved as a base64 blob and restored on the next
                    // project open.
                    let captured_state = match instance.state() {
                        Ok(bytes) if !bytes.is_empty() => Some(bytes),
                        _ => state_blob,
                    };
                    for entry in &mut plugin.exposed {
                        let Some(hosted_id) = entry.hosted_id else {
                            continue;
                        };
                        let current = instance
                            .parameter_value(hosted_id)
                            .unwrap_or(entry.default_normalized);
                        let display = instance
                            .parameter_display(hosted_id, current)
                            .unwrap_or_default();
                        entry.current_value = current;
                        entry.display = display;
                    }
                    let param_values: Vec<(ParamId, f64, String)> = plugin
                        .exposed
                        .iter()
                        .filter_map(|entry| {
                            entry
                                .hosted_id
                                .map(|id| (id, entry.current_value, entry.display.clone()))
                        })
                        .collect();
                    // Fresh plugins already received their touched host values above; record
                    // those values as delivered for future rebuilds.
                    for entry in &plugin.exposed {
                        if entry.hosted_id.is_some() {
                            param_mapping.set_host_last(entry.index, host_snapshot.value(entry.index));
                        }
                    }

                    let mapping = Arc::clone(&param_mapping);
                    let on_hosted_edit = Arc::clone(&self.on_hosted_edit);
                    let edit_log = Arc::clone(&self.hosted_edit_log);
                    let callback_node_id = plugin.node_id;
                    let callback_parameters = plugin.parameters.clone();
                    let edit_callback: ParameterEditCallback = Arc::new(move |id, normalized| {
                        // Record every hosted parameter edit for learn mode (lock-free: this
                        // callback may run on the audio thread for CLAP output events).
                        edit_log.record(callback_node_id, id);
                        callback_parameters.record_value(id, normalized as f32);
                        if let Some(index) = mapping.host_index_for(id) {
                            on_hosted_edit(index, normalized);
                        }
                    });
                    instance.set_parameter_edit_callback(Some(edit_callback));

                    instance
                        .configure(config.sample_rate, config.max_block_size)
                        .map_err(|err| {
                            tr_fmt!(
                                "Could not configure \"{}\" ({} Hz, max block {}): {err}", "Configuration de « {} » impossible ({} Hz, bloc max {}) : {err}",
                                plugin.display_name, config.sample_rate, config.max_block_size
                            )
                        })?;
                    // Activation may negotiate a different bus layout (`setBusArrangements`):
                    // adopt the negotiated channel counts/names, otherwise the compiled graph
                    // would keep the pre-activation layout and the plugin would fail every block.
                    let negotiated_inputs: Vec<usize> = instance
                        .audio_input_buses()
                        .iter()
                        .map(|bus| bus.channel_count)
                        .collect();
                    let negotiated_outputs: Vec<usize> = instance
                        .audio_output_buses()
                        .iter()
                        .map(|bus| bus.channel_count)
                        .collect();
                    if negotiated_inputs != plugin.input_counts
                        || negotiated_outputs != plugin.output_counts
                    {
                        if negotiated_inputs.len() > MAX_BUSES
                            || negotiated_outputs.len() > MAX_BUSES
                            || negotiated_inputs.iter().any(|&count| count > MAX_CHANNELS)
                            || negotiated_outputs.iter().any(|&count| count > MAX_CHANNELS)
                        {
                            return Err(tr_fmt!(
                                "\"{}\": unsupported bus layout after activation", "« {} » : disposition de bus non prise en charge après activation",
                                plugin.display_name
                            ));
                        }
                        plugin.input_counts = negotiated_inputs;
                        plugin.output_counts = negotiated_outputs;
                        plugin.input_names = instance
                            .audio_input_buses()
                            .iter()
                            .map(|bus| bus.name.trim().to_string())
                            .collect();
                        plugin.output_names = instance
                            .audio_output_buses()
                            .iter()
                            .map(|bus| bus.name.trim().to_string())
                            .collect();
                        plugin.midi_inputs = usize::from(!instance.midi_input_ports().is_empty());
                        plugin.midi_outputs = usize::from(!instance.midi_output_ports().is_empty());
                    }
                    // Refresh the live value cache for every parameter now that the plugin is
                    // configured (restored state may differ from the parameter defaults).
                    for (index, param) in plugin.param_infos.iter().enumerate() {
                        if let Ok(value) = instance.parameter_value(param.id) {
                            plugin.parameters.set_index(index, value as f32);
                        }
                    }
                    // Only keep an editor handle for plugins that actually declare a GUI;
                    // probing now (after configure/activation) works with plug-ins that require
                    // an active component.
                    let editor = if instance.has_editor() {
                        plugin.editor.take()
                    } else {
                        None
                    };
                    let mut core = HostedPluginCore::new(
                        instance,
                        config.max_block_size,
                        plugin.parameters.clone(),
                    )
                    .map_err(|err| tr_fmt!("\"{}\": {err}", "« {} » : {err}", plugin.display_name))?;
                    core.start().map_err(|err| {
                        tr_fmt!("Could not start \"{}\": {err}", "Démarrage de « {} » impossible : {err}", plugin.display_name)
                    })?;
                    // Read the latency after activation/start: plugins such as UJAM instruments
                    // only report their real latency from setActive/setProcessing, and some also
                    // notify a change through restartComponent(kLatencyChanged) while starting.
                    plugin.latency_samples = core.latency_samples().min(MAX_LATENCY_SAMPLES);
                    let _ = core.take_latency_changed();
                    let core = Arc::new(core);
                    let live = Arc::new(LivePlugin {
                        path: plugin.path.clone(),
                        plugin_id: plugin.plugin_id.clone(),
                        format: plugin.format.clone(),
                        plugin_name: plugin.plugin_name.clone(),
                        config,
                        input_counts: plugin.input_counts.clone(),
                        output_counts: plugin.output_counts.clone(),
                        input_names: plugin.input_names.clone(),
                        output_names: plugin.output_names.clone(),
                        midi_inputs: plugin.midi_inputs,
                        midi_outputs: plugin.midi_outputs,
                        param_infos: plugin.param_infos.clone(),
                        macro_params: Arc::clone(&plugin.macro_params),
                        param_values,
                        latency_samples: AtomicU32::new(plugin.latency_samples),
                        editor: editor.clone(),
                        core: Arc::clone(&core),
                        param_mapping: Arc::clone(&param_mapping),
                        parameters: plugin.parameters.clone(),
                    });
                    new_live.insert(plugin.node_id, live);
                    let hosted = HostedPlugin::new(
                        core,
                        bindings,
                        host_snapshot,
                        Arc::clone(&param_mapping),
                        plugin.bypass,
                        0,
                        macro_targets,
                        plugin.latency_samples,
                    );
                    processors.insert(plugin.node_id, Box::new(hosted));
                    // Remember the metadata (ports, state blob, identifier) in the plan so the
                    // next save/restore round-trips exactly this node.
                    if let Some(plan_node) = self
                        .plan
                        .nodes
                        .iter_mut()
                        .find(|node| node.id == plugin.node_id)
                    {
                        plan_node.name = plugin.display_name.clone();
                        if let PlanKind::Plugin(plugin_plan) = &mut plan_node.kind {
                            plugin_plan.path = plugin.path.clone();
                            plugin_plan.format = plugin.format.clone();
                            plugin_plan.plugin_id = plugin.plugin_id.clone();
                            plugin_plan.state = captured_state;
                            plugin_plan.audio_inputs = plugin.input_counts.clone();
                            plugin_plan.audio_outputs = plugin.output_counts.clone();
                            plugin_plan.midi_inputs = plugin.midi_inputs;
                            plugin_plan.midi_outputs = plugin.midi_outputs;
                            plugin_plan.missing = false;
                            plugin_plan.keep_name = true;
                            plugin_plan.allow_missing = true;
                        }
                    }
                    plugin_meta.push(PluginMeta {
                        node_id: plugin.node_id,
                        display_name: plugin.display_name,
                        format: plugin.format,
                        plugin_id: plugin.plugin_id,
                        path: plugin.path,
                        editor,
                        input_counts: plugin.input_counts,
                        output_counts: plugin.output_counts,
                        input_names: plugin.input_names,
                        output_names: plugin.output_names,
                        midi_inputs: plugin.midi_inputs,
                        midi_outputs: plugin.midi_outputs,
                        exposed: plugin.exposed,
                        macro_params: plugin.macro_params,
                        latency_samples: if plugin.bypass {
                            0
                        } else {
                            plugin.latency_samples
                        },
                    });
                }
            }
        }

        // Move freshly added nodes to the nearest free spot now that their loaded plugin port
        // layout (and thus their exact card footprint) is known. This keeps automatic/drop
        // placement from overlapping existing nodes.
        let pending_place_nodes = std::mem::take(&mut self.pending_place_nodes);
        for node_id in pending_place_nodes {
            let Some(node) = self.plan.node(node_id) else {
                continue;
            };
            let desired = node.position;
            let size = plan_node_footprint(node);
            let obstacles: Vec<(f32, f32, f32, f32)> = self
                .plan
                .nodes
                .iter()
                .filter(|entry| entry.id != node_id)
                .map(|entry| {
                    let (width, height) = plan_node_footprint(entry);
                    (
                        entry.position.0,
                        entry.position.1,
                        entry.position.0 + width,
                        entry.position.1 + height,
                    )
                })
                .collect();
            let resolved = sanitize_position(resolve_free_position(desired, size, &obstacles));
            if let Some(entry) = self.plan.nodes.iter_mut().find(|entry| entry.id == node_id) {
                entry.position = resolved;
            }
        }

        // Phase 4: build and validate the host-core graph model.
        let mut graph = Graph::new();
        for plan_node in &self.plan.nodes {
            let node = match &plan_node.kind {
                PlanKind::Input => GraphNode::input(plan_node.id, plan_node.name.clone()),
                PlanKind::Output { ports } => GraphNode::output_with_ports(
                    plan_node.id,
                    plan_node.name.clone(),
                    *ports,
                ),
                PlanKind::Mixer { lanes, settings } => {
                    // A restored patch may reuse a node id with a different lane count: only reuse
                    // the live control when it has the same number of lanes.
                    let control = match self
                        .mixer_controls
                        .get(&plan_node.id)
                        .filter(|control| control.lane_count() == *lanes)
                        .cloned()
                    {
                        Some(control) => control,
                        None => {
                            let control = Arc::new(MixerControl::new(*lanes));
                            self.mixer_controls
                                .insert(plan_node.id, Arc::clone(&control));
                            control
                        }
                    };
                    control.set_all(settings);
                    GraphNode::mixer(plan_node.id, plan_node.name.clone(), control)
                }
                PlanKind::Plugin(_) => {
                    if let Some(meta) = plugin_meta
                        .iter()
                        .find(|meta| meta.node_id == plan_node.id)
                    {
                        GraphNode::plugin(
                            plan_node.id,
                            meta.display_name.clone(),
                            meta.input_counts.clone(),
                            meta.output_counts.clone(),
                        )
                        .with_midi_ports(meta.midi_inputs, meta.midi_outputs)
                    } else if let Some(meta) = missing_meta
                        .iter()
                        .find(|meta| meta.node_id == plan_node.id)
                    {
                        GraphNode::plugin(
                            plan_node.id,
                            meta.display_name.clone(),
                            meta.input_counts.clone(),
                            meta.output_counts.clone(),
                        )
                        .with_midi_ports(meta.midi_inputs, meta.midi_outputs)
                    } else {
                        return Err(tr_fmt!("Plugin for node {} not found", "Plugin du nœud {} introuvable", plan_node.id));
                    }
                }
                PlanKind::Module(module_plan) => GraphNode::module(
                    plan_node.id,
                    plan_node.name.clone(),
                    module_plan.kind,
                ),
            };
            graph
                .add_node(node)
                .map_err(|err| format_mutation_error(&self.plan, tr("Invalid graph", "Graphe invalide"), err))?;
        }
        let mut kept_connections = Vec::with_capacity(self.plan.connections.len());
        for connection in &self.plan.connections {
            let gain = self.plan.connection_gain(connection);
            let control = self
                .connection_gains
                .entry(*connection)
                .or_insert_with(|| Arc::new(ConnectionGainControl::new(gain)))
                .clone();
            control.set(gain);
            let midi_filter = if connection.kind == PortType::Midi {
                let channel = self.plan.connection_midi_channel(connection);
                let filter = self
                    .connection_midi_filters
                    .entry(*connection)
                    .or_insert_with(|| Arc::new(ConnectionMidiFilter::new(channel)))
                    .clone();
                filter.set(channel);
                Some(filter)
            } else {
                None
            };
            match graph.connect_with_controls(
                connection.from,
                connection.to,
                connection.kind,
                Some(control),
                midi_filter,
            ) {
                Ok(()) => kept_connections.push(*connection),
                Err(err) if lenient => {
                    warnings.push(tr_fmt!("Connection ignored: {err}", "Connexion ignorée : {err}"));
                }
                Err(err) => return Err(format_connect_error(&self.plan, err)),
            }
        }
        for missing in &missing_meta {
            processors.insert(missing.node_id, Box::new(MissingPluginNode));
        }

        // Phase 5: compile (topological order, preallocated buffers, no allocation afterwards).
        let mut compiled = graph
            .compile_with_modules_and_mixer(
                config.max_block_size,
                config.sample_rate,
                &mut processors,
                &mut module_processors,
                &module_host_bindings,
                &mixer_host_bindings,
                macro_plan,
            )
            .map_err(|err| match err {
                GraphError::Cycle { nodes } => {
                    let names: Vec<String> = nodes.iter().map(|id| self.plan.node_name(*id)).collect();
                    tr_fmt!("Compilation failed: cycle detected: {}", "Compilation impossible : cycle détecté : {}", names.join(" → "))
                }
                other => tr_fmt!("Graph compilation failed: {other}", "Compilation du graphe impossible : {other}"),
            })?;
        if !processors.is_empty() {
            // Should not happen (compile takes one processor per plugin node), but never leak an
            // extra plugin: stop and drop it on this thread.
            for (_, mut processor) in processors.drain() {
                processor.stop_node();
            }
        }
        module_processors.clear();
        // Some verification of the compiled graph: output node must exist.
        if !compiled.has_output() {
            compiled.stop();
            return Err(tr("Graph compilation failed: no Output node", "Compilation du graphe impossible : pas de nœud Sortie").to_string());
        }
        let total_latency_samples = compiled.latency_samples();

        // Compilation succeeded: publish the new bindings on the mappings shared with reused
        // plugins. Until here the old graph's callbacks kept using the previous bindings.
        for (mapping, bindings) in &reused_bindings {
            mapping.store_bindings(bindings);
        }

        // Drop mixer controls of removed nodes.
        let mixer_ids: Vec<NodeId> = self
            .plan
            .nodes
            .iter()
            .filter(|node| matches!(node.kind, PlanKind::Mixer { .. }))
            .map(|node| node.id)
            .collect();
        self.mixer_controls.retain(|id, _| mixer_ids.contains(id));
        self.module_controls.retain(|id, _| module_ids.contains(id));
        self.connection_gains
            .retain(|connection, _| kept_connections.contains(connection));
        self.connection_midi_filters
            .retain(|connection, _| kept_connections.contains(connection));

        // Phase 6: build the UI snapshot.
        let mut params: Vec<ExposedParamInfo> = (0..EXPOSED_PARAMETER_COUNT)
            .map(ExposedParamInfo::unbound)
            .collect();
        for meta in &plugin_meta {
            for entry in &meta.exposed {
                if let Some(slot) = params.get_mut(entry.index) {
                    *slot = entry.clone();
                }
            }
        }
        for meta in &module_meta {
            for entry in &meta.exposed {
                if let Some(slot) = params.get_mut(entry.index) {
                    *slot = entry.clone();
                }
            }
        }
        for meta in &mixer_meta {
            for entry in &meta.exposed {
                if let Some(slot) = params.get_mut(entry.index) {
                    *slot = entry.clone();
                }
            }
        }
        let mut nodes_status = Vec::with_capacity(self.plan.nodes.len());
        for plan_node in &self.plan.nodes {
            let (audio_inputs, audio_outputs) = graph
                .node(plan_node.id)
                .map(|node| (node.audio_inputs.clone(), node.audio_outputs.clone()))
                .unwrap_or_default();
            let meta = plugin_meta
                .iter()
                .find(|meta| meta.node_id == plan_node.id);
            let missing = missing_meta
                .iter()
                .find(|meta| meta.node_id == plan_node.id);
            let module_meta_entry = module_meta
                .iter()
                .find(|meta| meta.node_id == plan_node.id);
            let mixer_meta_entry = mixer_meta
                .iter()
                .find(|meta| meta.node_id == plan_node.id);
            let kind = match plan_node.kind {
                PlanKind::Input => NodeKind::Input,
                PlanKind::Output { .. } => NodeKind::Output,
                PlanKind::Plugin(_) => NodeKind::Plugin,
                PlanKind::Mixer { .. } => NodeKind::Mixer,
                PlanKind::Module(_) => NodeKind::Module,
            };
            let module_kind_for_name = match &plan_node.kind {
                PlanKind::Module(module) => Some(module.kind),
                _ => None,
            };
            let (midi_inputs, midi_outputs) = graph
                .node(plan_node.id)
                .map(|node| (node.midi_inputs, node.midi_outputs))
                .unwrap_or((0, 0));
            let plugin_format = meta
                .map(|meta| meta.format.clone())
                .or_else(|| missing.map(|meta| meta.format.clone()));
            let plugin_path = meta
                .map(|meta| meta.path.clone())
                .or_else(|| missing.map(|meta| meta.path.clone()));
            let plugin_id = meta
                .map(|meta| meta.plugin_id.clone())
                .or_else(|| missing.map(|meta| meta.plugin_id.clone()));
            let output_input_names: Vec<String> = if kind == NodeKind::Output {
                let ports = audio_inputs.len();
                if ports <= 1 {
                    vec!["Main".to_string()]
                } else {
                    (0..ports)
                        .map(|index| {
                            if index == 0 {
                                "Main".to_string()
                            } else {
                                tr_fmt!("Out {}", "Sortie {}", index + 1)
                            }
                        })
                        .collect()
                }
            } else {
                Vec::new()
            };
            nodes_status.push(NodeStatus {
                id: plan_node.id,
                name: localize_status_node_name(&plan_node.name, kind, module_kind_for_name),
                kind,
                audio_inputs,
                audio_outputs,
                audio_input_names: match kind {
                    NodeKind::Plugin => meta
                        .map(|meta| meta.input_names.clone())
                        .unwrap_or_default(),
                    NodeKind::Output => output_input_names,
                    NodeKind::Module
                        if module_kind_for_name == Some(ModuleKind::MidSideSplitter) =>
                    {
                        vec![tr("Stereo", "Stéréo").to_string()]
                    }
                    _ => Vec::new(),
                },
                audio_output_names: match kind {
                    NodeKind::Plugin => meta
                        .map(|meta| meta.output_names.clone())
                        .unwrap_or_default(),
                    NodeKind::Input => vec!["Main".to_string(), "Sidechain".to_string()],
                    NodeKind::Module
                        if module_kind_for_name == Some(ModuleKind::MidSideSplitter) =>
                    {
                        vec!["Mid".to_string(), "Side".to_string()]
                    }
                    _ => Vec::new(),
                },
                midi_inputs,
                midi_outputs,
                plugin_format,
                plugin_id,
                plugin_path,
                editor: meta.and_then(|meta| meta.editor.clone()),
                mixer: if kind == NodeKind::Mixer {
                    self.mixer_controls.get(&plan_node.id).cloned()
                } else {
                    None
                },
                parameters: meta
                    .map(|meta| Arc::clone(&meta.macro_params))
                    .or_else(|| module_meta_entry.map(|meta| Arc::clone(&meta.macro_params)))
                    .or_else(|| mixer_meta_entry.map(|meta| Arc::clone(&meta.macro_params)))
                    .unwrap_or_default(),
                position: plan_node.position,
                missing: missing.is_some(),
                bypass: plan_node.bypass && kind == NodeKind::Plugin,
                latency_samples: meta
                    .filter(|_| !plan_node.bypass)
                    .map(|meta| meta.latency_samples)
                    .unwrap_or(0),
                module_kind: module_meta_entry.map(|meta| meta.kind),
                module: module_meta_entry.map(|meta| Arc::clone(&meta.control)),
            });
        }
        self.generation = self.generation.saturating_add(1);
        let macros = self
            .plan
            .macros
            .iter()
            .enumerate()
            .map(|(index, definition)| MacroInfo {
                id: definition.id,
                name: definition.name.clone(),
                color: definition.color,
                value: Arc::clone(&definition.value),
                pool_slot: (index < MACRO_POOL_COUNT).then_some(index),
                assignment_count: self
                    .plan
                    .macro_assignments
                    .iter()
                    .filter(|assignment| assignment.macro_id == definition.id)
                    .count(),
            })
            .collect();
        let info = GraphInfo {
            title: self.plan.title.clone(),
            // (Module metadata is carried per node in `nodes_status`.)
            generation: self.generation,
            latency_samples: total_latency_samples,
            sample_rate: config.sample_rate,
            nodes: nodes_status,
            connections: kept_connections.clone(),
            connection_gains: self.connection_gains.clone(),
            connection_midi_filters: self.connection_midi_filters.clone(),
            params,
            macros,
            macro_assignments: self.plan.macro_assignments.clone(),
            midi_cc: Arc::clone(&self.shared.midi_cc),
            aftertouch: Arc::clone(&self.shared.aftertouch),
        };

        // Publish for the audio thread and update the UI snapshot. Route the DAW macro pool slots
        // to the macros that just entered the compiled graph before any callback can run against
        // the new mapping.
        self.route_macro_pool();
        self.shared.set_latency_samples(total_latency_samples);
        self.shared.publish(compiled);
        self.live_plugins = new_live;
        self.plan.connections = kept_connections;
        self.built_plan = Some(self.plan.clone());
        self.last_exposed = new_exposed;
        self.persist_plan();
        let warning_message = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join(" · "))
        };
        self.shared.update_status(|status| {
            status.graph = Some(info);
            status.loading = false;
            status.error = warning_message;
        });
        Ok(())
    }

    fn dispose_staging(&mut self) {
        if let Some(mut compiled) = self.shared.take_staging() {
            compiled.stop();
        }
    }

    fn drain_retired(&mut self) {
        while let Some(mut compiled) = self.shared.take_retired() {
            compiled.stop();
        }
    }
}

/// Handle owned by the host plugin: owns the loader thread and the audio-thread side state.
pub struct PluginSlot {
    shared: Arc<SlotShared>,
    fade: WetFade,
    /// Audio thread only: a staged graph was seen and the current one is fading out before swap.
    pending_swap: bool,
    /// Audio thread only: a loader state capture requested a pause; the output fades to dry
    /// before acknowledging so pausing never clicks.
    pause_fading: bool,
    loader: Option<JoinHandle<()>>,
    /// Preallocated copy of the DAW dry input (2 main channels) used for the crossfade and to
    /// restore the dry signal if the graph fails.
    dry_scratch: [Vec<f32>; 2],
    /// Preallocated copy of the DAW auxiliary (sidechain) input channels feeding the graph
    /// Input node's second audio output port.
    sidechain_scratch: [Vec<f32>; 2],
    /// Preallocated MIDI input list filled by the host wrapper before `process_block`.
    midi_in_buf: Vec<MidiEvent>,
    /// Preallocated MIDI output list filled by the active graph.
    midi_out_buf: Vec<MidiEvent>,
    /// Audio thread only: send note-offs for all active notes on the next block.
    pending_all_notes_off: bool,
    /// Shared handle to the persisted patch (saved/restored by nih-plug).
    persist: PersistedPatch,
    /// Lock-free routing of the fixed DAW macro pool parameters to the current macro atomics.
    macro_router: Arc<MacroPoolRouter>,
    /// Lock-free log of every hosted-plugin parameter edit (learn mode).
    hosted_edit_log: Arc<HostedEditLog>,
}

impl PluginSlot {
    /// Creates a slot with the default `Entrée → Sortie` graph; plugins and mixers are added to
    /// the graph through the `request_*` methods of [`SlotShared`].
    pub fn new(host_params: Arc<HostParamState>, on_hosted_edit: HostEditCallback) -> Self {
        crate::scanner::register_builtin_wavetable_dir();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(SlotShared {
            staging: AtomicPtr::new(null_mut()),
            active: AtomicPtr::new(null_mut()),
            retired: AtomicPtr::new(null_mut()),
            pause_requested: AtomicBool::new(false),
            audio_paused: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            pause_guard: Mutex::new(()),
            latency_samples: AtomicU32::new(0),
            faulted_nodes: ArrayQueue::new(16),
            midi_panic_requested: AtomicBool::new(false),
            midi_cc: Arc::new(MidiCcState::new()),
            aftertouch: Arc::new(AftertouchState::new()),
            command_tx: Mutex::new(tx),
            status: Mutex::new(SlotStatus::default()),
            status_revision: AtomicU64::new(0),
            macro_pool_sync: AtomicU32::new(0),
        });
        let persist = PersistedPatch::new(
            Arc::clone(&shared),
            Arc::clone(&host_params),
            GraphPlan::default_patch().to_saved_patch(),
        );
        let loader_shared = Arc::clone(&shared);
        let loader_persist = persist.clone();
        let macro_router = Arc::new(MacroPoolRouter::new());
        let loader_router = Arc::clone(&macro_router);
        let hosted_edit_log = Arc::new(HostedEditLog::new());
        let loader_edit_log = Arc::clone(&hosted_edit_log);
        // Spawning only starts the (empty) loader loop; no plugin is loaded here and this is
        // never called on the audio thread.
        let loader = std::thread::Builder::new()
            .name("together-plugin-loader".to_string())
            .spawn(move || {
                host_core::install_editor_host_thread();
                Loader::new(
                    loader_shared,
                    rx,
                    host_params,
                    on_hosted_edit,
                    loader_persist,
                    loader_router,
                    loader_edit_log,
                )
                .run();
                host_core::uninstall_editor_host_thread();
            })
            .ok();
        Self {
            shared,
            fade: WetFade::new(),
            pending_swap: false,
            pause_fading: false,
            loader,
            dry_scratch: [Vec::new(), Vec::new()],
            sidechain_scratch: [Vec::new(), Vec::new()],
            midi_in_buf: Vec::new(),
            midi_out_buf: Vec::new(),
            pending_all_notes_off: false,
            persist,
            macro_router,
            hosted_edit_log,
        }
    }

    pub fn shared(&self) -> &Arc<SlotShared> {
        &self.shared
    }

    /// Shared routing table between the fixed DAW macro pool parameters and the current macro
    /// value atomics.
    pub fn macro_router(&self) -> Arc<MacroPoolRouter> {
        Arc::clone(&self.macro_router)
    }

    /// Lock-free log of every parameter edit made from hosted plugins' interfaces (consumed by
    /// the UI thread for macro learn mode).
    pub fn hosted_edit_log(&self) -> Arc<HostedEditLog> {
        Arc::clone(&self.hosted_edit_log)
    }

    /// Shared handle to the persisted patch used by `TogetherParams` (`#[persist = "graph"]`).
    pub fn persisted_patch(&self) -> PersistedPatch {
        self.persist.clone()
    }

    /// Total latency (samples) of the currently published graph (audio thread, lock-free).
    pub fn latency_samples(&self) -> u32 {
        self.shared.latency_samples.load(Ordering::Acquire)
    }

    /// Clears the MIDI input list for the next block (host wrapper, audio thread). Also drops
    /// the previous block's MIDI output so a zero-sample block never resends stale events.
    pub fn clear_midi_input(&mut self) {
        self.midi_in_buf.clear();
        self.midi_out_buf.clear();
    }

    /// Adds one MIDI event to the next block; events past the preallocated capacity are dropped.
    pub fn push_midi_input(&mut self, event: MidiEvent) {
        host_core::midi::push_midi_event_bounded(
            &mut self.midi_in_buf,
            event,
            MIDI_BLOCK_CAPACITY,
        );
    }

    /// MIDI events produced by the graph during the last processed block.
    pub fn midi_output(&self) -> &[MidiEvent] {
        self.midi_out_buf.as_slice()
    }

    /// Requests `NoteOff` events for every note currently held by hosted plugins (playback stop).
    pub fn request_all_notes_off(&mut self) {
        self.pending_all_notes_off = true;
    }

    /// Called from the host plugin's `initialize()` (non-audio thread) with the DAW sample rate
    /// and maximum block size. The loader builds or rebuilds the graph accordingly.
    pub fn activate(&mut self, sample_rate: f64, max_block_size: usize) {
        self.fade.set_sample_rate(sample_rate);
        self.fade.reset();
        self.pending_swap = false;
        let scratch_len = max_block_size.clamp(1, MAX_BLOCK_SIZE_LIMIT);
        for channel in &mut self.dry_scratch {
            channel.clear();
            channel.resize(scratch_len, 0.0);
        }
        for channel in &mut self.sidechain_scratch {
            channel.clear();
            channel.resize(scratch_len, 0.0);
        }
        self.midi_in_buf = Vec::with_capacity(MIDI_BLOCK_CAPACITY);
        self.midi_out_buf = Vec::with_capacity(MIDI_BLOCK_CAPACITY);
        self.pending_all_notes_off = false;
        self.shared
            .midi_panic_requested
            .store(false, Ordering::Release);
        self.shared.processing.store(true, Ordering::Release);
        self.shared.send(LoaderCommand::Activate {
            sample_rate,
            max_block_size,
        });
    }

    /// Called from the host plugin's `deactivate()` (non-audio thread) or from `Drop`.
    pub fn deactivate(&mut self) {
        // Wait for any loader state-capture pause window to finish before touching the hosted
        // plugin cores from this thread (see `SlotShared::with_audio_paused`). The audio thread
        // never takes this lock.
        let _pause = self
            .shared
            .pause_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.shared.processing.store(false, Ordering::Release);
        let active = self.shared.active.swap(null_mut(), Ordering::AcqRel);
        if !active.is_null() {
            // SAFETY: the host wrapper guarantees `deactivate()`/`Drop` never overlaps with
            // `process()` (both take the host plugin lock), so the audio thread is not using the
            // pointer. `active` was exclusively owned by the audio slot and is removed once here.
            let mut compiled = unsafe { Box::from_raw(active) };
            // Release any note still held by a hosted instrument before unloading it.
            compiled.all_notes_off();
            self.shared.send(LoaderCommand::Recycle(compiled));
        }
        self.shared.send(LoaderCommand::Deactivate);
        self.pending_swap = false;
        self.pause_fading = false;
        self.pending_all_notes_off = false;
        self.shared
            .midi_panic_requested
            .store(false, Ordering::Release);
        self.midi_in_buf.clear();
        self.midi_out_buf.clear();
        for channel in &mut self.sidechain_scratch {
            channel.fill(0.0);
        }
        self.fade.reset();
    }

    /// Processes one host block through the compiled graph.
    ///
    /// `channels` holds the DAW output channels, which already contain the dry input on entry
    /// (nih-plug copies the input into the output buffer before calling `Plugin::process`).
    ///
    /// Audio-thread rules: no allocation, no blocking lock, no I/O, no logging, no `unwrap()`.
    /// The only synchronization is atomic loads/swaps on the slot pointers.
    #[cfg(test)]
    pub fn process_block(
        &mut self,
        channels: &mut [&mut [f32]],
        num_samples: usize,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
    ) {
        self.process_block_with_macros(channels, num_samples, host_values, &[]);
    }

    /// Processes one host block with the DAW auxiliary sidechain input channels (up to 2
    /// channels; missing channels are treated as silence) feeding the Input node's sidechain
    /// output port.
    #[cfg(test)]
    pub fn process_block_with_sidechain(
        &mut self,
        channels: &mut [&mut [f32]],
        sidechain: &[&[f32]],
        num_samples: usize,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
    ) {
        self.process_block_with_macros_and_sidechain(
            channels,
            sidechain,
            num_samples,
            host_values,
            &[],
            TransportState::default(),
        );
    }

    /// Processes one host block with the DAW sidechain inputs and transport state (tempo, time
    /// signature, position, play/record flags) forwarded to built-in modules and hosted plugins.
    pub fn process_block_with_transport_and_sidechain(
        &mut self,
        channels: &mut [&mut [f32]],
        sidechain: &[&[f32]],
        num_samples: usize,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
        transport: TransportState,
    ) {
        self.process_block_with_macros_and_sidechain(
            channels,
            sidechain,
            num_samples,
            host_values,
            &[],
            transport,
        );
    }

    /// Processes one host block with the DAW-automated macro pool values (first
    /// [`MACRO_POOL_COUNT`] macros). Values are copied into the shared macro atomics before the
    /// graph runs; macros outside the pool already live in their atomics (set by the UI).
    #[cfg(test)]
    pub fn process_block_with_macros(
        &mut self,
        channels: &mut [&mut [f32]],
        num_samples: usize,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
        macro_pool_values: &[f32],
    ) {
        self.process_block_with_macros_and_sidechain(
            channels,
            &[],
            num_samples,
            host_values,
            macro_pool_values,
            TransportState::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn process_block_with_macros_and_sidechain(
        &mut self,
        channels: &mut [&mut [f32]],
        sidechain: &[&[f32]],
        num_samples: usize,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
        macro_pool_values: &[f32],
        transport: TransportState,
    ) {
        self.midi_out_buf.clear();
        let Self {
            shared,
            fade,
            pending_swap,
            pause_fading,
            dry_scratch,
            sidechain_scratch,
            midi_in_buf,
            midi_out_buf,
            pending_all_notes_off,
            ..
        } = self;

        // Loader state capture: fade the wet output to the dry input before acknowledging so
        // pausing never clicks, then stop touching hosted plugins. No allocation, lock or log.
        let pause_requested = shared.pause_requested.load(Ordering::Acquire);
        if pause_requested {
            *pause_fading = true;
            fade.target = 0.0;
        } else {
            if *pause_fading {
                *pause_fading = false;
                if !*pending_swap {
                    fade.target = 1.0;
                }
            }
            shared.audio_paused.store(false, Ordering::Release);
        }

        if num_samples == 0 || channels.is_empty() {
            // No audio/plugin work happens in this block. Acknowledge a pending state-capture
            // pause immediately so a host sending zero-sample blocks while stopped cannot make
            // project save/preset export time out.
            if shared.pause_requested.load(Ordering::Acquire) {
                shared.audio_paused.store(true, Ordering::Release);
            }
            return;
        }

        // Track incoming DAW MIDI control changes and aftertouch lock-free for the matrix MIDI
        // sources and the footer readouts. No allocation, lock or log on the audio thread.
        for &event in midi_in_buf.iter() {
            match event {
                MidiEvent::ControlChange {
                    channel,
                    controller,
                    value,
                    ..
                } => shared.midi_cc.store_event(channel, controller, value),
                MidiEvent::ChannelPressure {
                    channel, pressure, ..
                } => shared.aftertouch.store_channel_pressure(channel, pressure),
                MidiEvent::PolyPressure {
                    channel,
                    key,
                    pressure,
                    ..
                } => shared
                    .aftertouch
                    .store_poly_pressure(channel, key, pressure),
                _ => {}
            }
        }

        let has_staging = !shared.staging.load(Ordering::Acquire).is_null();
        let active_ptr = shared.active.load(Ordering::Acquire);
        if has_staging {
            if active_ptr.is_null() {
                // Nothing playing yet: install the staged graph and fade it in from dry.
                if shared.try_install() {
                    fade.reset();
                    *pending_swap = false;
                }
            } else if *pending_swap && fade.gain <= 0.0 {
                // Fade-out finished: release every note still held by the old graph, then swap
                // it for the new one; the old graph goes to `retired`.
                // SAFETY: `active_ptr` is the currently installed graph owned by this audio thread.
                unsafe {
                    (&mut *active_ptr).release_notes_for_graph_replace();
                }
                if shared.try_install() {
                    fade.reset();
                    *pending_swap = false;
                }
            } else if !*pending_swap {
                // A new graph is waiting: fade the current one out before swapping.
                *pending_swap = true;
                fade.target = 0.0;
            }
        } else if *pending_swap && fade.gain <= 0.0 {
            // The staged graph vanished (e.g. the host was deactivated); keep the current one.
            *pending_swap = false;
            fade.target = 1.0;
        }

        let active_ptr = shared.active.load(Ordering::Acquire);
        if active_ptr.is_null() {
            // Dry pass-through: the buffer is left untouched. Consume any pending panic request
            // so it cannot fire unexpectedly against a graph installed later.
            *pending_all_notes_off = false;
            shared.midi_panic_requested.store(false, Ordering::Release);
            if shared.pause_requested.load(Ordering::Acquire) {
                shared.audio_paused.store(true, Ordering::Release);
            }
            return;
        }
        if fade.gain <= 0.0 && fade.target <= 0.0 {
            // Waiting for the retired slot or state-capture pause; dry output meanwhile.
            if shared.pause_requested.load(Ordering::Acquire) {
                shared.audio_paused.store(true, Ordering::Release);
            }
            return;
        }

        // Copy the dry DAW input into the preallocated scratch before the graph overwrites the
        // output buffers (the graph Input node reads `dry_scratch` followed by the sidechain
        // input channels).
        let main_channels = channels.len().min(dry_scratch.len());
        for channel_index in 0..main_channels {
            let Some(source) = channels[channel_index].get(..num_samples) else {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                return;
            };
            let Some(target) = dry_scratch[channel_index].get_mut(..num_samples) else {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                return;
            };
            target.copy_from_slice(source);
        }
        for (channel_index, scratch) in sidechain_scratch.iter_mut().enumerate() {
            let Some(target) = scratch.get_mut(..num_samples) else {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                return;
            };
            match sidechain
                .get(channel_index)
                .and_then(|source| source.get(..num_samples))
            {
                Some(source) => target.copy_from_slice(source),
                None => target.fill(0.0),
            }
        }
        let dry: [&[f32]; 4] = [
            &dry_scratch[0][..num_samples],
            &dry_scratch[1][..num_samples],
            &sidechain_scratch[0][..num_samples],
            &sidechain_scratch[1][..num_samples],
        ];

        // SAFETY: `active_ptr` comes from `SlotShared::try_install()` executed by this audio
        // thread; it stays installed until this thread replaces it in the block above, and the
        // loader only ever touches the graph after it was moved to `retired`. No other thread
        // dereferences `active_ptr` while processing runs.
        let compiled = unsafe { &mut *active_ptr };
        let midi_panic = shared.midi_panic_requested.swap(false, Ordering::AcqRel);
        if *pending_all_notes_off || midi_panic {
            *pending_all_notes_off = false;
            compiled.all_notes_off();
        }
        let processed = compiled.process_with_transport_and_macro_pool(
            &dry,
            channels,
            midi_in_buf.as_slice(),
            midi_out_buf,
            num_samples,
            host_values,
            macro_pool_values,
            transport,
        );
        while let Some(node_id) = compiled.take_faulted_node() {
            if shared.faulted_nodes.push(node_id).is_err() {
                // Queue full: drop the oldest notice so the latest fault still reaches the UI.
                let _ = shared.faulted_nodes.pop();
                let _ = shared.faulted_nodes.push(node_id);
            }
        }

        if processed {
            // The graph's Output node already writes sanitized samples to every DAW output
            // channel. In steady state (fade fully open) leave the buffers untouched instead of
            // touching up to 64 channels with a unity-gain multiply every block.
            let fully_wet = fade.gain >= 1.0 && fade.target >= 1.0;
            if !fully_wet {
                // Main DAW output: crossfade from the dry input to the graph output (5 ms ramp).
                for channel_index in 0..main_channels {
                    let Some(out) = channels[channel_index].get_mut(..num_samples) else {
                        continue;
                    };
                    let dry_channel = &dry_scratch[channel_index][..num_samples];
                    for (sample_index, (out_sample, &dry_sample)) in
                        out.iter_mut().zip(dry_channel.iter()).enumerate()
                    {
                        let gain = fade.gain_at(sample_index);
                        let wet_sample = *out_sample;
                        let mixed = dry_sample + (wet_sample - dry_sample) * gain;
                        *out_sample = if mixed.is_finite()
                            && (mixed == 0.0 || mixed.abs() >= f32::MIN_POSITIVE)
                        {
                            mixed
                        } else {
                            0.0
                        };
                    }
                }
                // Additional stereo outputs to the DAW: no dry signal, only fade the graph output
                // in from silence so graph swaps do not click.
                for channel in channels.iter_mut().skip(main_channels) {
                    let Some(out) = channel.get_mut(..num_samples) else {
                        continue;
                    };
                    for (sample_index, out_sample) in out.iter_mut().enumerate() {
                        let gain = fade.gain_at(sample_index);
                        let mixed = *out_sample * gain;
                        *out_sample = if mixed.is_finite()
                            && (mixed == 0.0 || mixed.abs() >= f32::MIN_POSITIVE)
                        {
                            mixed
                        } else {
                            0.0
                        };
                    }
                }
            }
        } else {
            // The graph could not process (too large or plugin failure): restore dry output on
            // the main channels and silence the extra DAW outputs.
            for channel_index in 0..main_channels {
                if let Some(out) = channels[channel_index].get_mut(..num_samples) {
                    out.copy_from_slice(&dry_scratch[channel_index][..num_samples]);
                }
            }
            for channel in channels.iter_mut().skip(main_channels) {
                if let Some(out) = channel.get_mut(..num_samples) {
                    out.fill(0.0);
                }
            }
        }
        // Advance the ramp even if the graph returned an error so the state machine (fade-out
        // then swap) still makes progress.
        fade.advance(num_samples);
        if *pause_fading && fade.gain <= 0.0 && shared.pause_requested.load(Ordering::Acquire) {
            shared.audio_paused.store(true, Ordering::Release);
        }
    }
}

impl Drop for PluginSlot {
    fn drop(&mut self) {
        self.deactivate();
        self.shared.send(LoaderCommand::Shutdown);
        if let Some(loader) = self.loader.take() {
            let _ = loader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::{SavedNodeKind, SavedPatch};
    use nih_plug::params::persist::PersistentField;
    use std::path::Path;
    use std::time::Instant;

    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            if condition() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn noop_edit() -> HostEditCallback {
        Arc::new(|_, _| {})
    }

    fn bundled_path(name: &str) -> Option<PathBuf> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("bundled")
            .join(name);
        if path.exists() {
            Some(path)
        } else {
            eprintln!("skipping test: '{}' not built", path.display());
            None
        }
    }

    fn host_values_from(state: &HostParamState) -> [f32; EXPOSED_PARAMETER_COUNT] {
        std::array::from_fn(|index| state.value(index))
    }

    fn make_block(num_samples: usize, value: f32) -> Vec<f32> {
        vec![value; num_samples]
    }

    /// Processes one silent block carrying one NoteOn per given MIDI channel and returns the
    /// channels of the events that reached the DAW output.
    fn process_midi_channels(
        slot: &mut PluginSlot,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
        channels: &[u8],
    ) -> Vec<u8> {
        let mut left = vec![0.0f32; 64];
        let mut right = vec![0.0f32; 64];
        let mut buffer: [&mut [f32]; 2] = [&mut left, &mut right];
        slot.clear_midi_input();
        for (index, &channel) in channels.iter().enumerate() {
            slot.push_midi_input(MidiEvent::NoteOn {
                offset: index as u32,
                channel,
                key: 60 + index as u8,
                velocity: 0.8,
                note_id: None,
            });
        }
        let slice: &mut [&mut [f32]] = &mut buffer;
        assert_no_alloc::assert_no_alloc(|| {
            slot.process_block(slice, 64, host_values);
        });
        slot.midi_output().iter().map(MidiEvent::channel).collect()
    }

    /// Processes one block and returns the peak absolute value of the left channel.
    fn process_peak(
        slot: &mut PluginSlot,
        num_samples: usize,
        amplitude: f32,
        host_values: &[f32; EXPOSED_PARAMETER_COUNT],
    ) -> f32 {
        let mut left = make_block(num_samples, amplitude);
        let mut right = make_block(num_samples, amplitude);
        let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
        let channels_slice: &mut [&mut [f32]] = &mut channels;
        assert_no_alloc::assert_no_alloc(|| {
            slot.process_block(channels_slice, num_samples, host_values)
        });
        assert!(left.iter().all(|sample| sample.is_finite()));
        assert!(right.iter().all(|sample| sample.is_finite()));
        left.iter().fold(0.0f32, |max, value| max.max(value.abs()))
    }

    fn wait_graph(
        slot: &PluginSlot,
        description: &str,
        mut condition: impl FnMut(&GraphInfo) -> bool,
    ) -> GraphInfo {
        let mut found = None;
        assert!(
            wait_until(
                || {
                    let status = slot.shared().status();
                    if let Some(graph) = &status.graph {
                        if !status.loading && condition(graph) {
                            found = Some(graph.clone());
                            return true;
                        }
                    }
                    false
                },
                Duration::from_secs(20)
            ),
            "graph condition not reached: {description}; last status: {:?}",
            slot.shared().status()
        );
        found.expect("graph snapshot")
    }

    fn node_id_by_format(graph: &GraphInfo, format: &str) -> NodeId {
        graph
            .nodes
            .iter()
            .find(|node| node.plugin_format.as_deref() == Some(format))
            .map(|node| node.id)
            .unwrap_or_else(|| panic!("no {format} node in {:?}", graph.nodes))
    }

    fn mixer_id(graph: &GraphInfo) -> NodeId {
        graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer)
            .map(|node| node.id)
            .expect("mixer node")
    }

    fn param_index_titled(graph: &GraphInfo, node_id: NodeId, title: &str) -> usize {
        let name = graph
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .map(|node| node.name.clone())
            .expect("node");
        graph
            .params
            .iter()
            .find(|param| param.node_id == Some(node_id) && param.title == title)
            .map(|param| param.index)
            .unwrap_or_else(|| panic!("no {title} parameter for node {name}"))
    }

    fn param_index(graph: &GraphInfo, node_id: NodeId) -> usize {
        param_index_titled(graph, node_id, "Gain")
    }

    fn estimate_frequency(samples: &[f32], sample_rate: f64) -> f64 {
        let mut crossings = Vec::new();
        for index in 1..samples.len() {
            let previous = samples[index - 1];
            let current = samples[index];
            if previous <= 0.0 && current > 0.0 {
                let fraction = (-previous as f64) / (current - previous) as f64;
                crossings.push(index as f64 - 1.0 + fraction);
            }
        }
        assert!(
            crossings.len() >= 4,
            "not enough zero crossings ({} found)",
            crossings.len()
        );
        let first = crossings[0];
        let last = *crossings.last().unwrap();
        (crossings.len() - 1) as f64 * sample_rate / (last - first)
    }

    #[test]
    fn host_param_state_clamps_and_snapshots() {
        let state = HostParamState::new();
        state.store(0, 0.25, false);
        state.store(1, 2.0, true);
        state.store(2, f32::NAN, true);
        assert!((state.value(0) - 0.25).abs() < 1e-6);
        assert!(!state.is_touched(0));
        assert_eq!(state.value(1), 1.0);
        assert!(state.is_touched(1));
        assert_eq!(state.value(2), 0.0);
        let snapshot = state.snapshot();
        assert!((snapshot.value(0) - 0.25).abs() < 1e-6);
        assert_eq!(snapshot.value(1), 1.0);
        assert!(!snapshot.is_touched(0));
        assert!(snapshot.is_touched(1));
    }

    #[test]
    fn default_graph_is_a_pass_through_without_allocation() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        assert_eq!(graph.connections.len(), 1);
        assert_eq!(graph.connections[0].from.node, INPUT_NODE_ID);
        assert_eq!(graph.connections[0].to.node, OUTPUT_NODE_ID);
        assert_eq!(graph.connections[0].kind, PortType::Audio);

        let host_values = host_values_from(&host_params);
        let input = make_block(64, 0.25);
        let mut left = input.clone();
        let mut right = make_block(64, -0.5);
        let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
        let channels_slice: &mut [&mut [f32]] = &mut channels;
        assert_no_alloc::assert_no_alloc(|| {
            slot.process_block(channels_slice, 64, &host_values)
        });
        assert!(left.iter().all(|&sample| (sample - 0.25).abs() < 1e-6));
        assert!(right.iter().all(|&sample| (sample + 0.5).abs() < 1e-6));

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn move_add_and_history_undo_redo_work_without_rebuilding_for_moves() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let generation = graph.generation;
        assert!(!slot.shared().status().can_undo);
        assert!(!slot.shared().status().can_redo);

        // Adding a mixer at an explicit canvas position records an undo step.
        slot.shared().request_add_mixer_at(2, Some((220.0, 180.0)));
        let graph = wait_graph(&slot, "mixer added", |graph| graph.nodes.len() == 3);
        let mixer = mixer_id(&graph);
        let mixer_node = graph
            .nodes
            .iter()
            .find(|node| node.id == mixer)
            .expect("mixer status");
        assert_eq!(mixer_node.position, (220.0, 180.0));
        let after_add = graph.generation;
        assert!(after_add > generation);
        assert!(slot.shared().status().can_undo);

        // Moving a node updates the snapshot and the history without rebuilding the graph.
        slot.shared().request_move_node(mixer, (300.0, 360.0));
        let graph = wait_graph(&slot, "mixer moved", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == mixer)
                .is_some_and(|node| node.position == (300.0, 360.0))
        });
        assert_eq!(graph.generation, after_add);

        // Undo move: position returns, no rebuild.
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "move undone", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == mixer)
                .is_some_and(|node| node.position == (220.0, 180.0))
        });
        assert_eq!(graph.generation, after_add);
        assert!(slot.shared().status().can_redo);

        // Undo add: mixer disappears and the graph is rebuilt.
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "add undone", |graph| graph.nodes.len() == 2);
        assert!(graph.generation > after_add);
        assert!(slot.shared().status().can_redo);

        // Redo add then redo move.
        slot.shared().request_redo();
        let graph = wait_graph(&slot, "add redone", |graph| graph.nodes.len() == 3);
        let mixer = mixer_id(&graph);
        let after_redo = graph.generation;
        slot.shared().request_redo();
        let graph = wait_graph(&slot, "move redone", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == mixer)
                .is_some_and(|node| node.position == (300.0, 360.0))
        });
        assert_eq!(graph.generation, after_redo);
        assert!(!slot.shared().status().can_redo);

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn history_covers_connect_disconnect_remove_and_ignores_failed_cycle() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        assert_eq!(graph.connections.len(), 1);

        // Connect Input MIDI output -> Output MIDI input, then disconnect, then undo both.
        let midi_from = PortRef {
            node: INPUT_NODE_ID,
            port: 0,
        };
        let midi_to = PortRef {
            node: OUTPUT_NODE_ID,
            port: 0,
        };
        slot.shared().request_connect(midi_from, midi_to, PortType::Midi);
        let graph = wait_graph(&slot, "MIDI connection added", |graph| {
            graph.connections.len() == 2
        });
        assert!(graph
            .connections
            .iter()
            .any(|connection| connection.kind == PortType::Midi));
        slot.shared().request_disconnect(midi_from, midi_to, PortType::Midi);
        let graph = wait_graph(&slot, "MIDI connection removed", |graph| {
            graph.connections.len() == 1
        });
        assert_eq!(graph.connections[0].kind, PortType::Audio);
        slot.shared().request_undo();
        wait_graph(&slot, "disconnect undone", |graph| graph.connections.len() == 2);
        slot.shared().request_undo();
        wait_graph(&slot, "connect undone", |graph| graph.connections.len() == 1);
        slot.shared().request_redo();
        wait_graph(&slot, "connect redone", |graph| graph.connections.len() == 2);

        // Two mixers: a connection creating a cycle must be refused and must not add an undo step.
        slot.shared().request_add_mixer_at(2, Some((500.0, 60.0)));
        let graph = wait_graph(&slot, "mixer A", |graph| {
            graph.nodes.iter().filter(|n| n.kind == NodeKind::Mixer).count() == 1
        });
        let mixer_a = mixer_id(&graph);
        slot.shared().request_add_mixer_at(2, Some((500.0, 380.0)));
        let graph = wait_graph(&slot, "mixer B", |graph| {
            graph.nodes.iter().filter(|n| n.kind == NodeKind::Mixer).count() == 2
        });
        let mixer_b = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer && node.id != mixer_a)
            .map(|node| node.id)
            .expect("mixer B id");
        let a_out = PortRef {
            node: mixer_a,
            port: 0,
        };
        let b_in = PortRef {
            node: mixer_b,
            port: 0,
        };
        let b_out = PortRef {
            node: mixer_b,
            port: 0,
        };
        let a_in = PortRef {
            node: mixer_a,
            port: 0,
        };
        slot.shared().request_connect(a_out, b_in, PortType::Audio);
        wait_graph(&slot, "A -> B connected", |graph| {
            graph
                .connections
                .iter()
                .any(|connection| connection.from.node == mixer_a && connection.to.node == mixer_b)
        });
        let before_cycle = slot.shared().status();
        slot.shared().request_connect(b_out, a_in, PortType::Audio);
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("cycle")),
                Duration::from_secs(5)
            ),
            "cycle error not reported"
        );
        let after_cycle = slot.shared().status();
        assert_eq!(after_cycle.graph.as_ref().map(|g| g.connections.len()), before_cycle.graph.as_ref().map(|g| g.connections.len()));

        // Undo now removes the successful A -> B connection (the refused cycle was not recorded).
        slot.shared().request_undo();
        wait_graph(&slot, "A -> B undone", |graph| {
            !graph
                .connections
                .iter()
                .any(|connection| connection.from.node == mixer_a && connection.to.node == mixer_b)
        });

        // Remove mixer B, then undo the removal: the mixer and its positions come back.
        slot.shared().request_remove_node(mixer_b);
        wait_graph(&slot, "mixer B removed", |graph| {
            !graph.nodes.iter().any(|node| node.id == mixer_b)
        });
        slot.shared().request_undo();
        wait_graph(&slot, "mixer B restored", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.id == mixer_b && node.position == (500.0, 380.0))
        });

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn sidechain_input_routes_daw_aux_channels_to_input_node_second_port() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let input_node = graph.nodes.iter().find(|node| node.id == INPUT_NODE_ID).unwrap();
        assert_eq!(input_node.audio_outputs, vec![2, 2]);
        assert_eq!(
            input_node.audio_output_names,
            vec!["Main".to_string(), "Sidechain".to_string()]
        );
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 1,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "sidechain input connected", |graph| {
            graph.connections.iter().any(|connection| {
                connection.from.node == INPUT_NODE_ID
                    && connection.from.port == 1
                    && connection.to.node == OUTPUT_NODE_ID
            })
        });
        let host_values = host_values_from(&host_params);
        let mut output_sample = 0.0f32;
        for _ in 0..80 {
            let mut left = vec![0.25f32; 64];
            let mut right = vec![0.25f32; 64];
            let sidechain_left = vec![0.75f32; 64];
            let sidechain_right = vec![0.75f32; 64];
            let sidechain: [&[f32]; 2] = [&sidechain_left, &sidechain_right];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block_with_sidechain(
                    channels_slice,
                    &sidechain,
                    64,
                    &host_values,
                )
            });
            output_sample = left[0];
        }
        assert!(
            (output_sample - 0.75).abs() < 1e-5,
            "expected sidechain signal 0.75 on output, got {output_sample}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn output_ports_add_and_remove_daw_outputs_and_are_undoable_and_persisted() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let output_node = graph
            .nodes
            .iter()
            .find(|node| node.id == OUTPUT_NODE_ID)
            .expect("output node");
        assert_eq!(output_node.audio_inputs, vec![2]);
        assert_eq!(output_node.audio_input_names, vec!["Main".to_string()]);

        // Increase to 2 stereo outputs: the Output node exposes a second stereo input port.
        slot.shared().request_set_output_ports(OUTPUT_NODE_ID, 2);
        let graph = wait_graph(&slot, "two outputs", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == OUTPUT_NODE_ID)
                .is_some_and(|node| node.audio_inputs == vec![2, 2])
        });
        let output_node = graph
            .nodes
            .iter()
            .find(|node| node.id == OUTPUT_NODE_ID)
            .expect("output node");
        assert_eq!(
            output_node.audio_input_names,
            vec!["Main".to_string(), "Out 2".to_string()]
        );
        let saved = slot.persisted_patch().snapshot();
        let saved_output = saved
            .nodes
            .iter()
            .find(|node| node.kind == SavedNodeKind::Output)
            .and_then(|node| node.output)
            .expect("saved output ports");
        assert_eq!(saved_output.ports, 2);

        // Route the dry input to the second DAW stereo pair only: channels 1/2 stay silent.
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 1,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "input routed to second output", |graph| {
            graph.connections.len() == 1
                && graph.connections[0].to.node == OUTPUT_NODE_ID
                && graph.connections[0].to.port == 1
        });

        let host_values = host_values_from(&host_params);
        let process_four = |slot: &mut PluginSlot| -> (f32, f32, f32, f32) {
            let mut result = (0.0, 0.0, 0.0, 0.0);
            for _ in 0..20 {
                let mut ch0 = vec![0.25f32; 64];
                let mut ch1 = vec![-0.5f32; 64];
                let mut ch2 = vec![0.0f32; 64];
                let mut ch3 = vec![0.0f32; 64];
                {
                    let mut channels: [&mut [f32]; 4] =
                        [&mut ch0, &mut ch1, &mut ch2, &mut ch3];
                    let channels_slice: &mut [&mut [f32]] = &mut channels;
                    slot.process_block(channels_slice, 64, &host_values);
                }
                result = (ch0[0], ch1[0], ch2[0], ch3[0]);
            }
            result
        };
        let (out0, out1, out2, out3) = process_four(&mut slot);
        assert!(out0.abs() < 1e-5 && out1.abs() < 1e-5, "{out0} {out1}");
        assert!(
            (out2 - 0.25).abs() < 1e-5 && (out3 + 0.5).abs() < 1e-5,
            "second DAW pair should receive the dry input: {out2} {out3}"
        );

        // Removing the second output drops the cable targeting it and leaves that pair silent.
        slot.shared().request_set_output_ports(OUTPUT_NODE_ID, 1);
        let graph = wait_graph(&slot, "one output again", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == OUTPUT_NODE_ID)
                .is_some_and(|node| node.audio_inputs == vec![2])
                && graph.connections.is_empty()
        });
        assert!(graph.connections.is_empty());
        let (out0, out1, out2, out3) = process_four(&mut slot);
        assert!(out0.abs() < 1e-5 && out1.abs() < 1e-5);
        assert!(out2.abs() < 1e-5 && out3.abs() < 1e-5);

        // Undo restores both the port and the dropped connection.
        slot.shared().request_undo();
        let _ = wait_graph(&slot, "two outputs restored", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == OUTPUT_NODE_ID)
                .is_some_and(|node| node.audio_inputs == vec![2, 2])
                && graph.connections.len() == 1
                && graph.connections[0].to.port == 1
        });
        let (_, _, out2, out3) = process_four(&mut slot);
        assert!(
            (out2 - 0.25).abs() < 1e-5 && (out3 + 0.5).abs() < 1e-5,
            "undo should restore routing to the second output: {out2} {out3}"
        );

        // The limit is 32 stereo outputs; a 33rd request is rejected.
        slot.shared()
            .request_set_output_ports(OUTPUT_NODE_ID, MAX_OUTPUT_PORTS);
        let graph = wait_graph(&slot, "32 stereo outputs", |graph| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == OUTPUT_NODE_ID)
                .is_some_and(|node| node.audio_inputs.len() == MAX_OUTPUT_PORTS)
        });
        let output_node = graph
            .nodes
            .iter()
            .find(|node| node.id == OUTPUT_NODE_ID)
            .expect("output node");
        assert_eq!(output_node.audio_inputs.len(), MAX_OUTPUT_PORTS);
        assert_eq!(output_node.audio_input_names.len(), MAX_OUTPUT_PORTS);
        assert_eq!(output_node.audio_input_names[31], "Out 32");
        slot.shared()
            .request_set_output_ports(OUTPUT_NODE_ID, MAX_OUTPUT_PORTS + 1);
        assert!(wait_until(
            || slot.shared().status().error.is_some(),
            Duration::from_secs(5)
        ));
        let status = slot.shared().status();
        assert!(status
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Invalid number of audio outputs")));
        assert_eq!(
            status
                .graph
                .as_ref()
                .and_then(|graph| graph.nodes.iter().find(|node| node.id == OUTPUT_NODE_ID))
                .map(|node| node.audio_inputs.len()),
            Some(MAX_OUTPUT_PORTS)
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn connection_gain_updates_live_is_persisted_and_undoable() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let connection = graph.connections[0];
        let control = graph
            .connection_gains
            .get(&connection)
            .expect("default connection gain control")
            .clone();
        assert_eq!(control.get(), 1.0);
        let host_values = host_values_from(&host_params);
        for _ in 0..20 {
            let _ = process_peak(&mut slot, 64, 1.0, &host_values);
        }
        let peak = process_peak(&mut slot, 64, 1.0, &host_values);
        assert!((peak - 1.0).abs() < 1e-3, "default passage should be unity: {peak}");

        // The UI control updates the audio thread immediately (one-block ramp), without any
        // graph rebuild.
        control.set(0.5);
        let _ = process_peak(&mut slot, 64, 1.0, &host_values);
        let peak = process_peak(&mut slot, 64, 1.0, &host_values);
        assert!((peak - 0.5).abs() < 0.01, "expected 0.5 after live gain: {peak}");
        assert!(
            (slot.persisted_patch().snapshot().connections[0].gain - 1.0).abs() < 1e-6,
            "direct atomic edit is persisted once the loader command arrives"
        );

        // A loader command records the gain in the plan, persists it and updates the shared
        // control; undo restores the previous gain live.
        slot.shared().request_set_connection_gain(connection, 0.25);
        assert!(
            wait_until(
                || {
                    (control.get() - 0.25).abs() < 1e-5
                        && (slot.persisted_patch().snapshot().connections[0].gain - 0.25).abs()
                            < 1e-5
                },
                Duration::from_secs(5)
            ),
            "connection gain was not applied/persisted"
        );
        let _ = process_peak(&mut slot, 64, 1.0, &host_values);
        let peak = process_peak(&mut slot, 64, 1.0, &host_values);
        assert!((peak - 0.25).abs() < 0.01, "expected 0.25 after persisted gain: {peak}");
        assert!(slot.shared().status().can_undo);
        slot.shared().request_undo();
        assert!(
            wait_until(
                || {
                    (control.get() - 1.0).abs() < 1e-5 && slot.shared().status().can_redo
                },
                Duration::from_secs(5)
            ),
            "undo did not restore the previous connection gain"
        );
        let _ = process_peak(&mut slot, 64, 1.0, &host_values);
        let peak = process_peak(&mut slot, 64, 1.0, &host_values);
        assert!((peak - 1.0).abs() < 0.01, "expected unity after undo: {peak}");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn midi_channel_filter_updates_live_is_persisted_and_undoable() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let from = PortRef {
            node: INPUT_NODE_ID,
            port: 0,
        };
        let to = PortRef {
            node: OUTPUT_NODE_ID,
            port: 0,
        };
        slot.shared().request_connect(from, to, PortType::Midi);
        let graph = wait_graph(&slot, "MIDI cable added", |graph| graph.connections.len() == 2);
        let connection = Connection {
            kind: PortType::Midi,
            from,
            to,
        };
        let filter = graph
            .connection_midi_filters
            .get(&connection)
            .expect("MIDI channel filter control")
            .clone();
        assert_eq!(filter.get(), None);
        let host_values = host_values_from(&host_params);

        // Wait for the staged graph to be installed by the audio thread. Without a filter both
        // channels reach the Output node.
        let mut channels = Vec::new();
        for _ in 0..100 {
            channels = process_midi_channels(&mut slot, &host_values, &[0, 1]);
            if !channels.is_empty() {
                break;
            }
        }
        assert_eq!(channels, vec![0, 1]);

        // Direct atomic update (used by the UI) applies on the next block without recompilation.
        filter.set(Some(2));
        assert_eq!(process_midi_channels(&mut slot, &host_values, &[0, 1]), vec![1]);
        let saved = slot.persisted_patch().snapshot();
        let saved_midi = saved
            .connections
            .iter()
            .find(|entry| entry.kind == SavedPortType::Midi)
            .expect("saved MIDI connection");
        assert_eq!(saved_midi.midi_channel, None);

        // Loader command records the filter, persists it, and undo restores all channels live.
        slot.shared()
            .request_set_connection_midi_filter(connection, Some(1));
        assert!(
            wait_until(
                || {
                    let saved = slot.persisted_patch().snapshot();
                    let saved_channel = saved
                        .connections
                        .iter()
                        .find(|entry| entry.kind == SavedPortType::Midi)
                        .and_then(|entry| entry.midi_channel);
                    filter.get() == Some(1) && saved_channel == Some(1)
                },
                Duration::from_secs(5)
            ),
            "MIDI channel filter was not applied/persisted"
        );
        assert_eq!(process_midi_channels(&mut slot, &host_values, &[0, 1]), vec![0]);
        assert!(slot.shared().status().can_undo);
        slot.shared().request_undo();
        assert!(
            wait_until(
                || filter.get().is_none() && slot.shared().status().can_redo,
                Duration::from_secs(5)
            ),
            "undo did not restore the MIDI channel filter"
        );
        assert_eq!(process_midi_channels(&mut slot, &host_values, &[0, 1]), vec![0, 1]);
        slot.shared().request_redo();
        assert!(
            wait_until(
                || filter.get() == Some(1) && slot.shared().status().can_undo,
                Duration::from_secs(5)
            ),
            "redo did not restore the MIDI channel filter"
        );
        assert_eq!(process_midi_channels(&mut slot, &host_values, &[0, 1]), vec![0]);
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn graph_plan_round_trips_midi_channel_filter_and_sanitizes_invalid_values() {
        let mut plan = GraphPlan::default_patch();
        let audio_connection = plan.connections[0];
        let midi_connection = Connection {
            kind: PortType::Midi,
            from: PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            to: PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
        };
        plan.connections.push(midi_connection);
        plan.connection_midi_filters
            .insert(midi_connection, Some(3));
        let saved = plan.to_saved_patch();
        assert_eq!(saved.connections[0].midi_channel, None);
        let saved_midi = saved
            .connections
            .iter()
            .find(|connection| connection.kind == SavedPortType::Midi)
            .expect("saved MIDI connection");
        assert_eq!(saved_midi.midi_channel, Some(3));

        let (restored, _) = GraphPlan::from_saved_patch(&saved);
        assert_eq!(restored.connection_midi_channel(&audio_connection), None);
        assert_eq!(restored.connection_midi_channel(&midi_connection), Some(3));

        // Invalid channels are treated as "all channels".
        let mut invalid = saved.clone();
        invalid
            .connections
            .iter_mut()
            .find(|connection| connection.kind == SavedPortType::Midi)
            .unwrap()
            .midi_channel = Some(17);
        let (restored_invalid, _) = GraphPlan::from_saved_patch(&invalid);
        assert_eq!(restored_invalid.connection_midi_channel(&midi_connection), None);

        // Version 4 patches have no `midi_channel` field and load with all channels.
        let mut old = saved.clone();
        old.version = 4;
        old.connections
            .iter_mut()
            .find(|connection| connection.kind == SavedPortType::Midi)
            .unwrap()
            .midi_channel = None;
        let (restored_old, _) = GraphPlan::from_saved_patch(&old);
        assert_eq!(restored_old.connection_midi_channel(&midi_connection), None);
    }

    #[test]
    fn legacy_v6_lfo_waveforms_are_migrated_to_v7_indices() {
        let old_values = [0.0_f32, 0.25, 0.5, 0.75, 1.0];
        // Sine -> Sine, Triangle -> Triangle, Square -> Square (index 4), Saw -> Saw Up
        // (index 2), Random -> Sample & Hold (index 5), all over the new 7-entry enum.
        let expected = [0.0_f32, 1.0 / 6.0, 4.0 / 6.0, 2.0 / 6.0, 5.0 / 6.0];
        for (old, expected) in old_values.into_iter().zip(expected) {
            let mut saved = GraphPlan::default_patch().to_saved_patch();
            saved.version = 6;
            saved.connections.clear();
            let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
            params[0] = old;
            saved.nodes = vec![SavedNode {
                id: 10,
                kind: SavedNodeKind::Module,
                name: "LFO".to_string(),
                position: [320.0, 40.0],
                bypass: false,
                plugin: None,
                mixer: None,
                module: Some(SavedModule {
                    kind: "lfo".to_string(),
                    params,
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
            }];
            let (plan, _) = GraphPlan::from_saved_patch(&saved);
            let module = plan
                .nodes
                .iter()
                .find_map(|node| match &node.kind {
                    PlanKind::Module(module) => Some(module),
                    _ => None,
                })
                .expect("restored LFO module");
            assert_eq!(module.kind, ModuleKind::Lfo);
            assert!(
                (module.state.params[0] - expected).abs() < 1e-6,
                "old waveform {old} should migrate to {expected}, got {}",
                module.state.params[0]
            );
        }
        // Version 7 values are already in the new enum and must be kept as-is.
        let mut saved = GraphPlan::default_patch().to_saved_patch();
        saved.connections.clear();
        let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
        params[0] = 0.5; // Saw Down in version 7
        saved.nodes = vec![SavedNode {
            id: 10,
            kind: SavedNodeKind::Module,
            name: "LFO".to_string(),
            position: [320.0, 40.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "lfo".to_string(),
                params,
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
        }];
        let (plan, _) = GraphPlan::from_saved_patch(&saved);
        let module = plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored LFO module");
        assert!((module.state.params[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn legacy_lfo_divisions_are_rescaled_to_the_19_entry_enum() {
        for (version, old_max_index) in [(6u32, 7usize), (7, 12)] {
            for old_index in 0..=old_max_index {
                let mut saved = GraphPlan::default_patch().to_saved_patch();
                saved.version = version;
                saved.connections.clear();
                let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
                params[3] = old_index as f32 / old_max_index as f32;
                saved.nodes = vec![SavedNode {
                    id: 10,
                    kind: SavedNodeKind::Module,
                    name: "LFO".to_string(),
                    position: [320.0, 40.0],
                    bypass: false,
                    plugin: None,
                    mixer: None,
                    module: Some(SavedModule {
                        kind: "lfo".to_string(),
                        params,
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
                }];
                let (plan, _) = GraphPlan::from_saved_patch(&saved);
                let module = plan
                    .nodes
                    .iter()
                    .find_map(|node| match &node.kind {
                        PlanKind::Module(module) => Some(module),
                        _ => None,
                    })
                    .expect("restored LFO module");
                let expected = old_index as f32 / 18.0;
                assert!(
                    (module.state.params[3] - expected).abs() < 1e-5,
                    "v{version} division {old_index} should become {expected}, got {}",
                    module.state.params[3]
                );
            }
        }
    }

    #[test]
    fn legacy_filter_types_and_parameters_are_migrated_to_v9() {
        let expected_defaults = ModuleState::default_for(ModuleKind::Filter).params;
        for old_index in 0..=3usize {
            let mut saved = GraphPlan::default_patch().to_saved_patch();
            saved.version = 8;
            saved.connections.clear();
            let mut params = ModuleState::default_for(ModuleKind::Filter).params;
            params.truncate(4);
            params[0] = old_index as f32 / 3.0;
            saved.nodes = vec![SavedNode {
                id: 10,
                kind: SavedNodeKind::Module,
                name: "Filter".to_string(),
                position: [320.0, 40.0],
                bypass: false,
                plugin: None,
                mixer: None,
                module: Some(SavedModule {
                    kind: "filter".to_string(),
                    params,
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
            }];
            let (plan, _) = GraphPlan::from_saved_patch(&saved);
            let module = plan
                .nodes
                .iter()
                .find_map(|node| match &node.kind {
                    PlanKind::Module(module) => Some(module),
                    _ => None,
                })
                .expect("restored Filter module");
            let expected_type = old_index as f32 / 14.0;
            assert!(
                (module.state.params[0] - expected_type).abs() < 1e-5,
                "old filter type {old_index} should become {expected_type}, got {}",
                module.state.params[0]
            );
            assert_eq!(module.state.params.len(), expected_defaults.len());
            for index in 4..expected_defaults.len() {
                assert!(
                    (module.state.params[index] - expected_defaults[index]).abs() < 1e-6,
                    "new filter parameter {index} should default to {}",
                    expected_defaults[index]
                );
            }
        }
    }

    #[test]
    fn graph_plan_round_trips_connection_gain_and_separates_old_overlaps() {
        let mut plan = GraphPlan::default_patch();
        let connection = plan.connections[0];
        plan.connection_gains.insert(connection, 0.5);
        let saved = plan.to_saved_patch();
        assert_eq!(saved.connections[0].gain, 0.5);
        let (restored, _) = GraphPlan::from_saved_patch(&saved);
        assert!((restored.connection_gain(&connection) - 0.5).abs() < 1e-6);

        // A version 3 patch could contain overlapping nodes (old auto placement): they are
        // separated on load so the cards never cover each other.
        let mut old = saved.clone();
        old.version = 3;
        old.nodes.push(SavedNode {
            id: 3,
            kind: SavedNodeKind::Plugin,
            name: "Kontakt".to_string(),
            position: [110.0, 36.0],
            bypass: false,
            plugin: Some(SavedPluginNode {
                format: "VST3".to_string(),
                path: "C:\\Plugins\\Kontakt.vst3".to_string(),
                plugin_id: "kontakt".to_string(),
                state: None,
                audio_inputs: vec![2],
                audio_outputs: vec![2; 4],
                midi_inputs: 0,
                midi_outputs: 0,
            }),
            mixer: None,
            module: None,
            output: None,
        });
        let (separated, _) = GraphPlan::from_saved_patch(&old);
        let plugin = separated.node(3).expect("plugin node");
        assert_ne!(plugin.position, (110.0, 36.0));
        let (plugin_w, plugin_h) = plan_node_footprint(plugin);
        let plugin_rect = (
            plugin.position.0,
            plugin.position.1,
            plugin.position.0 + plugin_w,
            plugin.position.1 + plugin_h,
        );
        for other in separated.nodes.iter().filter(|node| node.id != 3) {
            let (w, h) = plan_node_footprint(other);
            let other_rect = (
                other.position.0,
                other.position.1,
                other.position.0 + w,
                other.position.1 + h,
            );
            assert!(
                !layout_rects_overlap(plugin_rect, other_rect),
                "{plugin_rect:?} overlaps {other_rect:?}"
            );
        }
    }

    #[test]
    fn added_node_is_moved_to_a_free_spot_when_its_placement_overlaps() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        // Explicit position overlapping the Input node card (110,36,356x106).
        slot.shared().request_add_mixer_at(2, Some((300.0, 100.0)));
        let graph = wait_graph(&slot, "mixer added", |graph| graph.nodes.len() == 3);
        let mixer = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer)
            .expect("mixer");
        assert_ne!(mixer.position, (300.0, 100.0));
        let mixer_rect = (
            mixer.position.0,
            mixer.position.1,
            mixer.position.0 + 32.0 + 2.0 * 58.0,
            mixer.position.1 + 298.0,
        );
        let input_rect = (110.0, 36.0, 110.0 + 356.0, 36.0 + 106.0);
        let output_rect = (110.0, 520.0, 110.0 + 244.0, 520.0 + 106.0);
        assert!(!layout_rects_overlap(mixer_rect, input_rect), "{mixer_rect:?}");
        assert!(!layout_rects_overlap(mixer_rect, output_rect), "{mixer_rect:?}");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn load_test_eight_nodes_varied_blocks_and_sample_rates() {
        let (Some(gain_vst3), Some(gain_clap)) =
            (bundled_path("gain.vst3"), bundled_path("gain.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        let max_block = 2048;
        slot.activate(44_100.0, max_block);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        for index in 0..8 {
            let path = if index % 2 == 0 {
                gain_vst3.clone()
            } else {
                gain_clap.clone()
            };
            slot.shared().request_add_plugin(path);
            let _ = wait_graph(&slot, "8-node load", |graph| {
                graph
                    .nodes
                    .iter()
                    .filter(|node| node.kind == NodeKind::Plugin)
                    .count()
                    == index + 1
            });
        }
        let graph = wait_graph(&slot, "8 plugins", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 8
        });
        let mut plugin_ids: Vec<NodeId> = graph
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Plugin)
            .map(|node| node.id)
            .collect();
        plugin_ids.sort_unstable();
        slot.shared().request_disconnect(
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
        let mut previous = INPUT_NODE_ID;
        for node in &plugin_ids {
            slot.shared().request_connect(
                PortRef {
                    node: previous,
                    port: 0,
                },
                PortRef {
                    node: *node,
                    port: 0,
                },
                PortType::Audio,
            );
            previous = *node;
        }
        let last_plugin = *plugin_ids.last().expect("plugin node");
        slot.shared().request_connect(
            PortRef {
                node: previous,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "8-plugin chain", |graph| {
            graph.connections.iter().any(|connection| {
                connection.from.node == last_plugin && connection.to.node == OUTPUT_NODE_ID
            })
        });

        let host_values = host_values_from(&host_params);
        let block_sizes = [32usize, 64, 128, 256, 512, 1024, 2048];
        let mut previous_generation = slot
            .shared()
            .status()
            .graph
            .map(|graph| graph.generation)
            .unwrap_or(0);
        for (rate_index, &sample_rate) in [44_100.0f64, 48_000.0, 96_000.0].iter().enumerate() {
            if rate_index > 0 {
                slot.activate(sample_rate, max_block);
                let generation = previous_generation;
                let rebuilt = wait_graph(&slot, "sample-rate rebuild", |graph| {
                    graph.generation > generation
                        && graph
                            .nodes
                            .iter()
                            .filter(|node| node.kind == NodeKind::Plugin)
                            .count()
                            == 8
                });
                assert_eq!(rebuilt.nodes.iter().filter(|n| n.kind == NodeKind::Plugin).count(), 8);
            }
            previous_generation = slot
                .shared()
                .status()
                .graph
                .map(|graph| graph.generation)
                .unwrap_or(0);
            for &block_size in &block_sizes {
                for _ in 0..2 {
                    let peak = process_peak(&mut slot, block_size, 0.25, &host_values);
                    assert!(peak.is_finite(), "non-finite output at {sample_rate} Hz, block {block_size}");
                }
            }
        }
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn real_series_chain_gain_vst3_to_gain_clap() {
        let (Some(vst3_path), Some(clap_path)) =
            (bundled_path("gain.vst3"), bundled_path("gain.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);

        slot.shared().request_add_plugin(vst3_path);
        slot.shared().request_add_plugin(clap_path);
        let graph = wait_graph(&slot, "two plugin nodes", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Plugin).count() == 2
        });
        let vst3_id = node_id_by_format(&graph, "VST3");
        let clap_id = node_id_by_format(&graph, "CLAP");
        for node in graph.nodes.iter().filter(|node| node.kind == NodeKind::Plugin) {
            assert_eq!(node.audio_output_names.len(), node.audio_outputs.len());
            assert_eq!(node.audio_input_names.len(), node.audio_inputs.len());
            assert!(
                node.audio_output_names.iter().any(|name| !name.is_empty()),
                "plugin bus names should be propagated to the UI: {:?}",
                node.audio_output_names
            );
        }

        // Rewire the default Input -> Output patch into Input -> VST3 -> CLAP -> Output.
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: vst3_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: vst3_id, port: 0 },
            PortRef { node: clap_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: clap_id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let graph = wait_graph(&slot, "series chain wired", |graph| {
            graph.connections.len() == 3
                && graph.connections.iter().any(|c| c.from.node == clap_id && c.to.node == OUTPUT_NODE_ID)
        });
        assert_eq!(node_id_by_format(&graph, "VST3"), vst3_id);
        assert_eq!(node_id_by_format(&graph, "CLAP"), clap_id);

        // P1 = Gain of gain.vst3 (+17.46 dB), P6 = Gain of gain.clap (-24.25 dB) because the five
        // eligible parameters of each gain plugin consume P1..P5 and P6..P10.
        let vst3_param = param_index(&graph, vst3_id);
        let clap_param = param_index(&graph, clap_id);
        assert_eq!(vst3_param, 0);
        assert_eq!(clap_param, 5);
        host_params.store(vst3_param, 0.75, true);
        host_params.store(clap_param, 0.25, true);
        let host_values = host_values_from(&host_params);

        // Fade (5 ms) + gain smoothing (50 ms): let 80 blocks of 64 samples (106 ms) settle.
        let mut peak = 0.0f32;
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected = 0.1f32 * 7.468619 * 0.061307;
        assert!(
            (peak - expected).abs() < 2e-3,
            "series chain should multiply by 7.468619 * 0.061307: got {peak}, expected {expected}"
        );

        // Removing the second plugin while playing is stable and keeps processing the first one
        // (its output no longer reaches the Output node, so the settled output becomes silent).
        slot.shared().request_remove_node(clap_id);
        let graph = wait_graph(&slot, "clap node removed", |graph| {
            graph.nodes.iter().all(|node| node.id != clap_id)
        });
        assert!(graph.nodes.iter().all(|node| node.id != clap_id));
        let mut finite = true;
        let mut last_peak = 0.0f32;
        for block in 0..80 {
            last_peak = process_peak(&mut slot, 64, 0.1, &host_values);
            finite &= last_peak.is_finite();
            if block == 79 && last_peak > 1e-6 {
                finite = false;
            }
        }
        assert!(finite, "output must stay finite and silent after disconnecting the chain: {last_peak}");

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn parallel_chain_two_plugins_into_mixer() {
        let (Some(vst3_path), Some(clap_path)) =
            (bundled_path("gain.vst3"), bundled_path("gain.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);

        slot.shared().request_add_plugin(vst3_path);
        slot.shared().request_add_plugin(clap_path);
        slot.shared().request_add_mixer(2);
        let graph = wait_graph(&slot, "two plugins and a mixer", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Plugin).count() == 2
                && graph.nodes.iter().any(|node| node.kind == NodeKind::Mixer)
        });
        let vst3_id = node_id_by_format(&graph, "VST3");
        let clap_id = node_id_by_format(&graph, "CLAP");
        let mixer = mixer_id(&graph);

        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        for (from, from_port, to, to_port) in [
            (INPUT_NODE_ID, 0usize, vst3_id, 0usize),
            (INPUT_NODE_ID, 0, clap_id, 0),
            (vst3_id, 0, mixer, 0),
            (clap_id, 0, mixer, 1),
            (mixer, 0, OUTPUT_NODE_ID, 0),
        ] {
            slot.shared().request_connect(
                PortRef { node: from, port: from_port },
                PortRef { node: to, port: to_port },
                PortType::Audio,
            );
        }
        let graph = wait_graph(&slot, "parallel chain wired", |graph| {
            graph.connections.len() == 5
                && graph
                    .connections
                    .iter()
                    .any(|c| c.from.node == mixer && c.to.node == OUTPUT_NODE_ID)
        });
        let mixer_control = graph
            .nodes
            .iter()
            .find(|node| node.id == mixer)
            .and_then(|node| node.mixer.clone())
            .expect("mixer control");

        let vst3_param = param_index(&graph, vst3_id);
        host_params.store(vst3_param, 0.75, true); // gain.vst3: x7.468619
        // gain.clap stays at its default (x1.0).
        let host_values = host_values_from(&host_params);

        for _ in 0..80 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let mut peak = process_peak(&mut slot, 64, 0.1, &host_values);
        let expected = 0.1f32 * (7.468619 + 1.0);
        assert!(
            (peak - expected).abs() < 2e-3,
            "parallel sum should be {expected}, got {peak}"
        );

        // Mute lane 1 directly on the shared control (no graph rebuild needed).
        mixer_control.set_lane(
            1,
            MixerLaneSettings {
                mute: true,
                ..Default::default()
            },
        );
        slot.shared().request_set_mixer_lane(
            mixer,
            1,
            MixerLaneSettings {
                mute: true,
                ..Default::default()
            },
        );
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        peak = process_peak(&mut slot, 64, 0.1, &host_values);
        let expected_vst3_only = 0.1f32 * 7.468619;
        assert!(
            (peak - expected_vst3_only).abs() < 2e-3,
            "muting lane 1 should leave only gain.vst3: got {peak}, expected {expected_vst3_only}"
        );

        // Solo lane 1 (clap, x1.0) silences the vst3 lane even when unmuted.
        mixer_control.set_lane(0, MixerLaneSettings::default());
        mixer_control.set_lane(
            1,
            MixerLaneSettings {
                solo: true,
                ..Default::default()
            },
        );
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        peak = process_peak(&mut slot, 64, 0.1, &host_values);
        assert!(
            (peak - 0.1).abs() < 2e-3,
            "soloing lane 1 should leave only gain.clap (x1.0): got {peak}"
        );

        // Lane gain 0.5 on the soloed lane halves the output.
        mixer_control.set_lane(
            1,
            MixerLaneSettings {
                gain: 0.5,
                solo: true,
                ..Default::default()
            },
        );
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        peak = process_peak(&mut slot, 64, 0.1, &host_values);
        assert!(
            (peak - 0.05).abs() < 2e-3,
            "lane gain 0.5 should halve the output: got {peak}, expected 0.05"
        );

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn cycle_is_refused_with_clear_message_and_graph_unchanged() {
        let (Some(vst3_path), Some(clap_path)) =
            (bundled_path("gain.vst3"), bundled_path("gain.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);

        slot.shared().request_add_plugin(vst3_path);
        slot.shared().request_add_plugin(clap_path);
        let graph = wait_graph(&slot, "two plugin nodes", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Plugin).count() == 2
        });
        let vst3_id = node_id_by_format(&graph, "VST3");
        let clap_id = node_id_by_format(&graph, "CLAP");

        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: vst3_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: vst3_id, port: 0 },
            PortRef { node: clap_id, port: 0 },
            PortType::Audio,
        );
        let graph = wait_graph(&slot, "two connections", |graph| graph.connections.len() == 3);
        let connections_before = graph.connections.len();

        // Closing the loop CLAP -> VST3 must be refused with a clear cycle message.
        slot.shared().request_connect(
            PortRef { node: clap_id, port: 0 },
            PortRef { node: vst3_id, port: 0 },
            PortType::Audio,
        );
        let mut error = None;
        assert!(
            wait_until(
                || {
                    let status = slot.shared().status();
                    if let Some(message) = status.error.clone() {
                        error = Some(message);
                        return true;
                    }
                    false
                },
                Duration::from_secs(20)
            ),
            "cycle error should be reported"
        );
        let message = error.expect("error message");
        assert!(message.contains("cycle"), "message should mention the cycle: {message}");
        assert!(
            message.contains("Connection refused"),
            "message should say the connection was refused: {message}"
        );
        let graph = slot
            .shared()
            .status()
            .graph
            .expect("graph still published");
        assert_eq!(
            graph.connections.len(),
            connections_before,
            "the refused connection must not be added"
        );

        // The old graph still processes normally (no crash after the refused edit).
        let host_values = host_values_from(&host_params);
        let peak = process_peak(&mut slot, 64, 0.1, &host_values);
        assert!(peak.is_finite());

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn invalid_plugin_path_reports_error_without_breaking_the_graph() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);

        slot.shared().request_add_plugin(PathBuf::from("not-a-plugin.txt"));
        assert!(
            wait_until(
                || slot.shared().status().error.is_some(),
                Duration::from_secs(5)
            ),
            "unsupported extension should be reported"
        );
        let status = slot.shared().status();
        assert!(status
            .error
            .as_ref()
            .unwrap()
            .contains("Unsupported format"));
        assert_eq!(status.graph.as_ref().unwrap().nodes.len(), graph.nodes.len());

        // A missing .clap file fails during loading and keeps the current graph.
        slot.shared()
            .request_add_plugin(PathBuf::from("does-not-exist.clap"));
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("Could not load")),
                Duration::from_secs(5)
            ),
            "missing plugin should be reported as a load error"
        );
        let status = slot.shared().status();
        assert_eq!(status.graph.as_ref().unwrap().nodes.len(), graph.nodes.len());
        assert!(!status.loading);

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn plugin_editor_opens_and_closes_when_node_is_removed_or_deactivated() {
        let Some(gui_path) = bundled_path("gain_gui_egui.clap") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        slot.shared().request_add_plugin(gui_path);
        let graph = wait_graph(&slot, "gui plugin added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Plugin && node.editor.is_some())
        });
        let node_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin)
            .map(|node| node.id)
            .unwrap();
        let editor = graph
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .and_then(|node| node.editor.clone())
            .expect("editor handle");
        editor.open().expect("open hosted editor");
        assert!(
            wait_until(|| editor.is_open(), Duration::from_secs(10)),
            "hosted editor window should open"
        );
        assert_eq!(slot.shared().current_editors().len(), 1);

        // Removing the node closes its floating window once the previous graph is retired.
        slot.shared().request_remove_node(node_id);
        let graph = wait_graph(&slot, "gui plugin removed", |graph| {
            graph.nodes.iter().all(|node| node.id != node_id)
        });
        assert_eq!(graph.nodes.len(), 2);
        assert!(
            wait_until(|| !editor.is_open(), Duration::from_secs(5)),
            "removing the plugin node should close its editor window"
        );

        // Re-add and verify the host-deactivate path closes the editor too.
        slot.shared().request_add_plugin(bundled_path("gain_gui_egui.clap").unwrap());
        let graph = wait_graph(&slot, "gui plugin re-added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Plugin && node.editor.is_some())
        });
        let editor = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin)
            .and_then(|node| node.editor.clone())
            .expect("editor handle");
        editor.open().expect("open hosted editor again");
        assert!(wait_until(|| editor.is_open(), Duration::from_secs(10)));
        slot.deactivate();
        assert!(
            wait_until(|| !editor.is_open(), Duration::from_secs(5)),
            "deactivating the slot should close the editor window"
        );
        drop(editor);
        drop(slot);
    }

    #[test]
    fn snapshot_captures_live_plugin_state_and_survives_graph_edits() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        slot.shared().request_add_plugin(gain_path.clone());
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_param = param_index(&graph, gain_id);
        let host_values = host_values_from(&host_params);
        for _ in 0..10 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }

        // Simulate the audio thread acknowledging the loader's short pause request while the
        // snapshot captures plugin state (the test drives `process_peak` manually).
        let shared = Arc::clone(slot.shared());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let fake_audio = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let gain_state = |patch: &SavedPatch| -> f64 {
            let node = patch
                .nodes
                .iter()
                .find(|node| node.id == gain_id)
                .expect("gain node");
            let blob = node
                .plugin
                .as_ref()
                .and_then(|plugin| plugin.state.as_deref())
                .expect("state blob");
            let bytes = crate::patch::decode_blob(blob).expect("base64 blob");
            let json: serde_json::Value = serde_json::from_slice(&bytes).expect("gain state json");
            json["params"]["gain"]["f32"]
                .as_f64()
                .expect("gain f32 value")
        };

        let initial = gain_state(&slot.persisted_patch().snapshot());
        host_params.store(gain_param, 0.75, true);
        let host_values = host_values_from(&host_params);
        for _ in 0..5 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let changed = gain_state(&slot.persisted_patch().snapshot());
        assert!(
            (changed - initial).abs() > 1e-3,
            "live plugin state should be captured: initial={initial}, changed={changed}"
        );

        // Adding another plugin must preserve the live gain instance and its state blob.
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "second gain added", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 2
        });
        assert!(graph.nodes.iter().any(|node| node.id == gain_id));
        let after_add = gain_state(&slot.persisted_patch().snapshot());
        assert!(
            (after_add - changed).abs() < 1e-6,
            "adding another plugin must keep the existing preset: changed={changed}, after={after_add}"
        );

        stop.store(true, Ordering::Release);
        fake_audio.join().expect("fake audio thread");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn parameter_browser_edits_reach_hosted_plugin_through_lock_free_queue() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_node = graph
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .expect("gain node");
        let gain_param = gain_node
            .parameters
            .iter()
            .find(|param| param.title == "Gain")
            .expect("Gain parameter")
            .clone();
        let handle = gain_param
            .plugin_params
            .clone()
            .expect("hosted plugin parameter handle");
        let host_values = host_values_from(&host_params);
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);

        let shared = Arc::clone(slot.shared());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let fake_audio = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let gain_state = |patch: &SavedPatch| -> f64 {
            let node = patch
                .nodes
                .iter()
                .find(|node| node.id == gain_id)
                .expect("gain node");
            let blob = node
                .plugin
                .as_ref()
                .and_then(|plugin| plugin.state.as_deref())
                .expect("state blob");
            let bytes = crate::patch::decode_blob(blob).expect("base64 blob");
            let json: serde_json::Value = serde_json::from_slice(&bytes).expect("gain state json");
            json["params"]["gain"]["f32"]
                .as_f64()
                .expect("gain f32 value")
        };

        let initial = gain_state(&slot.persisted_patch().snapshot());
        assert!(handle.queue_value(gain_param.id, 0.25));
        assert!(
            (handle.value(gain_param.id).expect("cached value") - 0.25).abs() < 1e-6,
            "the UI cache must reflect the queued edit immediately"
        );
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        assert!(
            (handle.value(gain_param.id).expect("cached value") - 0.25).abs() < 1e-6,
            "the audio thread must drain the pending edit"
        );
        let changed = gain_state(&slot.persisted_patch().snapshot());
        assert!(
            (changed - initial).abs() > 1e-3,
            "the hosted plugin must receive the queued value: initial={initial}, changed={changed}"
        );

        stop.store(true, Ordering::Release);
        fake_audio.join().expect("fake audio thread");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn snapshot_checked_reports_capture_failure_when_audio_does_not_pause() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        slot.shared().request_add_plugin(gain_path);
        let _ = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        // No audio thread acknowledges the pause request: the loader capture times out and
        // snapshot_checked must report an error instead of returning stale plugin blobs.
        let result = slot
            .persisted_patch()
            .snapshot_checked(Duration::from_millis(600));
        assert!(
            result.is_err(),
            "snapshot_checked must fail when the audio thread never pauses"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn adding_another_plugin_keeps_existing_instance_and_open_editor() {
        let (Some(gui_path), Some(gain_path)) = (
            bundled_path("gain_gui_egui.vst3"),
            bundled_path("gain.vst3"),
        ) else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        slot.shared().request_add_plugin(gui_path);
        let graph = wait_graph(&slot, "gui plugin added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.kind == NodeKind::Plugin && node.editor.is_some())
        });
        let gui_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin && node.editor.is_some())
            .map(|node| node.id)
            .expect("gui plugin node");
        let editor = graph
            .nodes
            .iter()
            .find(|node| node.id == gui_id)
            .and_then(|node| node.editor.clone())
            .expect("editor handle");
        editor.open().expect("open hosted editor");
        assert!(wait_until(|| editor.is_open(), Duration::from_secs(10)));

        // Adding an unrelated plugin must reuse the live GUI plugin instance: same editor handle
        // and the open window stays open (and its state/preset is preserved).
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "second plugin added", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 2
        });
        let same_editor = graph
            .nodes
            .iter()
            .find(|node| node.id == gui_id)
            .and_then(|node| node.editor.clone())
            .expect("editor handle after rebuild");
        assert!(Arc::ptr_eq(&editor, &same_editor));
        assert!(editor.is_open(), "open editor must survive adding another plugin");

        slot.shared().request_remove_node(gui_id);
        let _ = wait_graph(&slot, "gui plugin removed", |graph| {
            graph.nodes.iter().all(|node| node.id != gui_id)
        });
        assert!(wait_until(|| !editor.is_open(), Duration::from_secs(5)));
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn removing_a_node_while_playing_fades_without_a_large_click() {
        let Some(vst3_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);

        slot.shared().request_add_plugin(vst3_path);
        let graph = wait_graph(&slot, "vst3 added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Plugin)
        });
        let vst3_id = node_id_by_format(&graph, "VST3");
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: vst3_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: vst3_id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let graph = wait_graph(&slot, "vst3 wired", |graph| {
            graph
                .connections
                .iter()
                .any(|c| c.from.node == vst3_id && c.to.node == OUTPUT_NODE_ID)
        });
        let vst3_param = param_index(&graph, vst3_id);
        host_params.store(vst3_param, 0.75, true);
        let host_values = host_values_from(&host_params);
        for _ in 0..80 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let settled = process_peak(&mut slot, 64, 0.1, &host_values);
        assert!(
            (settled - 0.1 * 7.468619).abs() < 2e-3,
            "chain should be settled before removal: {settled}"
        );

        // Remove the plugin while the blocks keep flowing; every sample must stay finite and the
        // crossfade must avoid any large sample-to-sample jump.
        slot.shared().request_remove_node(vst3_id);
        let mut previous = 0.1f32 * 7.468619;
        let mut max_delta = 0.0f32;
        let mut removed_seen = false;
        let mut last_peak = settled;
        for _ in 0..60 {
            let mut left = make_block(64, 0.1);
            let mut right = make_block(64, 0.1);
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block(channels_slice, 64, &host_values)
            });
            for &sample in &left {
                assert!(sample.is_finite());
                max_delta = max_delta.max((sample - previous).abs());
                previous = sample;
            }
            last_peak = left.iter().fold(0.0f32, |max, value| max.max(value.abs()));
            let status = slot.shared().status();
            if !status.loading
                && status
                    .graph
                    .as_ref()
                    .is_some_and(|graph| graph.nodes.iter().all(|node| node.id != vst3_id))
            {
                removed_seen = true;
            }
        }
        assert!(removed_seen, "the node removal should have been applied");
        assert!(
            max_delta < 0.02,
            "crossfade should avoid a large click (max sample delta {max_delta})"
        );
        assert!(
            last_peak < 1e-4,
            "the unconnected output should be silent after removal: {last_peak}"
        );

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn midi_chain_input_inverter_sine_output_plays_and_releases_with_all_notes_off() {
        let (Some(inverter_path), Some(sine_path)) =
            (bundled_path("midi_inverter.clap"), bundled_path("sine.vst3"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 512);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);

        slot.shared().request_add_plugin(inverter_path);
        slot.shared().request_add_plugin(sine_path);
        let graph = wait_graph(&slot, "inverter and sine nodes", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 2
        });
        let inverter_id = node_id_by_format(&graph, "CLAP");
        let sine_id = node_id_by_format(&graph, "VST3");
        let inverter = graph
            .nodes
            .iter()
            .find(|node| node.id == inverter_id)
            .expect("inverter node");
        assert_eq!((inverter.midi_inputs, inverter.midi_outputs), (1, 1));
        let sine = graph
            .nodes
            .iter()
            .find(|node| node.id == sine_id)
            .expect("sine node");
        assert_eq!((sine.midi_inputs, sine.midi_outputs), (1, 0));
        assert!(sine.audio_outputs.len() == 1 && sine.audio_inputs.is_empty());

        // Rewire the default audio pass-through into:
        // Input --MIDI--> inverter --MIDI--> sine --audio--> Output.
        slot.shared().request_disconnect(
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
        for (from, to, kind) in [
            (INPUT_NODE_ID, inverter_id, PortType::Midi),
            (inverter_id, sine_id, PortType::Midi),
            (sine_id, OUTPUT_NODE_ID, PortType::Audio),
        ] {
            slot.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                kind,
            );
        }
        let graph = wait_graph(&slot, "MIDI chain wired", |graph| {
            graph.connections.iter().any(|connection| {
                connection.kind == PortType::Midi
                    && connection.from.node == inverter_id
                    && connection.to.node == sine_id
            }) && graph.connections.iter().any(|connection| {
                connection.kind == PortType::Audio
                    && connection.from.node == sine_id
                    && connection.to.node == OUTPUT_NODE_ID
            })
        });

        // Enable MIDI control on the sine and set its gain to 0 dB.
        let use_midi = param_index_titled(&graph, sine_id, "Use MIDI");
        let gain = param_index_titled(&graph, sine_id, "Gain");
        host_params.store(use_midi, 1.0, true);
        host_params.store(gain, 1.0, true);
        let host_values = host_values_from(&host_params);

        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.7,
            note_id: Some(1),
        });

        const BLOCK: usize = 512;
        let mut rendered = Vec::new();
        for block in 0..24 {
            if block > 0 {
                slot.clear_midi_input();
            }
            let mut left = vec![0.0f32; BLOCK];
            let mut right = vec![0.0f32; BLOCK];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block(channels_slice, BLOCK, &host_values)
            });
            assert!(left.iter().all(|sample| sample.is_finite()));
            rendered.extend_from_slice(&left);
        }
        let analysis = &rendered[BLOCK * 3..];
        let frequency = estimate_frequency(analysis, 48_000.0);
        let expected = 440.0 * 2f64.powf((58.0 - 69.0) / 12.0);
        assert!(
            (frequency - expected).abs() < 2.0,
            "expected the inverted note 58 ({expected:.2} Hz), measured {frequency:.2} Hz"
        );
        let peak = analysis
            .iter()
            .fold(0.0f32, |max, value| max.max(value.abs()));
        assert!(peak > 0.05, "sine output should be audible (peak {peak})");

        // Simulate transport stop: hosted plugins receive note-offs for held notes.
        slot.request_all_notes_off();
        slot.clear_midi_input();
        let mut last_peak = peak;
        for _ in 0..16 {
            let mut left = vec![0.0f32; BLOCK];
            let mut right = vec![0.0f32; BLOCK];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block(channels_slice, BLOCK, &host_values)
            });
            last_peak = left
                .iter()
                .fold(0.0f32, |max, value| max.max(value.abs()));
        }
        assert!(
            last_peak < 0.01,
            "the sine should be silent after all-notes-off (peak {last_peak})"
        );

        // The UI "Panic MIDI" button uses the lock-free shared request and must also release any
        // note held by hosted plugins on the next processed block.
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.7,
            note_id: Some(2),
        });
        let mut retriggered_peak = 0.0f32;
        for block in 0..12 {
            if block > 0 {
                slot.clear_midi_input();
            }
            let mut left = vec![0.0f32; BLOCK];
            let mut right = vec![0.0f32; BLOCK];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block(channels_slice, BLOCK, &host_values)
            });
            retriggered_peak = left
                .iter()
                .fold(retriggered_peak, |max, value| max.max(value.abs()));
        }
        assert!(
            retriggered_peak > 0.05,
            "retriggered note should sound before Panic MIDI (peak {retriggered_peak})"
        );
        slot.shared().request_midi_panic();
        slot.clear_midi_input();
        let mut panic_peak = retriggered_peak;
        for _ in 0..16 {
            let mut left = vec![0.0f32; BLOCK];
            let mut right = vec![0.0f32; BLOCK];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block(channels_slice, BLOCK, &host_values)
            });
            panic_peak = left
                .iter()
                .fold(0.0f32, |max, value| max.max(value.abs()));
        }
        assert!(
            panic_peak < 0.01,
            "the sine should be silent after Panic MIDI (peak {panic_peak})"
        );

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn host_param_touched_mask_round_trips() {
        let state = HostParamState::new();
        state.store(3, 0.5, true);
        state.store(31, 0.0, true);
        let mask = state.touched_mask();
        assert_eq!(mask, (1 << 3) | (1 << 31));
        let restored = HostParamState::new();
        restored.restore_touched_mask(mask);
        assert!(restored.is_touched(3));
        assert!(restored.is_touched(31));
        assert!(!restored.is_touched(0));
        assert_eq!(restored.touched_mask(), mask);
        // Restoring an older mask must clear stale touched flags from a previous patch.
        let stale = HostParamState::new();
        stale.store(0, 0.8, true);
        stale.store(3, 0.5, true);
        stale.restore_touched_mask(1 << 3);
        assert!(!stale.is_touched(0), "untouched slot from the old patch must be cleared");
        assert!(stale.is_touched(3));
        assert_eq!(stale.touched_mask(), 1 << 3);
    }

    #[test]
    fn titled_patch_exports_to_a_preset_file_and_reopens_identically() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host1 = Arc::new(HostParamState::new());
        let mut slot1 = PluginSlot::new(Arc::clone(&host1), noop_edit());
        slot1.activate(48_000.0, 64);
        let _ = wait_graph(&slot1, "default graph", |graph| graph.nodes.len() == 2);
        slot1
            .shared()
            .request_add_plugin_at(gain_path, Some((500.0, 90.0)));
        let graph = wait_graph(&slot1, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_param = param_index(&graph, gain_id);
        host1.store(gain_param, 0.75, true);
        slot1
            .shared()
            .request_set_title("Mon preset exporté".to_string());
        let expected = wait_graph(&slot1, "title applied", |graph| {
            graph.title == "Mon preset exporté"
        });
        let snapshot = slot1.persisted_patch().snapshot();
        assert_eq!(snapshot.title, "Mon preset exporté");
        assert_eq!(snapshot.version, PATCH_FORMAT_VERSION);
        assert_eq!(snapshot.host_params_values.len(), EXPOSED_PARAMETER_COUNT);
        assert!((snapshot.host_params_values[gain_param] - 0.75).abs() < 1e-6);

        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("preset-slot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = crate::presets::preset_path_in(&dir, "Mon preset exporté");
        crate::presets::write_preset_file(&path, &snapshot).expect("write preset file");
        let loaded = crate::presets::read_preset_file(&path).expect("read preset file");
        assert_eq!(loaded.title, "Mon preset exporté");
        slot1.deactivate();
        drop(slot1);

        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.persisted_patch().restore_for_test(loaded);
        slot2.activate(48_000.0, 64);
        let restored = wait_graph(&slot2, "preset restored", |graph| {
            graph.nodes.len() == expected.nodes.len() && graph.title == "Mon preset exporté"
        });
        assert_eq!(restored.nodes.len(), 3);
        let restored_node = restored
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .expect("gain node restored");
        assert_eq!(restored_node.position, (500.0, 90.0));
        assert!(!restored_node.missing);
        let restored_gain = restored
            .params
            .iter()
            .find(|param| param.title == "Gain" && param.node_id == Some(restored_node.id))
            .expect("Gain parameter restored");
        assert!((restored_gain.current_value - 0.75).abs() < 1e-6);
        assert_eq!(slot2.persisted_patch().snapshot().title, "Mon preset exporté");
        slot2.deactivate();
        drop(slot2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_patch_restores_four_plugins_mixer_positions_and_connections() {
        let (Some(gain_vst3), Some(gain_clap), Some(inverter_clap), Some(sine_vst3)) = (
            bundled_path("gain.vst3"),
            bundled_path("gain.clap"),
            bundled_path("midi_inverter.clap"),
            bundled_path("sine.vst3"),
        ) else {
            return;
        };
        let host1 = Arc::new(HostParamState::new());
        let mut slot1 = PluginSlot::new(Arc::clone(&host1), noop_edit());
        slot1.activate(48_000.0, 64);
        let _ = wait_graph(&slot1, "default graph", |graph| graph.nodes.len() == 2);

        slot1
            .shared()
            .request_add_plugin_at(gain_vst3, Some((300.0, 60.0)));
        let graph = wait_graph(&slot1, "gain.vst3 added", |graph| graph.nodes.len() == 3);
        let gain_vst3_id = node_id_by_format(&graph, "VST3");
        slot1
            .shared()
            .request_add_plugin_at(gain_clap, Some((580.0, 60.0)));
        let graph = wait_graph(&slot1, "gain.clap added", |graph| graph.nodes.len() == 4);
        let gain_clap_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin && node.id != gain_vst3_id)
            .map(|node| node.id)
            .expect("gain.clap node");
        slot1
            .shared()
            .request_add_plugin_at(inverter_clap, Some((300.0, 330.0)));
        let graph = wait_graph(&slot1, "midi_inverter added", |graph| graph.nodes.len() == 5);
        let inverter_id = graph
            .nodes
            .iter()
            .find(|node| {
                node.kind == NodeKind::Plugin
                    && node.id != gain_vst3_id
                    && node.id != gain_clap_id
            })
            .map(|node| node.id)
            .expect("midi_inverter node");
        slot1
            .shared()
            .request_add_plugin_at(sine_vst3, Some((580.0, 330.0)));
        let graph = wait_graph(&slot1, "sine added", |graph| graph.nodes.len() == 6);
        let sine_id = graph
            .nodes
            .iter()
            .find(|node| {
                node.kind == NodeKind::Plugin
                    && node.id != gain_vst3_id
                    && node.id != gain_clap_id
                    && node.id != inverter_id
            })
            .map(|node| node.id)
            .expect("sine node");

        let audio = PortType::Audio;
        let midi = PortType::Midi;
        slot1.shared().request_disconnect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            audio,
        );
        let _ = wait_graph(&slot1, "default link removed", |graph| {
            graph.connections.is_empty()
        });
        for (from, to, kind) in [
            (INPUT_NODE_ID, gain_vst3_id, audio),
            (gain_vst3_id, gain_clap_id, audio),
            (INPUT_NODE_ID, inverter_id, midi),
            (inverter_id, sine_id, midi),
        ] {
            slot1.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                kind,
            );
        }
        let graph = wait_graph(&slot1, "four connections", |graph| {
            graph.connections.len() == 4
        });

        // Set host generic parameters (Gain of both gain plugins, Gain and Use MIDI of sine).
        let gain_vst3_param = param_index(&graph, gain_vst3_id);
        let gain_clap_param = param_index(&graph, gain_clap_id);
        let sine_gain_param = param_index_titled(&graph, sine_id, "Gain");
        let sine_use_midi_param = param_index_titled(&graph, sine_id, "Use MIDI");
        host1.store(gain_vst3_param, 0.75, true);
        host1.store(gain_clap_param, 0.25, true);
        host1.store(sine_gain_param, 1.0, true);
        host1.store(sine_use_midi_param, 1.0, true);

        // Adding the mixer triggers a rebuild that captures the plugin state blobs (with the
        // touched host values applied).
        slot1
            .shared()
            .request_add_mixer_at(2, Some((860.0, 180.0)));
        let graph = wait_graph(&slot1, "mixer added", |graph| graph.nodes.len() == 7);
        let mixer_id = mixer_id(&graph);
        for (from, from_port, to, to_port, kind) in [
            (gain_clap_id, 0, mixer_id, 0, audio),
            (sine_id, 0, mixer_id, 1, audio),
            (mixer_id, 0, OUTPUT_NODE_ID, 0, audio),
        ] {
            slot1.shared().request_connect(
                PortRef {
                    node: from,
                    port: from_port,
                },
                PortRef {
                    node: to,
                    port: to_port,
                },
                kind,
            );
        }
        let lane0 = MixerLaneSettings {
            gain: 0.5,
            pan: -0.25,
            mute: false,
            solo: false,
        };
        let lane1 = MixerLaneSettings {
            gain: 1.5,
            pan: 0.3,
            mute: true,
            solo: false,
        };
        slot1.shared().request_set_mixer_lane(mixer_id, 0, lane0);
        slot1.shared().request_set_mixer_lane(mixer_id, 1, lane1);
        slot1.shared().request_move_node(sine_id, (610.0, 350.0));
        slot1
            .shared()
            .request_set_title("Projet 4 plugins".to_string());
        let graph = wait_graph(&slot1, "patch fully configured", |graph| {
            graph.title == "Projet 4 plugins"
                && graph.connections.len() == 7
                && graph
                    .nodes
                    .iter()
                    .any(|node| node.id == sine_id && node.position == (610.0, 350.0))
                && graph.nodes.iter().any(|node| {
                    node.id == mixer_id
                        && node.mixer.as_ref().is_some_and(|control| {
                            control.lane(0) == lane0 && control.lane(1) == lane1
                        })
                })
        });

        // Save through the same `PersistentField::map` path nih-plug uses (JSON string).
        let json = PersistentField::map(&slot1.persisted_patch(), |patch| {
            serde_json::to_string(patch).expect("serialize saved patch")
        });
        let saved: SavedPatch = serde_json::from_str(&json).expect("parse saved patch");
        assert_eq!(saved.version, PATCH_FORMAT_VERSION);
        assert_eq!(saved.title, "Projet 4 plugins");
        assert_eq!(saved.nodes.len(), 7);
        assert_eq!(saved.connections.len(), 7);
        assert_ne!(saved.host_params_touched & (1 << gain_vst3_param), 0);
        assert_ne!(saved.host_params_touched & (1 << sine_use_midi_param), 0);
        for node in saved
            .nodes
            .iter()
            .filter(|node| node.kind == SavedNodeKind::Plugin)
        {
            let plugin = node.plugin.as_ref().expect("plugin payload");
            assert!(!plugin.plugin_id.is_empty(), "plugin id saved for {}", node.name);
            let blob = plugin
                .state
                .as_deref()
                .unwrap_or_else(|| panic!("state blob saved for {}", node.name));
            assert!(
                !decode_blob(blob).expect("valid base64 state blob").is_empty(),
                "state blob non-empty for {}",
                node.name
            );
            assert!(
                !plugin.audio_inputs.is_empty()
                    || !plugin.audio_outputs.is_empty()
                    || plugin.midi_inputs > 0
                    || plugin.midi_outputs > 0,
                "port layout saved for {}",
                node.name
            );
        }
        let expected = graph;
        slot1.deactivate();
        drop(slot1);

        // Fresh instance: restore the state before activation (nih-plug can restore state in
        // either order relative to initialize). The generic host parameter values and touched
        // mask come from the saved patch itself.
        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.persisted_patch().restore_for_test(saved.clone());
        assert!((host2.value(gain_vst3_param) - 0.75).abs() < 1e-6);
        assert!((host2.value(sine_use_midi_param) - 1.0).abs() < 1e-6);
        assert!(host2.is_touched(gain_vst3_param));
        assert!(host2.is_touched(sine_use_midi_param));
        slot2.activate(48_000.0, 64);
        let restored = wait_graph(&slot2, "restored graph", |graph| {
            graph.nodes.len() == expected.nodes.len()
                && graph.connections.len() == expected.connections.len()
                && graph.title == expected.title
        });

        assert_eq!(restored.title, expected.title);
        for expected_node in &expected.nodes {
            let node = restored
                .nodes
                .iter()
                .find(|node| node.id == expected_node.id)
                .unwrap_or_else(|| panic!("node {} missing after restore", expected_node.id));
            assert_eq!(node.name, expected_node.name);
            assert_eq!(node.kind, expected_node.kind);
            assert_eq!(node.position, expected_node.position);
            assert_eq!(node.audio_inputs, expected_node.audio_inputs);
            assert_eq!(node.audio_outputs, expected_node.audio_outputs);
            assert_eq!(node.midi_inputs, expected_node.midi_inputs);
            assert_eq!(node.midi_outputs, expected_node.midi_outputs);
            assert_eq!(node.plugin_format, expected_node.plugin_format);
            assert_eq!(node.plugin_id, expected_node.plugin_id);
            assert_eq!(node.plugin_path, expected_node.plugin_path);
            assert_eq!(node.bypass, expected_node.bypass);
            assert!(!node.missing);
            if let (Some(left), Some(right)) = (&expected_node.mixer, &node.mixer) {
                assert_eq!(left.lane(0), right.lane(0));
                assert_eq!(left.lane(1), right.lane(1));
            }
        }
        for connection in &expected.connections {
            assert!(
                restored.connections.contains(connection),
                "connection missing after restore: {connection:?}"
            );
        }
        let status = slot2.shared().status();
        assert!(!status.can_undo, "undo history must be cleared after restore");
        assert!(!status.can_redo, "redo history must be cleared after restore");

        // Host parameter values restored by nih-plug were reapplied to the hosted plugins.
        let restored_gain = restored
            .params
            .iter()
            .find(|param| param.node_id == Some(gain_vst3_id) && param.title == "Gain")
            .expect("restored Gain parameter");
        assert!(
            (restored_gain.current_value - 0.75).abs() < 1e-6,
            "expected gain.vst3 Gain = 0.75, got {}",
            restored_gain.current_value
        );
        let restored_use_midi = restored
            .params
            .iter()
            .find(|param| param.node_id == Some(sine_id) && param.title == "Use MIDI")
            .expect("restored Use MIDI parameter");
        assert!(
            (restored_use_midi.current_value - 1.0).abs() < 1e-6,
            "expected sine Use MIDI = 1.0, got {}",
            restored_use_midi.current_value
        );

        // Saving again right after restore keeps every field.
        let resaved = slot2.persisted_patch().snapshot();
        assert_eq!(resaved.version, PATCH_FORMAT_VERSION);
        assert_eq!(resaved.nodes.len(), 7);
        assert_eq!(resaved.connections.len(), 7);
        for node in resaved
            .nodes
            .iter()
            .filter(|node| node.kind == SavedNodeKind::Plugin)
        {
            assert!(node
                .plugin
                .as_ref()
                .and_then(|plugin| plugin.state.as_ref())
                .is_some());
        }

        slot2.deactivate();
        drop(slot2);
    }

    #[test]
    fn missing_plugin_is_kept_as_missing_node_with_its_connections() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host1 = Arc::new(HostParamState::new());
        let mut slot1 = PluginSlot::new(Arc::clone(&host1), noop_edit());
        slot1.activate(48_000.0, 64);
        let _ = wait_graph(&slot1, "default graph", |graph| graph.nodes.len() == 2);
        slot1
            .shared()
            .request_add_plugin_at(gain_path, Some((320.0, 80.0)));
        let graph = wait_graph(&slot1, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        slot1.shared().request_disconnect(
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
        slot1.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortType::Audio,
        );
        slot1.shared().request_connect(
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let graph = wait_graph(&slot1, "gain wired", |graph| {
            graph.connections.len() == 2
                && graph
                    .connections
                    .iter()
                    .any(|connection| connection.from.node == gain_id)
        });
        assert!(!graph
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .unwrap()
            .missing);
        let mut saved = slot1.persisted_patch().snapshot();
        slot1.deactivate();
        drop(slot1);

        // Simulate a plugin deleted from disk: the saved path no longer exists.
        let missing_path = "Z:\\plugins-supprimes\\gain-disparu.vst3";
        let plugin_node = saved
            .nodes
            .iter_mut()
            .find(|node| node.id == gain_id)
            .expect("saved plugin node");
        plugin_node
            .plugin
            .as_mut()
            .expect("saved plugin payload")
            .path = missing_path.to_string();

        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.activate(48_000.0, 64);
        slot2.persisted_patch().restore_for_test(saved.clone());
        let restored = wait_graph(&slot2, "graph with missing plugin", |graph| {
            graph.nodes.len() == 3
                && graph
                    .nodes
                    .iter()
                    .any(|node| node.kind == NodeKind::Plugin && node.missing)
        });
        let missing = restored
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .expect("missing node kept in graph");
        assert!(missing.missing);
        assert_eq!(missing.plugin_format.as_deref(), Some("VST3"));
        assert_eq!(missing.plugin_path, Some(PathBuf::from(missing_path)));
        assert!(missing
            .plugin_id
            .as_deref()
            .is_some_and(|id| !id.is_empty()));
        assert_eq!(missing.audio_inputs, vec![2]);
        assert_eq!(missing.audio_outputs, vec![2]);
        assert!(missing.editor.is_none());
        assert_eq!(restored.connections.len(), 2);
        assert!(restored.connections.contains(&Connection {
            kind: PortType::Audio,
            from: PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            to: PortRef {
                node: gain_id,
                port: 0,
            },
        }));
        assert!(restored.connections.contains(&Connection {
            kind: PortType::Audio,
            from: PortRef {
                node: gain_id,
                port: 0,
            },
            to: PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
        }));

        // Processing stays finite and the missing node produces silence (no crash, no alloc).
        let host_values = host_values_from(&host2);
        let mut peak = 1.0f32;
        for _ in 0..80 {
            peak = process_peak(&mut slot2, 64, 0.25, &host_values);
        }
        assert!(peak.is_finite());
        assert!(
            peak < 1e-4,
            "a missing plugin node should produce silence, got {peak}"
        );

        // Saving again keeps the missing node (path, blob, layout) and its connections.
        let resaved = slot2.persisted_patch().snapshot();
        assert_eq!(resaved.nodes.len(), 3);
        assert_eq!(resaved.connections.len(), 2);
        let node = resaved
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .expect("missing node in resaved patch");
        let plugin = node.plugin.as_ref().expect("missing plugin payload");
        assert_eq!(plugin.path, missing_path);
        assert!(plugin.state.is_some());
        assert_eq!(plugin.audio_inputs, vec![2]);
        assert_eq!(plugin.audio_outputs, vec![2]);

        slot2.deactivate();
        drop(slot2);
    }

    #[test]
    fn bypass_node_passes_audio_through_and_survives_save_restore() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host1 = Arc::new(HostParamState::new());
        let mut slot1 = PluginSlot::new(Arc::clone(&host1), noop_edit());
        slot1.activate(48_000.0, 64);
        let _ = wait_graph(&slot1, "default graph", |graph| graph.nodes.len() == 2);
        slot1
            .shared()
            .request_add_plugin_at(gain_path, Some((300.0, 80.0)));
        let graph = wait_graph(&slot1, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_param = param_index(&graph, gain_id);
        host1.store(gain_param, 0.75, true);
        slot1.shared().request_disconnect(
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
        slot1.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortType::Audio,
        );
        slot1.shared().request_connect(
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot1, "gain wired", |graph| {
            graph.connections.len() == 2
                && graph
                    .connections
                    .iter()
                    .any(|connection| connection.from.node == gain_id)
        });
        let host_values = host_values_from(&host1);
        for _ in 0..80 {
            let _ = process_peak(&mut slot1, 64, 0.1, &host_values);
        }
        let active_peak = process_peak(&mut slot1, 64, 0.1, &host_values);
        let expected_active = 0.1 * 7.468619;
        assert!(
            (active_peak - expected_active).abs() < 2e-3,
            "active gain node should amplify: got {active_peak}, expected {expected_active}"
        );

        slot1.shared().request_set_bypass(gain_id, true);
        let graph = wait_graph(&slot1, "node bypassed", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.id == gain_id && node.bypass)
        });
        assert!(graph.connections.len() == 2);
        for _ in 0..80 {
            let _ = process_peak(&mut slot1, 64, 0.1, &host_values);
        }
        let bypassed_peak = process_peak(&mut slot1, 64, 0.1, &host_values);
        assert!(
            (bypassed_peak - 0.1).abs() < 2e-3,
            "bypassed node should pass dry audio: got {bypassed_peak}, expected 0.1"
        );
        let saved = slot1.persisted_patch().snapshot();
        assert!(saved
            .nodes
            .iter()
            .find(|node| node.id == gain_id)
            .is_some_and(|node| node.bypass));
        slot1.deactivate();
        drop(slot1);

        // Restore after activation (the other restore order nih-plug/DAWs can use).
        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.activate(48_000.0, 64);
        let _ = wait_graph(&slot2, "default graph", |graph| graph.nodes.len() == 2);
        slot2.persisted_patch().restore_for_test(saved);
        let restored = wait_graph(&slot2, "bypassed node restored", |graph| {
            graph.nodes.len() == 3
                && graph
                    .nodes
                    .iter()
                    .any(|node| node.id == gain_id && node.bypass)
        });
        assert_eq!(restored.connections.len(), 2);
        let host_values = host_values_from(&host2);
        for _ in 0..80 {
            let _ = process_peak(&mut slot2, 64, 0.1, &host_values);
        }
        let restored_bypassed = process_peak(&mut slot2, 64, 0.1, &host_values);
        assert!(
            (restored_bypassed - 0.1).abs() < 2e-3,
            "restored bypassed node should pass dry audio: got {restored_bypassed}"
        );

        // Reactivating the node applies the restored host parameter again.
        slot2.shared().request_set_bypass(gain_id, false);
        let _ = wait_graph(&slot2, "node reactivated", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.id == gain_id && !node.bypass)
        });
        for _ in 0..80 {
            let _ = process_peak(&mut slot2, 64, 0.1, &host_values);
        }
        let reactivated_peak = process_peak(&mut slot2, 64, 0.1, &host_values);
        assert!(
            (reactivated_peak - expected_active).abs() < 2e-3,
            "reactivated node should amplify with restored parameter: got {reactivated_peak}"
        );

        slot2.deactivate();
        drop(slot2);
    }

    fn macro_param_id(graph: &GraphInfo, node_id: NodeId, title: &str) -> ParamId {
        graph
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .and_then(|node| node.parameters.iter().find(|param| param.title == title))
            .map(|param| param.id)
            .unwrap_or_else(|| panic!("no macro parameter '{title}' on node {node_id}"))
    }

    #[test]
    fn hosted_edit_log_records_all_edits_lock_free_and_drains_them() {
        let log = HostedEditLog::new();
        assert_no_alloc::assert_no_alloc(|| {
            log.record(3, 48);
            log.record(7, 54_612);
        });
        // Events are returned in chronological order so the last event is the last touched param.
        let events = log.take_events();
        assert_eq!(events, vec![(3, 48), (7, 54_612)]);
        assert!(log.take_events().is_empty());
        // A full log drops extra events instead of allocating or blocking, and remains drainable.
        for index in 0..(HOSTED_EDIT_LOG_CAPACITY as u32 * 2) {
            log.record(9, index);
        }
        assert_eq!(log.take_events().len(), HOSTED_EDIT_LOG_CAPACITY);
        assert!(log.take_events().is_empty());
    }

    #[test]
    fn macros_add_remove_reorder_rename_and_undo() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let graph = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        assert_eq!(graph.macros.len(), DEFAULT_MACRO_COUNT);
        for (index, definition) in graph.macros.iter().enumerate() {
            assert_eq!(definition.id, index as MacroId + 1);
            assert_eq!(definition.name, format!("Macro {}", index + 1));
            assert_eq!(definition.pool_slot, Some(index));
            assert_eq!(definition.assignment_count, 0);
            assert!(!definition.assigned());
        }

        // Create 12 macros in total (more than the initial 8).
        for expected in 9..=12 {
            slot.shared().request_add_macro();
            let graph = wait_graph(&slot, "macro added", |graph| graph.macros.len() == expected);
            assert_eq!(graph.macros.last().unwrap().name, format!("Macro {expected}"));
            assert_eq!(graph.macros.last().unwrap().pool_slot, Some(expected - 1));
        }
        let graph = slot.shared().status().graph.unwrap();
        let added_ids: Vec<MacroId> = graph.macros.iter().map(|definition| definition.id).collect();
        assert_eq!(added_ids, (1..=12).collect::<Vec<_>>());

        // Delete one macro (id 3) and check the remaining ids/order are stable.
        slot.shared().request_remove_macro(3);
        let graph = wait_graph(&slot, "macro removed", |graph| graph.macros.len() == 11);
        assert!(graph.macros.iter().all(|definition| definition.id != 3));
        assert_eq!(graph.macros[0].id, 1);
        assert_eq!(graph.macros[2].id, 4);

        // Reorder: move Macro 12 (id 12) to the first position.
        slot.shared().request_move_macro(12, 0);
        let graph = wait_graph(&slot, "macro moved", |graph| graph.macros[0].id == 12);
        assert_eq!(graph.macros[0].name, "Macro 12");
        assert_eq!(graph.macros[0].pool_slot, Some(0));
        assert_eq!(graph.macros[1].id, 1);
        assert_eq!(graph.macros[1].pool_slot, Some(1));

        // Undo/redo cover macro reordering.
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "move undone", |graph| graph.macros[0].id == 1);
        assert_eq!(graph.macros.last().unwrap().id, 12);
        assert!(slot.shared().status().can_redo);
        slot.shared().request_redo();
        wait_graph(&slot, "move redone", |graph| graph.macros[0].id == 12);

        // Rename + duplicate rejection.
        slot.shared().request_rename_macro(12, "Start".to_string());
        let graph = wait_graph(&slot, "macro renamed", |graph| {
            graph.macros[0].name == "Start"
        });
        assert_eq!(graph.macros[0].id, 12);
        slot.shared().request_rename_macro(1, "  ".to_string());
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("empty")),
                Duration::from_secs(5)
            ),
            "empty macro name should be rejected"
        );
        slot.shared().request_rename_macro(1, "start".to_string());
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("already named")),
                Duration::from_secs(5)
            ),
            "duplicate macro name should be rejected"
        );
        // Undo removes the rename, redo brings it back.
        slot.shared().request_undo();
        wait_graph(&slot, "rename undone", |graph| graph.macros[0].name == "Macro 12");
        slot.shared().request_undo();
        wait_graph(&slot, "move undone again", |graph| graph.macros[0].id == 1);
        slot.shared().request_redo();
        slot.shared().request_redo();
        let graph = wait_graph(&slot, "rename redone", |graph| {
            graph.macros[0].name == "Start"
        });
        assert_eq!(graph.macros[0].id, 12);

        // Deleting a macro can be undone and restores it at the same stable id.
        slot.shared().request_remove_macro(12);
        wait_graph(&slot, "renamed macro removed", |graph| {
            graph.macros.iter().all(|definition| definition.id != 12)
        });
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "macro restored", |graph| graph.macros[0].id == 12);
        assert_eq!(graph.macros[0].name, "Start");

        // Color changes are persisted in the macro model and undoable.
        let original_color = graph.macros[0].color;
        slot.shared().request_set_macro_color(12, [255, 180, 50]);
        let graph = wait_graph(&slot, "macro color changed", |graph| {
            graph.macros[0].color == [255, 180, 50]
        });
        assert_eq!(graph.macros[0].id, 12);
        slot.shared().request_undo();
        wait_graph(&slot, "macro color undone", |graph| {
            graph.macros[0].color == original_color
        });

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn macro_assignment_cap_is_enforced_by_loader() {
        assert_eq!(MAX_ASSIGNMENTS_PER_MACRO, 16);
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        // The Arpeggiator exposes 22 automatable parameters, enough to test a 16-row cap.
        slot.shared()
            .request_add_module_at(ModuleKind::Arp, Some((240.0, 200.0)));
        let graph = wait_graph(&slot, "arp module", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::Arp))
        });
        let arp_node = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Arp))
            .expect("arp node");
        let parameter_ids: Vec<ParamId> = arp_node
            .parameters
            .iter()
            .map(|parameter| parameter.id)
            .collect();
        assert!(
            parameter_ids.len() > MAX_ASSIGNMENTS_PER_MACRO,
            "Arp should expose enough parameters to test the cap (got {})",
            parameter_ids.len()
        );
        for parameter in parameter_ids.iter().take(MAX_ASSIGNMENTS_PER_MACRO) {
            slot.shared()
                .request_add_macro_assignment(1, arp_node.id, *parameter);
        }
        let graph = wait_graph(&slot, "sixteen assignments", |graph| {
            graph.macro_assignments.len() == MAX_ASSIGNMENTS_PER_MACRO
        });
        assert_eq!(
            graph
                .macro_assignments
                .iter()
                .filter(|assignment| assignment.macro_id == 1)
                .count(),
            MAX_ASSIGNMENTS_PER_MACRO
        );

        // A 17th assignment on the same source is rejected with a clear message.
        let extra = parameter_ids[MAX_ASSIGNMENTS_PER_MACRO];
        slot.shared()
            .request_add_macro_assignment(1, arp_node.id, extra);
        let expected_error = format!("maximum {MAX_ASSIGNMENTS_PER_MACRO}");
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains(&expected_error)),
                Duration::from_secs(5)
            ),
            "17th assignment should be rejected by the 16-per-source cap"
        );
        let graph = slot.shared().status().graph.unwrap();
        assert_eq!(graph.macro_assignments.len(), MAX_ASSIGNMENTS_PER_MACRO);

        // Adding the parameter to another macro works, but moving it into the full macro is
        // rejected.
        slot.shared()
            .request_add_macro_assignment(2, arp_node.id, extra);
        let graph = wait_graph(&slot, "second macro assignment", |graph| {
            graph.macro_assignments.len() == MAX_ASSIGNMENTS_PER_MACRO + 1
        });
        let mut moved = graph
            .macro_assignments
            .iter()
            .find(|assignment| assignment.macro_id == 2)
            .expect("assignment on macro 2")
            .clone();
        moved.macro_id = 1;
        slot.shared().request_update_macro_assignment(moved);
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains(&expected_error)),
                Duration::from_secs(5)
            ),
            "moving an assignment into a full source should be rejected"
        );
        let graph = slot.shared().status().graph.unwrap();
        assert_eq!(
            graph
                .macro_assignments
                .iter()
                .filter(|assignment| assignment.macro_id == 1)
                .count(),
            MAX_ASSIGNMENTS_PER_MACRO
        );
        assert_eq!(
            graph
                .macro_assignments
                .iter()
                .filter(|assignment| assignment.macro_id == 2)
                .count(),
            1
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn macro_drives_vst3_and_clap_parameters_and_matrix_edits_are_undoable() {
        let (Some(vst3_path), Some(clap_path)) =
            (bundled_path("gain.vst3"), bundled_path("gain.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(vst3_path);
        slot.shared().request_add_plugin(clap_path);
        let graph = wait_graph(&slot, "two plugins", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Plugin).count() == 2
        });
        let vst3_id = node_id_by_format(&graph, "VST3");
        let clap_id = node_id_by_format(&graph, "CLAP");
        let vst3_gain = macro_param_id(&graph, vst3_id, "Gain");
        let clap_gain = macro_param_id(&graph, clap_id, "Gain");

        // Wire Input -> gain.vst3 -> gain.clap -> Output.
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        for (from, to) in [
            (INPUT_NODE_ID, vst3_id),
            (vst3_id, clap_id),
            (clap_id, OUTPUT_NODE_ID),
        ] {
            slot.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                PortType::Audio,
            );
        }
        let _ = wait_graph(&slot, "series chain", |graph| {
            graph.connections.iter().any(|connection| connection.from.node == clap_id)
        });

        // One macro (Macro 1) drives the Gain parameter of both plugins (VST3 and CLAP).
        slot.shared().request_add_macro_assignment(1, vst3_id, vst3_gain);
        slot.shared().request_add_macro_assignment(1, clap_id, clap_gain);
        let graph = wait_graph(&slot, "two macro assignments", |graph| {
            graph.macro_assignments.len() == 2
        });
        // Snapshot clones share the parameter catalog (cheap even with huge plugins).
        let graph_clone = graph.clone();
        for (left, right) in graph.nodes.iter().zip(graph_clone.nodes.iter()) {
            assert!(Arc::ptr_eq(&left.parameters, &right.parameters));
        }
        assert_eq!(graph.macros[0].assignment_count, 2);
        assert!(graph.macros[0].assigned());
        assert_eq!(graph.macro_assignments[0].macro_id, 1);
        assert_eq!(graph.macro_assignments[0].node, vst3_id);
        assert_eq!(graph.macro_assignments[0].parameter, vst3_gain);
        assert_eq!(graph.macro_assignments[1].node, clap_id);
        assert_eq!(graph.macro_assignments[1].parameter, clap_gain);
        assert_eq!(graph.macro_assignments[0].curve, MacroCurve::Linear);
        assert!(graph.macro_assignments[0].enabled);
        let vst3_assignment_id = graph.macro_assignments[0].id;
        let clap_assignment_id = graph.macro_assignments[1].id;

        // Matrix edits min/max: VST3 range -> 0.75, CLAP range -> 0.25.
        let mut vst3_assignment = graph.macro_assignments[0].clone();
        vst3_assignment.min = 0.0;
        vst3_assignment.max = 0.75;
        slot.shared().request_update_macro_assignment(vst3_assignment);
        let mut clap_assignment = graph.macro_assignments[1].clone();
        clap_assignment.min = 0.0;
        clap_assignment.max = 0.25;
        slot.shared().request_update_macro_assignment(clap_assignment);
        let _ = wait_graph(&slot, "ranges updated", |graph| {
            graph.macro_assignments.iter().any(|a| a.id == vst3_assignment_id && (a.max - 0.75).abs() < 1e-6)
                && graph.macro_assignments.iter().any(|a| a.id == clap_assignment_id && (a.max - 0.25).abs() < 1e-6)
        });

        // Simulate DAW automation of pool slot 1 (Macro 1) through the lock-free router.
        slot.macro_router().store(0, 1.0);
        let graph = slot.shared().status().graph.unwrap();
        assert!((graph.macros[0].value() - 1.0).abs() < 1e-6);
        let host_values = host_values_from(&host_params);
        let mut peak = 0.0f32;
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected = 0.1f32 * 7.468619 * 0.061307;
        assert!(
            (peak - expected).abs() < 2e-3,
            "macro should drive both gain.vst3 (0.75) and gain.clap (0.25): got {peak}, expected {expected}"
        );

        // Change max in the matrix: immediate behavior change (no plugin reload needed).
        let current = slot.shared().status().graph.unwrap();
        let mut changed = current
            .macro_assignments
            .iter()
            .find(|assignment| assignment.id == vst3_assignment_id)
            .unwrap()
            .clone();
        changed.max = 0.25;
        slot.shared().request_update_macro_assignment(changed);
        let _ = wait_graph(&slot, "vst3 max changed", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|a| a.id == vst3_assignment_id && (a.max - 0.25).abs() < 1e-6)
        });
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected_lower = 0.1f32 * 0.061307 * 0.061307;
        assert!(
            (peak - expected_lower).abs() < 2e-3,
            "matrix max edit should take effect immediately: got {peak}, expected {expected_lower}"
        );

        // Undo reverts the matrix edit and the audio behavior.
        slot.shared().request_undo();
        let _ = wait_graph(&slot, "vst3 max undone", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|a| a.id == vst3_assignment_id && (a.max - 0.75).abs() < 1e-6)
        });
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        assert!(
            (peak - expected).abs() < 2e-3,
            "undo should restore the macro behavior: got {peak}, expected {expected}"
        );

        // Changing the macro of a row and deleting a row from the matrix are undoable.
        let current = slot.shared().status().graph.unwrap();
        let mut reassigned = current
            .macro_assignments
            .iter()
            .find(|assignment| assignment.id == clap_assignment_id)
            .unwrap()
            .clone();
        reassigned.macro_id = 2;
        slot.shared().request_update_macro_assignment(reassigned);
        let graph = wait_graph(&slot, "row macro changed", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.id == clap_assignment_id && assignment.macro_id == 2)
        });
        assert_eq!(graph.macros[0].assignment_count, 1);
        assert_eq!(graph.macros[1].assignment_count, 1);
        slot.shared().request_undo();
        wait_graph(&slot, "row macro change undone", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.id == clap_assignment_id && assignment.macro_id == 1)
        });
        slot.shared().request_remove_macro_assignment(vst3_assignment_id);
        let graph = wait_graph(&slot, "row deleted", |graph| {
            graph.macro_assignments.len() == 1
        });
        assert_eq!(graph.macro_assignments[0].id, clap_assignment_id);
        assert_eq!(graph.macros[0].assignment_count, 1);
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "row deletion undone", |graph| {
            graph.macro_assignments.len() == 2
        });
        assert!(graph
            .macro_assignments
            .iter()
            .any(|assignment| assignment.id == vst3_assignment_id));

        // Removing the target plugin keeps the assignment row (marked missing in the UI) and the
        // graph keeps processing the remaining valid assignment safely.
        slot.shared().request_remove_node(vst3_id);
        let graph = wait_graph(&slot, "vst3 removed", |graph| {
            graph.nodes.iter().all(|node| node.id != vst3_id)
        });
        assert_eq!(graph.macro_assignments.len(), 2);
        assert!(graph
            .macro_assignments
            .iter()
            .any(|assignment| assignment.node == vst3_id));
        for _ in 0..4 {
            let finite = process_peak(&mut slot, 64, 0.1, &host_values);
            assert!(finite.is_finite());
        }
        // Undo restores the node, and the assignment becomes valid again.
        slot.shared().request_undo();
        let graph = wait_graph(&slot, "vst3 restored", |graph| {
            graph.nodes.iter().any(|node| node.id == vst3_id)
        });
        assert_eq!(graph.macro_assignments.len(), 2);
        assert!(graph
            .nodes
            .iter()
            .find(|node| node.id == vst3_id)
            .is_some_and(|node| node.parameters.iter().any(|p| p.id == vst3_gain)));

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn two_macros_targeting_the_same_parameter_add_their_contributions() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain = macro_param_id(&graph, gain_id, "Gain");
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        for (from, to) in [(INPUT_NODE_ID, gain_id), (gain_id, OUTPUT_NODE_ID)] {
            slot.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                PortType::Audio,
            );
        }
        slot.shared().request_add_macro_assignment(1, gain_id, gain);
        slot.shared().request_add_macro_assignment(2, gain_id, gain);
        let graph = wait_graph(&slot, "two assignments on same parameter", |graph| {
            graph.macro_assignments.len() == 2
                && graph
                    .connections
                    .iter()
                    .any(|connection| connection.to.node == OUTPUT_NODE_ID)
        });
        // Assignment 1 contributes 0.50 and assignment 2 contributes 0.25: sum = 0.75.
        let mut first = graph.macro_assignments[0].clone();
        first.min = 0.5;
        first.max = 0.5;
        slot.shared().request_update_macro_assignment(first);
        let mut second = graph.macro_assignments[1].clone();
        second.min = 0.25;
        second.max = 0.25;
        slot.shared().request_update_macro_assignment(second);
        let _ = wait_graph(&slot, "constant contributions", |graph| {
            graph.macro_assignments.iter().all(|a| (a.min - a.max).abs() < 1e-6)
        });
        // Both macros are pool macros; drive them through the DAW router (any value works since
        // the ranges are constant, but this also checks the pool mapping).
        slot.macro_router().store(0, 0.2);
        slot.macro_router().store(1, 0.9);
        let host_values = host_values_from(&host_params);
        let mut peak = 0.0f32;
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected = 0.1f32 * 7.468619;
        assert!(
            (peak - expected).abs() < 2e-3,
            "summed macro contributions should reach 0.75 (x7.468619): got {peak}, expected {expected}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn assigning_a_macro_adapts_its_value_to_the_current_parameter_value() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain = macro_param_id(&graph, gain_id, "Gain");
        let gain_slot = graph
            .params
            .iter()
            .find(|param| param.node_id == Some(gain_id) && param.hosted_id == Some(gain))
            .map(|param| param.index)
            .expect("Gain is exposed as a generic host parameter");

        // Move the hosted plugin's Gain parameter to 75% without rebuilding the graph (the
        // cached value from the build stays at the default, so the loader must read the live
        // plugin parameter). A fake audio thread acknowledges the loader's short pause.
        let mut host_values = host_values_from(&host_params);
        host_params.store(gain_slot, 0.75, true);
        host_values[gain_slot] = 0.75;
        for _ in 0..4 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(slot.shared());
        let stop_thread = Arc::clone(&stop);
        let fake_audio = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        slot.shared().request_add_macro_assignment(1, gain_id, gain);
        let graph = wait_graph(&slot, "macro adapted to plugin parameter", |graph| {
            graph.macro_assignments.len() == 1
        });
        assert!(
            (graph.macros[0].value() - 0.75).abs() < 1e-4,
            "macro should adopt the plugin parameter value 0.75, got {}",
            graph.macros[0].value()
        );

        // A draft row (no target yet) leaves the macro unchanged; picking the target parameter
        // later adapts the macro to that parameter's value.
        slot.shared()
            .request_add_macro_assignment(2, gain_id, UNSET_TARGET_PARAMETER);
        let graph = wait_graph(&slot, "draft assignment", |graph| {
            graph.macro_assignments.len() == 2
        });
        assert!(graph.macros[1].value().abs() < 1e-6);
        let mut draft = graph
            .macro_assignments
            .iter()
            .find(|assignment| assignment.macro_id == 2)
            .expect("draft row")
            .clone();
        draft.parameter = gain;
        slot.shared().request_update_macro_assignment(draft);
        let graph = wait_graph(&slot, "draft target adapts macro", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.macro_id == 2 && assignment.parameter == gain)
                && (graph.macros[1].value() - 0.75).abs() < 1e-4
        });
        assert!(
            (graph.macros[1].value() - 0.75).abs() < 1e-4,
            "second macro should adopt the plugin parameter value 0.75, got {}",
            graph.macros[1].value()
        );
        assert_eq!(
            slot.shared().take_macro_pool_sync_mask() & 0b11,
            0b11,
            "both adapted pool macros should be queued for DAW sync"
        );

        stop.store(true, Ordering::Release);
        let _ = fake_audio.join();
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn pool_router_follows_reorder_and_handles_more_than_sixteen_macros() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        for _ in 0..10 {
            slot.shared().request_add_macro();
        }
        let graph = wait_graph(&slot, "18 macros", |graph| graph.macros.len() == 18);
        for (index, definition) in graph.macros.iter().enumerate() {
            let expected = (index < MACRO_POOL_COUNT).then_some(index);
            assert_eq!(definition.pool_slot, expected, "macro {}", definition.id);
        }
        let last_id = graph.macros[17].id;
        let last_value = graph.macros[17].value.clone();
        // Macros outside the pool are UI-only: their atomics are set directly.
        graph.macros[17].set_value(0.42);
        assert!((load_macro_value(&last_value) - 0.42).abs() < 1e-6);

        slot.macro_router().store(0, 0.75);
        let graph = slot.shared().status().graph.unwrap();
        assert!((graph.macros[0].value() - 0.75).abs() < 1e-6);

        // Move the 18th macro to slot 0: its value follows the macro and the router slot points
        // to the macro now occupying position 0.
        let old_first_value = graph.macros[0].value.clone();
        slot.shared().request_move_macro(last_id, 0);
        let graph = wait_graph(&slot, "18th macro moved first", |graph| {
            graph.macros[0].id == last_id
        });
        assert_eq!(graph.macros[0].pool_slot, Some(0));
        assert!((graph.macros[0].value() - 0.42).abs() < 1e-6);
        assert!((load_macro_value(&old_first_value) - 0.75).abs() < 1e-6);
        slot.macro_router().store(0, 0.33);
        let graph = slot.shared().status().graph.unwrap();
        assert!((graph.macros[0].value() - 0.33).abs() < 1e-6);
        assert_eq!(graph.macros[16].pool_slot, None);
        assert_eq!(graph.macros[17].pool_slot, None);

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn macros_and_assignments_save_restore_and_old_patches_get_default_macros() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host1 = Arc::new(HostParamState::new());
        let mut slot1 = PluginSlot::new(Arc::clone(&host1), noop_edit());
        slot1.activate(48_000.0, 64);
        let _ = wait_graph(&slot1, "default graph", |graph| graph.nodes.len() == 2);
        slot1.shared().request_add_plugin(gain_path.clone());
        let graph = wait_graph(&slot1, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain = macro_param_id(&graph, gain_id, "Gain");
        slot1.shared().request_add_macro_assignment(1, gain_id, gain);
        slot1.shared().request_add_macro_assignment(1, gain_id, gain); // duplicate rejected
        slot1.shared().request_rename_macro(1, "Start".to_string());
        slot1.shared().request_add_macro();
        let graph = wait_graph(&slot1, "macro saved state", |graph| {
            graph.macro_assignments.len() == 1
                && graph.macros.len() == 9
                && graph.macros[0].name == "Start"
        });
        let assignment = graph.macro_assignments[0].clone();
        let mut edited = assignment.clone();
        edited.min = 0.1;
        edited.max = 0.8;
        edited.curve = MacroCurve::Inverted;
        edited.enabled = false;
        slot1.shared().request_update_macro_assignment(edited.clone());
        let _ = wait_graph(&slot1, "assignment edited", |graph| {
            graph
                .macro_assignments
                .first()
                .is_some_and(|saved| *saved == edited)
        });
        // Drive Macro 1 through the pool router so the saved value is captured from the atomic.
        slot1.macro_router().store(0, 0.6);
        let saved = slot1.persisted_patch().snapshot();
        assert_eq!(saved.version, PATCH_FORMAT_VERSION);
        assert_eq!(saved.macros.len(), 9);
        assert_eq!(saved.macros[0].id, 1);
        assert_eq!(saved.macros[0].name, "Start");
        assert!((saved.macros[0].value - 0.6).abs() < 1e-6);
        assert_eq!(saved.macro_assignments.len(), 1);
        assert_eq!(saved.macro_assignments[0].node, gain_id);
        assert_eq!(saved.macro_assignments[0].parameter, gain);
        assert_eq!(saved.macro_assignments[0].curve, SavedMacroCurve::Inverted);
        assert!(!saved.macro_assignments[0].enabled);
        assert!(saved.next_macro_id >= 10);
        slot1.deactivate();
        drop(slot1);

        // Restore into a fresh instance before activation.
        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.persisted_patch().restore_for_test(saved.clone());
        slot2.activate(48_000.0, 64);
        let restored = wait_graph(&slot2, "macros restored", |graph| {
            graph.macros.len() == 9 && graph.nodes.len() == 3
        });
        assert_eq!(restored.macros[0].name, "Start");
        assert!((restored.macros[0].value() - 0.6).abs() < 1e-6);
        assert_eq!(restored.macros[8].name, "Macro 9");
        assert_eq!(restored.macros[8].pool_slot, Some(8));
        assert_eq!(restored.macro_assignments.len(), 1);
        assert_eq!(restored.macro_assignments[0], edited);
        assert_eq!(restored.macros[0].assignment_count, 1);
        let resaved = slot2.persisted_patch().snapshot();
        assert_eq!(resaved.macros.len(), 9);
        assert!((resaved.macros[0].value - 0.6).abs() < 1e-6);
        assert_eq!(resaved.macro_assignments.len(), 1);
        slot2.deactivate();
        drop(slot2);

        // Old project format (version 2, no macro fields) still opens and gets the 8 default
        // macros.
        let mut old_patch = saved.clone();
        old_patch.version = 2;
        old_patch.macros.clear();
        old_patch.macro_assignments.clear();
        old_patch.next_macro_id = 0;
        old_patch.next_macro_assignment_id = 0;
        let json = serde_json::to_string(&old_patch).expect("serialize old patch");
        let old_patch: SavedPatch = serde_json::from_str(&json).expect("deserialize old patch");
        let host3 = Arc::new(HostParamState::new());
        let mut slot3 = PluginSlot::new(Arc::clone(&host3), noop_edit());
        slot3.persisted_patch().restore_for_test(old_patch);
        slot3.activate(48_000.0, 64);
        let restored = wait_graph(&slot3, "old patch restored", |graph| {
            graph.nodes.len() == 3 && graph.macros.len() == DEFAULT_MACRO_COUNT
        });
        assert_eq!(restored.macros[0].name, "Macro 1");
        assert_eq!(restored.macros[7].name, "Macro 8");
        assert!(restored.macro_assignments.is_empty());
        assert!(restored.macros.iter().all(|definition| definition.value().abs() < 1e-6));
        slot3.deactivate();
        drop(slot3);
    }

    #[test]
    fn lfo_module_modulates_hosted_gain_audibly_at_expected_frequency() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 32);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Plugin)
        });
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_param = macro_param_id(&graph, gain_id, "Gain");

        slot.shared()
            .request_add_module_at(ModuleKind::Lfo, Some((320.0, 320.0)));
        let graph = wait_graph(&slot, "LFO added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.kind == NodeKind::Module)
        });
        let lfo_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("LFO node")
            .id;
        let lfo_control = graph
            .nodes
            .iter()
            .find(|node| node.id == lfo_id)
            .and_then(|node| node.module.clone())
            .expect("LFO control");
        assert_eq!(lfo_control.kind(), ModuleKind::Lfo);

        // Wire Input -> gain.vst3 -> Output (remove the default dry path).
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef {
                node: gain_id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "gain chain wired", |graph| {
            graph.connections.len() == 2
                && graph
                    .connections
                    .iter()
                    .any(|connection| connection.to.node == gain_id)
        });

        // Configure the LFO: sine, free-running at 4 Hz, full depth, centered polarity.
        let frequency = module_parameter_descriptor(ModuleKind::Lfo, 3)
            .expect("frequency descriptor")
            .plain_to_normalized(4.0);
        for (parameter, value) in [
            (1u32, 0.0f32),
            (2, 0.0),
            (3, frequency),
            (5, 0.0),
            (6, 1.0),
            (7, 0.5),
            (8, 0.0),
        ] {
            slot.shared()
                .request_set_module_parameter(lfo_id, parameter, value);
        }
        assert!(
            wait_until(
                || {
                    (lfo_control.parameter(3) - frequency).abs() < 1e-5
                        && lfo_control.parameter(6) > 0.99
                },
                Duration::from_secs(5)
            ),
            "LFO parameter edits were not applied"
        );

        // Assign the LFO modulation source to the hosted gain's Gain parameter.
        slot.shared().request_add_macro_assignment(
            modulator_source_id(lfo_id),
            gain_id,
            gain_param,
        );
        let graph = wait_graph(&slot, "LFO assignment", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.macro_id == modulator_source_id(lfo_id))
        });
        assert_eq!(graph.macro_assignments[0].node, gain_id);
        assert_eq!(graph.macro_assignments[0].parameter, gain_param);

        // Process one second in 32-sample blocks; the audio amplitude follows the 4 Hz LFO.
        let host_values = host_values_from(&host_params);
        let mut peaks = Vec::with_capacity(1500);
        for _ in 0..1500 {
            peaks.push(process_peak(&mut slot, 32, 1e-4, &host_values));
        }
        let min_peak = peaks.iter().copied().fold(f32::INFINITY, f32::min);
        let max_peak = peaks.iter().copied().fold(0.0f32, f32::max);
        assert!(
            max_peak > min_peak * 3.0 && max_peak > 1e-6,
            "LFO should audibly modulate the hosted gain (min={min_peak}, max={max_peak})"
        );
        let threshold = 0.5 * (min_peak + max_peak);
        let mut crossings = Vec::new();
        let mut previous = peaks[0] >= threshold;
        for (index, peak) in peaks.iter().enumerate().skip(1) {
            let above = *peak >= threshold;
            if !previous && above {
                crossings.push(index);
            }
            previous = above;
        }
        assert!(
            crossings.len() >= 3,
            "expected one amplitude cycle per LFO period: {crossings:?} (min={min_peak}, max={max_peak})"
        );
        let periods: Vec<usize> = crossings
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect();
        // 48 kHz / 32 samples per block / 4 Hz = 375 blocks per period.
        let average: f64 =
            periods.iter().map(|&period| period as f64).sum::<f64>() / periods.len() as f64;
        assert!(
            (average - 375.0).abs() < 12.0,
            "measured LFO period should match 4 Hz (~375 blocks): periods={periods:?}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn synced_lfo_receives_daw_transport_with_half_second_period() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 32);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Lfo, Some((320.0, 200.0)));
        let graph = wait_graph(&slot, "LFO added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Module)
        });
        let lfo_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("LFO node")
            .id;
        let control = graph
            .nodes
            .iter()
            .find(|node| node.id == lfo_id)
            .and_then(|node| node.module.clone())
            .expect("LFO control");
        // Sine, sync on, division 1/4, phase 0, depth 1, centered polarity.
        for (parameter, value) in [
            (1u32, 0.0f32),
            (2, 1.0),
            (4, 0.0),
            (5, 0.0),
            (6, 1.0),
            (7, 0.5),
            (8, 0.0),
        ] {
            slot.shared()
                .request_set_module_parameter(lfo_id, parameter, value);
        }
        assert!(
            wait_until(
                || control.parameter(2) > 0.99 && control.parameter(4).abs() < 1e-5,
                Duration::from_secs(5)
            ),
            "LFO sync parameters were not applied"
        );
        let transport = TransportState {
            playing: true,
            tempo: 120.0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
            pos_samples: 0,
            pos_beats: 0.0,
            ..TransportState::default()
        };
        let host_values = host_values_from(&host_params);
        const BLOCK: usize = 32;
        let mut peaks = Vec::with_capacity(2250);
        for _ in 0..2250 {
            let mut left = vec![0.0f32; BLOCK];
            let mut right = vec![0.0f32; BLOCK];
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            let channels_slice: &mut [&mut [f32]] = &mut channels;
            assert_no_alloc::assert_no_alloc(|| {
                slot.process_block_with_transport_and_sidechain(
                    channels_slice,
                    &[],
                    BLOCK,
                    &host_values,
                    transport,
                );
            });
            peaks.push(control.modulation());
        }
        let mut crossings = Vec::new();
        let mut previous = peaks[0] >= 0.5;
        for (index, value) in peaks.iter().enumerate().skip(1) {
            let above = *value >= 0.5;
            if !previous && above {
                crossings.push(index);
            }
            previous = above;
        }
        assert!(
            crossings.len() >= 2,
            "expected at least two LFO cycles over 1.5 s: {crossings:?}"
        );
        // 1/4 note at 120 BPM = 0.5 s = 24000 samples = 750 blocks of 32 samples.
        let period = crossings[1] - crossings[0];
        assert!(
            (period as i64 - 750).abs() <= 12,
            "synced LFO period should be ~750 blocks (0.5 s), got {period}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn module_nodes_and_modulator_assignments_persist_and_undo() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Utility, Some((320.0, 220.0)));
        let graph = wait_graph(&slot, "utility module added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Module)
        });
        let utility_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("utility node")
            .id;
        let utility_control = graph
            .nodes
            .iter()
            .find(|node| node.id == utility_id)
            .and_then(|node| node.module.clone())
            .expect("utility control");
        let default_gain = module_parameter_descriptor(ModuleKind::Utility, 1)
            .expect("gain descriptor")
            .default_normalized;

        // Wire Input -> Utility -> Output and make it mute via parameter 5 while testing gain.
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: utility_id,
                port: 0,
            },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef {
                node: utility_id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "utility wired", |graph| {
            graph.connections.len() == 2
                && graph
                    .connections
                    .iter()
                    .any(|connection| connection.to.node == utility_id)
        });

        // Module parameter edit is applied live, persisted and undoable/redoable.
        slot.shared().request_set_module_parameter(utility_id, 1, 0.25);
        assert!(
            wait_until(
                || (utility_control.parameter(1) - 0.25).abs() < 1e-4,
                Duration::from_secs(5)
            ),
            "utility gain parameter not updated live"
        );
        slot.shared().request_undo();
        assert!(
            wait_until(
                || (utility_control.parameter(1) - default_gain).abs() < 1e-4,
                Duration::from_secs(5)
            ),
            "undo did not restore the module parameter"
        );
        slot.shared().request_redo();
        assert!(
            wait_until(
                || (utility_control.parameter(1) - 0.25).abs() < 1e-4,
                Duration::from_secs(5)
            ),
            "redo did not reapply the module parameter"
        );

        // A macro controls the module's real Gain parameter live: macro 1 -> full range.
        slot.shared().request_add_macro_assignment(1, utility_id, 1);
        let _ = wait_graph(&slot, "macro assignment to module parameter", |graph| {
            graph.macro_assignments.iter().any(|assignment| {
                assignment.macro_id == 1
                    && assignment.node == utility_id
                    && assignment.parameter == 1
            })
        });
        let host_values = host_values_from(&host);
        slot.macro_router().store(0, 1.0); // Utility Gain -> +12 dB (x3.981)
        let mut peak = 0.0f32;
        for _ in 0..40 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        assert!(
            (peak - 0.398).abs() < 0.02,
            "macro 1 = 1 should drive the Utility Gain parameter to +12 dB: peak {peak}"
        );
        slot.macro_router().store(0, 0.0); // Utility Gain -> -60 dB
        for _ in 0..40 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        assert!(
            peak < 0.001,
            "macro 1 = 0 should drive the Utility Gain parameter to -60 dB: peak {peak}"
        );

        // Add an LFO and assign it to the Utility gain parameter (modulator source assignment).
        slot.shared()
            .request_add_module_at(ModuleKind::Lfo, Some((320.0, 40.0)));
        let graph = wait_graph(&slot, "LFO added", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Module)
                .count()
                == 2
        });
        let lfo_id = graph
            .nodes
            .iter()
            .find(|node| {
                node.kind == NodeKind::Module && node.module_kind == Some(ModuleKind::Lfo)
            })
            .expect("LFO node")
            .id;
        let source_id = modulator_source_id(lfo_id);
        slot.shared()
            .request_add_macro_assignment(source_id, utility_id, 1);
        let _ = wait_graph(&slot, "modulator assignment", |graph| {
            graph.macro_assignments.iter().any(|assignment| {
                assignment.macro_id == source_id
                    && assignment.node == utility_id
                    && assignment.parameter == 1
            })
        });

        // Change the Utility mute parameter as well and save the whole patch.
        slot.shared().request_set_module_parameter(utility_id, 5, 1.0);
        assert!(wait_until(
            || utility_control.parameter(5) > 0.99,
            Duration::from_secs(5)
        ));
        let saved = slot.persisted_patch().snapshot();
        assert_eq!(saved.version, PATCH_FORMAT_VERSION);
        let saved_utility = saved
            .nodes
            .iter()
            .find(|node| node.kind == SavedNodeKind::Module && node.id == utility_id)
            .and_then(|node| node.module.as_ref())
            .expect("saved utility module");
        assert_eq!(saved_utility.kind, "utility");
        assert!((saved_utility.params[0] - 0.25).abs() < 1e-4);
        assert!(saved_utility.params[4] > 0.99);
        let saved_assignment = saved
            .macro_assignments
            .iter()
            .find(|assignment| assignment.macro_id == source_id)
            .expect("saved modulator assignment");
        assert_eq!(saved_assignment.node, utility_id);
        assert_eq!(saved_assignment.parameter, 1);
        let json = serde_json::to_string(&saved).expect("serialize module patch");
        let round_tripped: SavedPatch =
            serde_json::from_str(&json).expect("deserialize module patch");
        assert_eq!(round_tripped, saved);

        slot.deactivate();
        drop(slot);

        // Restore into a fresh instance and verify modules, parameters and assignment come back.
        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.persisted_patch().restore_for_test(round_tripped);
        slot2.activate(48_000.0, 64);
        let restored = wait_graph(&slot2, "modules restored", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Module)
                .count()
                == 2
        });
        let restored_utility = restored
            .nodes
            .iter()
            .find(|node| node.id == utility_id)
            .and_then(|node| node.module.clone())
            .expect("restored utility control");
        assert!((restored_utility.parameter(1) - 0.25).abs() < 1e-4);
        assert!(restored_utility.parameter(5) > 0.99);
        assert!(restored.macro_assignments.iter().any(|assignment| {
            assignment.macro_id == source_id
                && assignment.node == utility_id
                && assignment.parameter == 1
        }));
        slot2.deactivate();
        drop(slot2);
    }

    #[test]
    fn last_touched_midi_cc_tracks_only_control_changes_in_order() {
        use host_core::macros::LastMidiCc;

        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        let host_values = host_values_from(&host);

        // Non-CC messages never populate the footer CC readout.
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 0.8,
            note_id: None,
        });
        slot.push_midi_input(MidiEvent::PitchBend {
            offset: 1,
            channel: 0,
            value: 12_000,
        });
        slot.push_midi_input(MidiEvent::ProgramChange {
            offset: 2,
            channel: 0,
            program: 3,
        });
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        let graph = slot.shared().status().graph.expect("graph");
        assert_eq!(graph.midi_cc.last_touched(), None);
        assert_eq!(graph.aftertouch.last_touched(), None);

        // Several CCs in one block: the last one in temporal order wins.
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::ControlChange {
            offset: 0,
            channel: 2,
            controller: 74,
            value: 64,
        });
        slot.push_midi_input(MidiEvent::ControlChange {
            offset: 10,
            channel: 2,
            controller: 1,
            value: 127,
        });
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        let graph = slot.shared().status().graph.expect("graph");
        assert_eq!(
            graph.midi_cc.last_touched(),
            Some(LastMidiCc {
                channel: 2,
                controller: 1,
                value: 127,
            })
        );

        // A later note or pitch bend leaves the last touched CC unchanged; a later CC replaces it.
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 1,
            key: 48,
            velocity: 0.5,
            note_id: None,
        });
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        let graph = slot.shared().status().graph.expect("graph");
        assert_eq!(
            graph.midi_cc.last_touched(),
            Some(LastMidiCc {
                channel: 2,
                controller: 1,
                value: 127,
            })
        );
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::ControlChange {
            offset: 0,
            channel: 4,
            controller: 7,
            value: 99,
        });
        let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        let graph = slot.shared().status().graph.expect("graph");
        assert_eq!(
            graph.midi_cc.last_touched(),
            Some(LastMidiCc {
                channel: 4,
                controller: 7,
                value: 99,
            })
        );

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn midi_cc_matrix_assignment_drives_module_parameter_and_survives_round_trip() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Utility, Some((320.0, 220.0)));
        let graph = wait_graph(&slot, "utility added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Module)
        });
        let utility_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("utility node")
            .id;
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: utility_id,
                port: 0,
            },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef {
                node: utility_id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "utility wired", |graph| graph.connections.len() == 2);

        // Assign incoming CC 74 as a matrix source driving Utility Gain (0 dB .. +12 dB).
        let cc_source = midi_cc_source_id(74);
        slot.shared()
            .request_add_macro_assignment(cc_source, utility_id, 1);
        let graph = wait_graph(&slot, "MIDI CC assignment", |graph| {
            graph.macro_assignments.iter().any(|assignment| {
                assignment.macro_id == cc_source
                    && assignment.node == utility_id
                    && assignment.parameter == 1
            })
        });
        let gain = module_parameter_descriptor(ModuleKind::Utility, 1).expect("gain");
        let mut assignment = graph.macro_assignments[0].clone();
        assignment.min = gain.plain_to_normalized(0.0);
        assignment.max = gain.plain_to_normalized(12.0);
        slot.shared().request_update_macro_assignment(assignment.clone());
        let _ = wait_graph(&slot, "MIDI CC assignment range", |graph| {
            graph.macro_assignments.iter().any(|entry| {
                entry.id == assignment.id
                    && (entry.min - assignment.min).abs() < 1e-5
                    && (entry.max - assignment.max).abs() < 1e-5
            })
        });
        let host_values = host_values_from(&host);
        let send_cc = |slot: &mut PluginSlot, value: u8| -> f32 {
            slot.clear_midi_input();
            slot.push_midi_input(MidiEvent::ControlChange {
                offset: 0,
                channel: 3,
                controller: 74,
                value,
            });
            let mut peak = 0.0f32;
            for _ in 0..40 {
                peak = process_peak(slot, 64, 0.1, &host_values);
            }
            peak
        };
        let high = send_cc(&mut slot, 127);
        assert!(
            (high - 0.398).abs() < 0.02,
            "CC 74 = 127 should drive Utility Gain to +12 dB (x3.981): peak {high}"
        );
        assert!(
            (slot.shared().status().graph.unwrap().midi_cc.value(74) - 1.0).abs() < 1e-4,
            "captured CC value should be exposed to the UI"
        );
        let low = send_cc(&mut slot, 0);
        assert!(
            (low - 0.1).abs() < 0.01,
            "CC 74 = 0 should drive Utility Gain to 0 dB: peak {low}"
        );

        // The MIDI CC row survives JSON persistence and a fresh slot restore.
        let saved = slot.persisted_patch().snapshot();
        let json = serde_json::to_string(&saved).expect("serialize CC patch");
        let restored_patch: SavedPatch = serde_json::from_str(&json).expect("parse CC patch");
        slot.deactivate();
        drop(slot);

        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.persisted_patch().restore_for_test(restored_patch);
        slot2.activate(48_000.0, 64);
        let restored = wait_graph(&slot2, "MIDI CC patch restored", |graph| {
            graph.macro_assignments.iter().any(|entry| {
                entry.macro_id == cc_source
                    && entry.node == utility_id
                    && entry.parameter == 1
                    && (entry.max - assignment.max).abs() < 1e-5
            })
        });
        assert_eq!(restored.macro_assignments.len(), 1);
        assert_eq!(restored.macro_assignments[0].macro_id, cc_source);
        let host_values2 = host_values_from(&host2);
        slot2.clear_midi_input();
        slot2.push_midi_input(MidiEvent::ControlChange {
            offset: 0,
            channel: 0,
            controller: 74,
            value: 127,
        });
        let mut peak = 0.0f32;
        for _ in 0..40 {
            peak = process_peak(&mut slot2, 64, 0.1, &host_values2);
        }
        assert!(
            (peak - 0.398).abs() < 0.02,
            "restored MIDI CC assignment should drive Utility Gain: peak {peak}"
        );
        slot2.deactivate();
        drop(slot2);
    }

    #[test]
    fn aftertouch_matrix_assignment_drives_module_parameter_and_survives_round_trip() {
        fn run_case(poly: bool) {
            use host_core::macros::LastAftertouch;

            let host = Arc::new(HostParamState::new());
            let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
            slot.activate(48_000.0, 64);
            let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
            slot.shared()
                .request_add_module_at(ModuleKind::Utility, Some((320.0, 220.0)));
            let graph = wait_graph(&slot, "utility added", |graph| {
                graph.nodes.iter().any(|node| node.kind == NodeKind::Module)
            });
            let utility_id = graph
                .nodes
                .iter()
                .find(|node| node.kind == NodeKind::Module)
                .expect("utility node")
                .id;
            slot.shared().request_disconnect(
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
            slot.shared().request_connect(
                PortRef {
                    node: INPUT_NODE_ID,
                    port: 0,
                },
                PortRef {
                    node: utility_id,
                    port: 0,
                },
                PortType::Audio,
            );
            slot.shared().request_connect(
                PortRef {
                    node: utility_id,
                    port: 0,
                },
                PortRef {
                    node: OUTPUT_NODE_ID,
                    port: 0,
                },
                PortType::Audio,
            );
            let _ = wait_graph(&slot, "utility wired", |graph| graph.connections.len() == 2);

            // Assign incoming aftertouch (channel pressure or poly pressure) to Utility Gain.
            let source_id = aftertouch_source_id(poly);
            slot.shared()
                .request_add_macro_assignment(source_id, utility_id, 1);
            let graph = wait_graph(&slot, "aftertouch assignment", |graph| {
                graph.macro_assignments.iter().any(|assignment| {
                    assignment.macro_id == source_id
                        && assignment.node == utility_id
                        && assignment.parameter == 1
                })
            });
            let gain = module_parameter_descriptor(ModuleKind::Utility, 1).expect("gain");
            let mut assignment = graph.macro_assignments[0].clone();
            assignment.min = gain.plain_to_normalized(0.0);
            assignment.max = gain.plain_to_normalized(12.0);
            slot.shared().request_update_macro_assignment(assignment.clone());
            let _ = wait_graph(&slot, "aftertouch assignment range", |graph| {
                graph.macro_assignments.iter().any(|entry| {
                    entry.id == assignment.id
                        && (entry.min - assignment.min).abs() < 1e-5
                        && (entry.max - assignment.max).abs() < 1e-5
                })
            });

            let host_values = host_values_from(&host);
            let send_pressure = |slot: &mut PluginSlot, pressure: f32| -> f32 {
                slot.clear_midi_input();
                if poly {
                    slot.push_midi_input(MidiEvent::PolyPressure {
                        offset: 0,
                        channel: 3,
                        key: 60,
                        pressure,
                        note_id: None,
                    });
                } else {
                    slot.push_midi_input(MidiEvent::ChannelPressure {
                        offset: 0,
                        channel: 3,
                        pressure,
                    });
                }
                let mut peak = 0.0f32;
                for _ in 0..40 {
                    peak = process_peak(slot, 64, 0.1, &host_values);
                }
                peak
            };
            let high = send_pressure(&mut slot, 1.0);
            assert!(
                (high - 0.398).abs() < 0.02,
                "aftertouch 1.0 (poly={poly}) should drive Utility Gain to +12 dB: peak {high}"
            );
            let graph = slot.shared().status().graph.expect("graph");
            assert!((graph.aftertouch.value(poly) - 1.0).abs() < 1e-4);
            assert_eq!(graph.aftertouch.value(!poly), 0.0);
            assert_eq!(
                graph.aftertouch.last_touched(),
                Some(LastAftertouch {
                    channel: 3,
                    poly,
                    key: if poly { 60 } else { 0 },
                    value: 127,
                })
            );
            // CC and note events never overwrite the aftertouch footer readout.
            slot.clear_midi_input();
            slot.push_midi_input(MidiEvent::ControlChange {
                offset: 0,
                channel: 0,
                controller: 74,
                value: 12,
            });
            slot.push_midi_input(MidiEvent::NoteOn {
                offset: 1,
                channel: 0,
                key: 64,
                velocity: 0.5,
                note_id: None,
            });
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
            let graph = slot.shared().status().graph.expect("graph");
            assert_eq!(
                graph.aftertouch.last_touched(),
                Some(LastAftertouch {
                    channel: 3,
                    poly,
                    key: if poly { 60 } else { 0 },
                    value: 127,
                })
            );
            let low = send_pressure(&mut slot, 0.0);
            assert!(
                (low - 0.1).abs() < 0.01,
                "aftertouch 0.0 (poly={poly}) should drive Utility Gain to 0 dB: peak {low}"
            );

            // The aftertouch row survives JSON persistence and a fresh slot restore.
            let saved = slot.persisted_patch().snapshot();
            let json = serde_json::to_string(&saved).expect("serialize aftertouch patch");
            let restored_patch: SavedPatch =
                serde_json::from_str(&json).expect("parse aftertouch patch");
            slot.deactivate();
            drop(slot);

            let host2 = Arc::new(HostParamState::new());
            let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
            slot2.persisted_patch().restore_for_test(restored_patch);
            slot2.activate(48_000.0, 64);
            let restored = wait_graph(&slot2, "aftertouch patch restored", |graph| {
                graph.macro_assignments.iter().any(|entry| {
                    entry.macro_id == source_id
                        && entry.node == utility_id
                        && entry.parameter == 1
                        && (entry.max - assignment.max).abs() < 1e-5
                })
            });
            assert_eq!(restored.macro_assignments.len(), 1);
            assert_eq!(restored.macro_assignments[0].macro_id, source_id);
            let host_values2 = host_values_from(&host2);
            slot2.clear_midi_input();
            if poly {
                slot2.push_midi_input(MidiEvent::PolyPressure {
                    offset: 0,
                    channel: 0,
                    key: 48,
                    pressure: 1.0,
                    note_id: None,
                });
            } else {
                slot2.push_midi_input(MidiEvent::ChannelPressure {
                    offset: 0,
                    channel: 0,
                    pressure: 1.0,
                });
            }
            let mut peak = 0.0f32;
            for _ in 0..40 {
                peak = process_peak(&mut slot2, 64, 0.1, &host_values2);
            }
            assert!(
                (peak - 0.398).abs() < 0.02,
                "restored aftertouch assignment (poly={poly}) should drive Utility Gain: peak {peak}"
            );
            slot2.deactivate();
            drop(slot2);
        }

        run_case(false);
        run_case(true);
    }

    #[test]
    fn step_sequencer_steps_are_live_undoable_and_persisted() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::StepSequencer, Some((260.0, 180.0)));
        let graph = wait_graph(&slot, "sequencer added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::StepSequencer))
        });
        let node = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::StepSequencer))
            .expect("sequencer node")
            .clone();
        let control = node.module.clone().expect("sequencer control");
        let default_step = host_core::modules::step_sequencer_default_step(5);
        assert!((control.sequencer_step(5) - default_step).abs() < 1e-6);
        slot.shared().request_set_sequencer_step(node.id, 5, 0.93);
        assert!(wait_until(
            || (control.sequencer_step(5) - 0.93).abs() < 1e-4,
            Duration::from_secs(5)
        ));
        let saved = slot.persisted_patch().snapshot();
        let saved_module = saved
            .nodes
            .iter()
            .find(|entry| entry.id == node.id)
            .and_then(|entry| entry.module.as_ref())
            .expect("saved sequencer");
        assert_eq!(saved_module.kind, "step_sequencer");
        assert_eq!(saved_module.sequencer_steps.len(), MODULE_SEQUENCER_MAX_STEPS);
        assert!((saved_module.sequencer_steps[5] - 0.93).abs() < 1e-4);
        slot.shared().request_undo();
        assert!(wait_until(
            || (control.sequencer_step(5) - default_step).abs() < 1e-4,
            Duration::from_secs(5)
        ));
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn sampler_patch_round_trips_eight_slots_and_migrates_legacy_sample() {
        let samples: Vec<String> = (1..=8)
            .map(|index| format!("C:/samples/s{index}.wav"))
            .collect();
        let mut params = ModuleState::default_for(ModuleKind::Sampler).params;
        params[0] = 1.0; // ADSR
        params[11] = 0.25; // start
        params[12] = 0.75; // end
        params[13] = 0.30; // loop start
        params[14] = 0.60; // loop end
        params[15] = 1.0; // Glide On
        params[16] = 0.125; // 250 ms glide
        params[17] = 0.5; // round robin
        params[18] = 4.0 / 7.0; // sample slot 5
        let mut saved = GraphPlan::default_patch().to_saved_patch();
        saved.connections.clear();
        saved.nodes.push(SavedNode {
            id: 10,
            kind: SavedNodeKind::Module,
            name: "Sampler".to_string(),
            position: [320.0, 40.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "sampler".to_string(),
                params,
                channel_mask: u16::MAX,
                splitter_rules: Vec::new(),
                splitter_rest_enabled: false,
                splitter_names: Vec::new(),
                sequencer_steps: Vec::new(),
                wavetable: String::new(),
                fm_wavetables: Vec::new(),
                theme_color: None,
                sample: samples[0].clone(),
                samples: samples.clone(),
            }),
            output: None,
        });
        let (plan, warnings) = GraphPlan::from_saved_patch(&saved);
        assert!(warnings.is_empty(), "sampler restore warnings: {warnings:?}");
        let module = plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored sampler");
        assert_eq!(module.state.samples.to_vec(), samples);
        assert_eq!(module.state.sample, samples[0]);
        assert!((module.state.params[0] - 1.0).abs() < 1e-6);
        assert!((module.state.params[15] - 1.0).abs() < 1e-6);
        assert!((module.state.params[18] - 4.0 / 7.0).abs() < 1e-6);
        let resaved = plan.to_saved_patch();
        let saved_module = resaved
            .nodes
            .iter()
            .find_map(|node| node.module.as_ref())
            .expect("resaved sampler");
        assert_eq!(saved_module.samples, samples);
        assert_eq!(saved_module.sample, samples[0]);

        // A version-13 patch saved before ADSR/multiple slots keeps its single sample in slot 1
        // and migrates the old 2-entry Loop mode (normalized 1.0) to the new Loop index.
        let mut legacy = GraphPlan::default_patch().to_saved_patch();
        legacy.version = 13;
        legacy.connections.clear();
        let mut legacy_params = ModuleState::default_for(ModuleKind::Sampler).params;
        legacy_params.truncate(19);
        legacy_params[0] = 1.0; // old 2-entry enum: Loop
        legacy.nodes.push(SavedNode {
            id: 11,
            kind: SavedNodeKind::Module,
            name: "Sampler".to_string(),
            position: [320.0, 40.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "sampler".to_string(),
                params: legacy_params,
                channel_mask: u16::MAX,
                splitter_rules: Vec::new(),
                splitter_rest_enabled: false,
                splitter_names: Vec::new(),
                sequencer_steps: Vec::new(),
                wavetable: String::new(),
                fm_wavetables: Vec::new(),
                theme_color: None,
                sample: "C:/legacy/sample.wav".to_string(),
                samples: Vec::new(),
            }),
            output: None,
        });
        let (legacy_plan, warnings) = GraphPlan::from_saved_patch(&legacy);
        assert!(warnings.is_empty());
        let legacy_module = legacy_plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored legacy sampler");
        assert_eq!(legacy_module.state.sample, "C:/legacy/sample.wav");
        assert_eq!(legacy_module.state.samples[0], "C:/legacy/sample.wav");
        assert!(legacy_module.state.samples[1..]
            .iter()
            .all(String::is_empty));
        assert_eq!(legacy_module.state.params.len(), 24);
        assert!(
            (legacy_module.state.params[0] - 0.5).abs() < 1e-6,
            "old Loop mode must migrate to the 3-entry Loop index: {}",
            legacy_module.state.params[0]
        );

        // A version-14 patch with the removed "On notes" glide mode (normalized 0.5) migrates
        // to the 2-entry Glide On (1.0) mode.
        let mut glide_legacy = legacy.clone();
        glide_legacy.version = 14;
        if let Some(saved_module) = glide_legacy
            .nodes
            .iter_mut()
            .find_map(|node| node.module.as_mut())
        {
            saved_module.params = ModuleState::default_for(ModuleKind::Sampler).params;
            saved_module.params[15] = 0.5; // old On notes
        }
        let (glide_plan, warnings) = GraphPlan::from_saved_patch(&glide_legacy);
        assert!(warnings.is_empty());
        let glide_module = glide_plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored glide sampler");
        assert!(
            (glide_module.state.params[15] - 1.0).abs() < 1e-6,
            "old On notes glide must migrate to Glide On: {}",
            glide_module.state.params[15]
        );
    }

    #[test]
    fn granular_patch_v15_migrates_freeze_and_size_randomization_to_new_controls() {
        let mut legacy = GraphPlan::default_patch().to_saved_patch();
        legacy.version = 15;
        legacy.connections.clear();
        let defaults = ModuleState::default_for(ModuleKind::Granular).params;
        let mut old_params = defaults.clone();
        old_params.truncate(13);
        old_params[0] = 0.4; // grain size kept
        old_params[2] = 0.6; // position kept
        old_params[3] = 1.0; // old scan speed fast
        old_params[4] = 1.0; // old Freeze on
        old_params[8] = 0.4; // old Size randomization
        legacy.nodes.push(SavedNode {
            id: 12,
            kind: SavedNodeKind::Module,
            name: "Granular".to_string(),
            position: [320.0, 40.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "granular".to_string(),
                params: old_params,
                channel_mask: u16::MAX,
                splitter_rules: Vec::new(),
                splitter_rest_enabled: false,
                splitter_names: Vec::new(),
                sequencer_steps: Vec::new(),
                wavetable: String::new(),
                fm_wavetables: Vec::new(),
                theme_color: None,
                sample: "C:/legacy/granular.wav".to_string(),
                samples: Vec::new(),
            }),
            output: None,
        });
        let (plan, warnings) = GraphPlan::from_saved_patch(&legacy);
        assert!(warnings.is_empty(), "granular restore warnings: {warnings:?}");
        let restored = plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored granular");
        assert_eq!(restored.kind, ModuleKind::Granular);
        assert_eq!(restored.state.params.len(), 23);
        assert!((restored.state.params[0] - 0.4).abs() < 1e-6);
        assert!((restored.state.params[2] - 0.6).abs() < 1e-6);
        // Old Freeze stopped the scan: it migrates to Scan speed 0 instead of Phase align.
        assert!((restored.state.params[3] - defaults[3]).abs() < 1e-6);
        assert_eq!(restored.state.params[4], defaults[4]);
        assert!((restored.state.params[8] - defaults[8]).abs() < 1e-6);
        assert!((restored.state.params[13] - defaults[13]).abs() < 1e-6);
        assert!((restored.state.params[16] - defaults[16]).abs() < 1e-6);
        for index in 17..23 {
            assert!(
                (restored.state.params[index] - defaults[index]).abs() < 1e-6,
                "new Granular parameter {index} must default"
            );
        }
    }

    #[test]
    fn patch_v11_persists_sequencer_midi_cc_and_migrates_legacy_utility() {
        // Version 10 Utility had a single stereo phase-invert parameter (index 2) and no new
        // controls: it must load with both Ø L and Ø R enabled and the other controls defaulted.
        let mut legacy = GraphPlan::default_patch().to_saved_patch();
        legacy.version = 10;
        legacy.connections.clear();
        let mut old_params = ModuleState::default_for(ModuleKind::Utility).params;
        old_params.truncate(5);
        old_params[0] = 0.5; // gain
        old_params[1] = 0.75; // balance
        old_params[2] = 1.0; // old stereo phase invert
        old_params[3] = 1.0; // mono
        old_params[4] = 0.0; // mute
        legacy.nodes.push(SavedNode {
            id: 10,
            kind: SavedNodeKind::Module,
            name: "Utility".to_string(),
            position: [300.0, 100.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "utility".to_string(),
                params: old_params,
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
        });
        let (legacy_plan, warnings) = GraphPlan::from_saved_patch(&legacy);
        assert!(warnings.is_empty(), "legacy utility warnings: {warnings:?}");
        let restored = legacy_plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored utility");
        assert_eq!(restored.kind, ModuleKind::Utility);
        assert_eq!(restored.state.params.len(), 12);
        assert!((restored.state.params[0] - 0.5).abs() < 1e-6);
        assert!((restored.state.params[1] - 0.75).abs() < 1e-6);
        assert!(restored.state.params[2] >= 0.5, "Ø L migrated");
        assert!(restored.state.params[5] >= 0.5, "Ø R migrated from the old invert flag");
        assert!(restored.state.params[3] >= 0.5, "mono kept");
        assert!((restored.state.params[7] - 0.5).abs() < 1e-6, "width default 100 %");

        // Version 11 carries programmed sequencer steps and MIDI CC matrix assignments.
        let mut current = GraphPlan::default_patch().to_saved_patch();
        current.version = PATCH_FORMAT_VERSION;
        current.connections.clear();
        let seq_params = ModuleState::default_for(ModuleKind::StepSequencer).params;
        let mut steps = ModuleState::default_for(ModuleKind::StepSequencer).sequencer_steps.to_vec();
        steps[0] = 0.95;
        steps[63] = 0.05;
        current.nodes.push(SavedNode {
            id: 11,
            kind: SavedNodeKind::Module,
            name: "Step Sequencer".to_string(),
            position: [360.0, 120.0],
            bypass: false,
            plugin: None,
            mixer: None,
            module: Some(SavedModule {
                kind: "step_sequencer".to_string(),
                params: seq_params.clone(),
                channel_mask: u16::MAX,
                splitter_rules: Vec::new(),
                splitter_rest_enabled: false,
                splitter_names: Vec::new(),
                sequencer_steps: steps.clone(),
                wavetable: String::new(),
                fm_wavetables: Vec::new(),
                theme_color: None,
                sample: String::new(),
                samples: Vec::new(),
            }),
            output: None,
        });
        current.macro_assignments = vec![SavedMacroAssignment {
            id: 7,
            macro_id: midi_cc_source_id(74),
            node: 11,
            parameter: 2,
            min: 0.1,
            max: 0.9,
            curve: SavedMacroCurve::Linear,
            enabled: true,
        }];
        let (plan, warnings) = GraphPlan::from_saved_patch(&current);
        assert!(warnings.is_empty(), "v11 warnings: {warnings:?}");
        let module = plan
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                PlanKind::Module(module) => Some(module),
                _ => None,
            })
            .expect("restored sequencer");
        assert_eq!(module.kind, ModuleKind::StepSequencer);
        assert!((module.state.sequencer_steps[0] - 0.95).abs() < 1e-6);
        assert!((module.state.sequencer_steps[63] - 0.05).abs() < 1e-6);
        assert_eq!(plan.macro_assignments.len(), 1);
        assert_eq!(plan.macro_assignments[0].macro_id, midi_cc_source_id(74));
        let resaved = plan.to_saved_patch();
        assert_eq!(resaved.version, PATCH_FORMAT_VERSION);
        let resaved_module = resaved
            .nodes
            .iter()
            .find(|node| node.id == 11)
            .and_then(|node| node.module.as_ref())
            .expect("resaved module");
        assert_eq!(resaved_module.sequencer_steps.len(), MODULE_SEQUENCER_MAX_STEPS);
        assert_eq!(resaved.macro_assignments.len(), 1);
        assert_eq!(resaved.macro_assignments[0].macro_id, midi_cc_source_id(74));
    }

    #[test]
    fn midi_splitter_routes_notes_to_vst3_and_clap_synths_without_stuck_notes() {
        let (Some(sine_vst3), Some(sine_clap)) =
            (bundled_path("sine.vst3"), bundled_path("sine.clap"))
        else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 512);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);

        slot.shared()
            .request_add_module_at(ModuleKind::MidiSplitter, Some((300.0, 300.0)));
        slot.shared().request_add_plugin(sine_vst3);
        slot.shared().request_add_plugin(sine_clap);
        let graph = wait_graph(&slot, "splitter and synths", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 2
                && graph
                    .nodes
                    .iter()
                    .any(|node| node.kind == NodeKind::Module)
        });
        let splitter_id = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("splitter node")
            .id;
        let splitter_control = graph
            .nodes
            .iter()
            .find(|node| node.id == splitter_id)
            .and_then(|node| node.module.clone())
            .expect("splitter control");
        let vst3_id = node_id_by_format(&graph, "VST3");
        let clap_id = node_id_by_format(&graph, "CLAP");
        assert_eq!(graph.nodes.iter().find(|n| n.id == splitter_id).unwrap().midi_outputs, 5);

        // Rewire: Input MIDI -> splitter; out 0 -> sine.vst3, out 1 -> sine.clap;
        // both sine audio outputs -> Output (summed).
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: INPUT_NODE_ID,
                port: 0,
            },
            PortRef {
                node: splitter_id,
                port: 0,
            },
            PortType::Midi,
        );
        slot.shared().request_connect(
            PortRef {
                node: splitter_id,
                port: 0,
            },
            PortRef {
                node: vst3_id,
                port: 0,
            },
            PortType::Midi,
        );
        slot.shared().request_connect(
            PortRef {
                node: splitter_id,
                port: 1,
            },
            PortRef {
                node: clap_id,
                port: 0,
            },
            PortType::Midi,
        );
        for node in [vst3_id, clap_id] {
            slot.shared().request_connect(
                PortRef { node, port: 0 },
                PortRef {
                    node: OUTPUT_NODE_ID,
                    port: 0,
                },
                PortType::Audio,
            );
        }
        let graph = wait_graph(&slot, "splitter wired", |graph| {
            graph.connections.len() == 5
                && graph.connections.iter().any(|connection| {
                    connection.kind == PortType::Midi
                        && connection.from.node == splitter_id
                        && connection.from.port == 1
                        && connection.to.node == clap_id
                })
        });

        // Enable MIDI note playback and unity gain on both sine synths.
        for node in [vst3_id, clap_id] {
            let use_midi = param_index_titled(&graph, node, "Use MIDI");
            let gain = param_index_titled(&graph, node, "Gain");
            host_params.store(use_midi, 1.0, true);
            host_params.store(gain, 1.0, true);
        }
        let host_values = host_values_from(&host_params);
        const BLOCK: usize = 512;

        let render = |slot: &mut PluginSlot, midi: &[MidiEvent], blocks: usize| -> Vec<f32> {
            let mut peaks = Vec::with_capacity(blocks);
            for block_index in 0..blocks {
                slot.clear_midi_input();
                if block_index == 0 {
                    for &event in midi {
                        slot.push_midi_input(event);
                    }
                }
                let mut left = vec![0.0f32; BLOCK];
                let mut right = vec![0.0f32; BLOCK];
                let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
                let channels_slice: &mut [&mut [f32]] = &mut channels;
                assert_no_alloc::assert_no_alloc(|| {
                    slot.process_block(channels_slice, BLOCK, &host_values)
                });
                peaks.push(left.iter().fold(0.0f32, |max, value| max.max(value.abs())));
            }
            peaks
        };

        // Low note (48) goes to output 0 (sine.vst3) and is audible.
        let low_on = MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 48,
            velocity: 0.7,
            note_id: None,
        };
        let low_peaks = render(&mut slot, &[low_on], 16);
        assert!(
            low_peaks.iter().copied().fold(0.0f32, f32::max) > 0.05,
            "low note should play through sine.vst3: {low_peaks:?}"
        );
        let low_off = MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 48,
            velocity: 0.0,
            note_id: None,
        };
        let _ = render(&mut slot, &[low_off], 20);

        // High note (72) goes to output 1 (sine.clap) and is audible.
        let high_on = MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 72,
            velocity: 0.7,
            note_id: None,
        };
        let high_peaks = render(&mut slot, &[high_on], 16);
        assert!(
            high_peaks.iter().copied().fold(0.0f32, f32::max) > 0.05,
            "high note should play through sine.clap: {high_peaks:?}"
        );
        let high_off = MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 72,
            velocity: 0.0,
            note_id: None,
        };
        let _ = render(&mut slot, &[high_off], 20);

        // Hold a low note, change the rules while it is playing, then release it: the note-off
        // must still follow the original route (output 0) so no synth keeps a stuck note.
        let _ = render(&mut slot, &[low_on], 12);
        let mut new_state = splitter_control.state();
        new_state.splitter_rules[0].key_min = 60;
        new_state.splitter_rules[0].key_max = 127;
        new_state.splitter_rules[1].key_min = 0;
        new_state.splitter_rules[1].key_max = 127;
        slot.shared().request_set_module_state(splitter_id, new_state);
        assert!(
            wait_until(
                || splitter_control.splitter_rule(0).key_min == 60,
                Duration::from_secs(5)
            ),
            "splitter rule change was not applied live"
        );
        let _ = render(&mut slot, &[low_off], 24);
        let tail = render(&mut slot, &[], 12);
        let tail_peak = tail.iter().copied().fold(0.0f32, f32::max);
        assert!(
            tail_peak < 0.01,
            "no stuck note after rule change and note-off: tail peaks {tail:?}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn duplicating_module_and_mixer_copies_settings_and_is_undoable() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);

        // Module: Utility with a non-default Gain parameter.
        slot.shared()
            .request_add_module_at(ModuleKind::Utility, Some((320.0, 60.0)));
        let graph = wait_graph(&slot, "Utility added", |graph| graph.nodes.len() == 3);
        let original = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module)
            .expect("Utility node")
            .clone();
        slot.shared()
            .request_set_module_parameter(original.id, 1, 0.75);
        assert!(
            wait_until(
                || {
                    slot.shared()
                        .status()
                        .graph
                        .as_ref()
                        .and_then(|graph| {
                            graph
                                .nodes
                                .iter()
                                .find(|node| node.id == original.id)
                                .and_then(|node| node.module.clone())
                        })
                        .is_some_and(|control| (control.parameter(1) - 0.75).abs() < 1e-5)
                },
                Duration::from_secs(5)
            ),
            "Utility Gain parameter was not applied"
        );

        slot.shared().request_duplicate_node(original.id);
        let graph = wait_graph(&slot, "module duplicated", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Module)
                .count()
                == 2
        });
        let copy = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Module && node.id != original.id)
            .expect("duplicated module")
            .clone();
        assert_ne!(copy.id, original.id);
        assert_ne!(copy.name, original.name, "duplicated node needs a unique name");
        assert!(
            (copy.position.0 - original.position.0).abs() > 1.0
                || (copy.position.1 - original.position.1).abs() > 1.0,
            "duplicated node should sit next to the original: {:?} vs {:?}",
            copy.position,
            original.position
        );
        let copy_control = copy.module.clone().expect("duplicated module control");
        assert!(
            (copy_control.parameter(1) - 0.75).abs() < 1e-5,
            "duplicated module must copy its parameters: {}",
            copy_control.parameter(1)
        );
        let saved = slot.persisted_patch().snapshot();
        let saved_modules: Vec<_> = saved
            .nodes
            .iter()
            .filter(|node| node.kind == SavedNodeKind::Module)
            .collect();
        assert_eq!(saved_modules.len(), 2);
        let saved_copy = saved_modules
            .iter()
            .find(|node| node.id == copy.id)
            .expect("saved duplicate module");
        assert!(
            saved_copy
                .module
                .as_ref()
                .is_some_and(|module| module.params.first().is_some_and(|value| (*value - 0.75).abs() < 1e-5)),
            "duplicated module parameters were not persisted"
        );

        // Undo / redo the duplication.
        slot.shared().request_undo();
        let _ = wait_graph(&slot, "module duplicate undone", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Module)
                .count()
                == 1
        });
        slot.shared().request_redo();
        let graph = wait_graph(&slot, "module duplicate redone", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Module)
                .count()
                == 2
        });
        assert!(graph.nodes.iter().any(|node| node.id == copy.id));

        // Mixer: duplicate copies lane count and lane settings.
        slot.shared()
            .request_add_mixer_at(2, Some((640.0, 60.0)));
        let graph = wait_graph(&slot, "mixer added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Mixer)
        });
        let mixer = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer)
            .expect("mixer node")
            .clone();
        slot.shared().request_set_mixer_lane(
            mixer.id,
            0,
            MixerLaneSettings {
                gain: 0.5,
                pan: -0.25,
                mute: false,
                solo: false,
            },
        );
        assert!(
            wait_until(
                || {
                    slot.shared()
                        .status()
                        .graph
                        .as_ref()
                        .and_then(|graph| {
                            graph
                                .nodes
                                .iter()
                                .find(|node| node.id == mixer.id)
                                .and_then(|node| node.mixer.clone())
                        })
                        .is_some_and(|control| (control.lane(0).gain - 0.5).abs() < 1e-5)
                },
                Duration::from_secs(5)
            ),
            "mixer lane setting was not applied"
        );
        slot.shared().request_duplicate_node(mixer.id);
        let graph = wait_graph(&slot, "mixer duplicated", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Mixer)
                .count()
                == 2
        });
        let mixer_copy = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer && node.id != mixer.id)
            .expect("duplicated mixer")
            .clone();
        assert_ne!(mixer_copy.name, mixer.name);
        let mixer_control = mixer_copy.mixer.clone().expect("mixer control");
        assert_eq!(mixer_control.lane_count(), 2);
        let lane = mixer_control.lane(0);
        assert!((lane.gain - 0.5).abs() < 1e-5, "lane gain: {}", lane.gain);
        assert!((lane.pan + 0.25).abs() < 1e-5, "lane pan: {}", lane.pan);

        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn duplicating_a_plugin_copies_its_live_state_into_a_new_instance() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path.clone());
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_param = param_index(&graph, gain_id);

        // Simulate the audio thread acknowledging the loader's short pause request for live state
        // capture during duplication.
        let shared = Arc::clone(slot.shared());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let fake_audio = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                if shared.pause_requested.load(Ordering::Acquire) {
                    shared.audio_paused.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        host_params.store(gain_param, 0.75, true);
        let host_values = host_values_from(&host_params);
        for _ in 0..5 {
            let _ = process_peak(&mut slot, 64, 0.1, &host_values);
        }

        slot.shared().request_duplicate_node(gain_id);
        let graph = wait_graph(&slot, "plugin duplicated", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count()
                == 2
        });
        let copy = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin && node.id != gain_id)
            .expect("duplicated plugin node")
            .clone();
        assert_ne!(copy.id, gain_id);
        assert_ne!(copy.name, graph.nodes.iter().find(|n| n.id == gain_id).unwrap().name);
        assert_eq!(copy.plugin_path.as_ref(), Some(&gain_path));
        let copy_param = param_index_titled(&graph, copy.id, "Gain");
        let copy_value = graph.params[copy_param].current_value;
        assert!(
            (copy_value - 0.75).abs() < 0.02,
            "duplicated plugin should inherit the live Gain value 0.75, got {copy_value}"
        );
        let saved = slot.persisted_patch().snapshot();
        let plugin_states: Vec<_> = saved
            .nodes
            .iter()
            .filter(|node| node.kind == SavedNodeKind::Plugin)
            .filter_map(|node| node.plugin.as_ref()?.state.as_ref())
            .collect();
        assert_eq!(plugin_states.len(), 2, "both plugin nodes must persist state blobs");
        assert!(plugin_states.iter().all(|blob| !blob.trim().is_empty()));

        stop.store(true, Ordering::Release);
        fake_audio.join().expect("fake audio thread");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn audio_sidechain_tracks_audio_input_and_modulates_utility_gain() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 512);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Utility, Some((320.0, 80.0)));
        slot.shared()
            .request_add_module_at(ModuleKind::AudioSidechain, Some((320.0, 300.0)));
        let graph = wait_graph(&slot, "modules added", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Module).count() == 2
        });
        let utility = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Utility))
            .expect("utility node");
        let sidechain = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::AudioSidechain))
            .expect("sidechain node");
        let utility_id = utility.id;
        let sidechain_id = sidechain.id;
        let sidechain_control = sidechain.module.clone().expect("sidechain control");
        assert_eq!(sidechain.audio_inputs, vec![2]);
        assert!(sidechain.audio_outputs.is_empty());
        assert!(ModuleKind::AudioSidechain.is_modulator());

        // Audio chain: Input -> Utility -> Output, plus a sidechain branch Input -> Audio Sidechain.
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: utility_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: utility_id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: sidechain_id, port: 0 },
            PortType::Audio,
        );
        // Sidechain level drives Utility Gain (normalized 0..1, overriding its base 0 dB).
        let source_id = modulator_source_id(sidechain_id);
        slot.shared()
            .request_add_macro_assignment(source_id, utility_id, 1);
        let graph = wait_graph(&slot, "sidechain wired", |graph| {
            graph.connections.iter().any(|connection| {
                connection.from.node == INPUT_NODE_ID && connection.to.node == sidechain_id
            }) && graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.macro_id == source_id)
        });
        let _ = graph;

        let host_values = host_values_from(&host_params);
        // Feed 0.5 continuously: the follower rises near 0.5 and Utility gain becomes ~-24 dB.
        let mut peak = 0.0f32;
        for _ in 0..16 {
            peak = process_peak(&mut slot, 512, 0.5, &host_values);
            std::thread::sleep(Duration::from_millis(2));
        }
        let tracked = sidechain_control.modulation();
        assert!(
            (tracked - 0.5).abs() < 0.08,
            "sidechain should track the 0.5 input level, got {tracked}"
        );
        assert!(
            (0.015..=0.06).contains(&peak),
            "Utility gain should follow the sidechain modulation (~0.031 peak), got {peak}"
        );

        // Removing the sidechain audio input lets the envelope fall and the Utility gain close.
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: sidechain_id, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "sidechain disconnected", |graph| {
            !graph.connections.iter().any(|connection| {
                connection.from.node == INPUT_NODE_ID && connection.to.node == sidechain_id
            })
        });
        let mut quiet_peak = 0.0f32;
        for _ in 0..120 {
            quiet_peak = process_peak(&mut slot, 512, 0.5, &host_values);
            std::thread::sleep(Duration::from_millis(1));
        }
        let released = sidechain_control.modulation();
        assert!(
            released < 0.03,
            "sidechain should release to near zero without input, got {released}"
        );
        assert!(
            quiet_peak < 0.002,
            "Utility should be nearly muted after sidechain release, got {quiet_peak}"
        );
        // The sidechain module persists with its stable id and parameters.
        let saved = slot.persisted_patch().snapshot();
        let saved_sidechain = saved
            .nodes
            .iter()
            .find(|node| node.id == sidechain_id)
            .and_then(|node| node.module.as_ref())
            .expect("saved sidechain module");
        assert_eq!(saved_sidechain.kind, "audio_sidechain");
        assert_eq!(saved_sidechain.params.len(), 4);
        let json = serde_json::to_string(&saved).expect("serialize");
        let decoded: SavedPatch = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, saved);
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn mid_side_splitter_routes_named_mid_and_side_outputs() {
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::MidSideSplitter, Some((320.0, 80.0)));
        let graph = wait_graph(&slot, "mid/side splitter added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::MidSideSplitter))
        });
        let splitter = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::MidSideSplitter))
            .expect("mid/side splitter node");
        let splitter_id = splitter.id;
        assert!(splitter.name.contains("Mid/Side"));
        assert_eq!(splitter.audio_inputs, vec![2]);
        assert_eq!(splitter.audio_outputs, vec![2, 2]);
        assert_eq!(splitter.audio_input_names.len(), 1);
        assert!(matches!(
            splitter.audio_input_names[0].as_str(),
            "Stereo" | "Stéréo"
        ));
        assert_eq!(
            splitter.audio_output_names,
            vec!["Mid".to_string(), "Side".to_string()]
        );
        assert_eq!(splitter.midi_inputs, 0);
        assert_eq!(splitter.midi_outputs, 0);
        assert!(splitter.parameters.is_empty());

        // Audio chain: Input -> Mid/Side Splitter (Mid output) -> Output.
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: splitter_id, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: splitter_id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "mid output wired", |graph| {
            graph.connections.iter().any(|connection| {
                connection.from.node == splitter_id
                    && connection.from.port == 0
                    && connection.to.node == OUTPUT_NODE_ID
            })
        });

        let host_values = host_values_from(&host_params);
        let run_block = |slot: &mut PluginSlot, dry_l: f32, dry_r: f32| -> (Vec<f32>, Vec<f32>) {
            let mut left = vec![dry_l; 64];
            let mut right = vec![dry_r; 64];
            {
                let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
                let channels_slice: &mut [&mut [f32]] = &mut channels;
                assert_no_alloc::assert_no_alloc(|| {
                    slot.process_block(channels_slice, 64, &host_values)
                });
            }
            (left, right)
        };

        // L = 0.5, R = 0.25 => Mid = 0.75 on both channels of the Mid output (after the fade-in).
        let mut mid_l = Vec::new();
        let mut mid_r = Vec::new();
        for _ in 0..24 {
            (mid_l, mid_r) = run_block(&mut slot, 0.5, 0.25);
        }
        assert!(
            mid_l.iter().chain(mid_r.iter()).all(|sample| (sample - 0.75).abs() < 1e-4),
            "expected Mid = 0.75 on both channels, got {mid_l:?} / {mid_r:?}"
        );

        // Rewire the second output port: L = 0.5, R = 0.25 => Side = 0.25 on both channels.
        slot.shared().request_disconnect(
            PortRef { node: splitter_id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "mid output disconnected", |graph| {
            !graph.connections.iter().any(|connection| {
                connection.from.node == splitter_id
                    && connection.from.port == 0
                    && connection.to.node == OUTPUT_NODE_ID
            })
        });
        slot.shared().request_connect(
            PortRef { node: splitter_id, port: 1 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "side output wired", |graph| {
            graph.connections.iter().any(|connection| {
                connection.from.node == splitter_id
                    && connection.from.port == 1
                    && connection.to.node == OUTPUT_NODE_ID
            })
        });
        let mut side_l = Vec::new();
        let mut side_r = Vec::new();
        for _ in 0..24 {
            (side_l, side_r) = run_block(&mut slot, 0.5, 0.25);
        }
        assert!(
            side_l.iter().chain(side_r.iter()).all(|sample| (sample - 0.25).abs() < 1e-4),
            "expected Side = 0.25 on both channels, got {side_l:?} / {side_r:?}"
        );

        // The module persists with its stable id and no parameters.
        let saved = slot.persisted_patch().snapshot();
        let saved_splitter = saved
            .nodes
            .iter()
            .find(|node| node.id == splitter_id)
            .and_then(|node| node.module.as_ref())
            .expect("saved mid/side splitter module");
        assert_eq!(saved_splitter.kind, "mid_side_splitter");
        assert!(saved_splitter.params.is_empty());
        let json = serde_json::to_string(&saved).expect("serialize");
        let decoded: SavedPatch = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, saved);
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn wavetable_generator_routes_midi_to_stereo_audio_and_exposes_all_parameters() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Wavetable, Some((320.0, 120.0)));
        let graph = wait_graph(&slot, "wavetable module added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::Wavetable))
        });
        let node = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Wavetable))
            .expect("wavetable node")
            .clone();
        assert!(node.audio_inputs.is_empty());
        assert_eq!(node.audio_outputs, vec![2]);
        assert_eq!(node.midi_inputs, 1);
        assert_eq!(node.midi_outputs, 0);
        assert_eq!(node.parameters.len(), ModuleKind::Wavetable.parameters().len());
        for descriptor in ModuleKind::Wavetable.parameters() {
            assert!(node
                .parameters
                .iter()
                .any(|param| param.id == descriptor.id));
        }
        let control = node.module.clone().expect("wavetable control");
        assert_eq!(
            control.wavetable_path(),
            host_core::wavetable::DEFAULT_WAVETABLE_KEY
        );
        assert_eq!(
            graph
                .params
                .iter()
                .filter(|entry| entry.node_id == Some(node.id))
                .count(),
            ModuleKind::Wavetable.parameters().len()
        );

        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: node.id, port: 0 },
            PortType::Midi,
        );
        slot.shared().request_connect(
            PortRef { node: node.id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "wavetable wired", |graph| {
            graph.connections.len() == 2
        });

        // Every parameter can be assigned from a matrix source (here MIDI CC 1 on WT position).
        let cc_source = midi_cc_source_id(1);
        slot.shared()
            .request_add_macro_assignment(cc_source, node.id, 5);
        let _ = wait_graph(&slot, "wavetable matrix assignment", |graph| {
            graph.macro_assignments.iter().any(|assignment| {
                assignment.macro_id == cc_source
                    && assignment.node == node.id
                    && assignment.parameter == 5
            })
        });

        let host_values = host_values_from(&host);
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.8,
            note_id: None,
        });
        let mut peak = 0.0f32;
        for _ in 0..6 {
            peak = peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(peak > 0.005, "wavetable generator produced silence: {peak}");

        // Selecting another wavetable rebuilds the processor without touching the audio thread.
        let mut new_state = control.state();
        new_state.wavetable = "Basic/Triangle.wt".to_string();
        control.set_state(&new_state);
        slot.shared().request_set_module_state(node.id, new_state);
        assert!(
            wait_until(
                || {
                    slot.shared()
                        .status()
                        .graph
                        .and_then(|graph| {
                            graph
                                .nodes
                                .iter()
                                .find(|entry| entry.id == node.id)
                                .and_then(|entry| entry.module.clone())
                        })
                        .is_some_and(|control| {
                            control.wavetable_path() == "Basic/Triangle.wt"
                                && control
                                    .loaded_wavetable()
                                    .is_some_and(|table| table.wave_size() == 1024)
                        })
                },
                Duration::from_secs(5)
            ),
            "wavetable selection did not reload the table"
        );
        let saved = slot.persisted_patch().snapshot();
        let saved_module = saved
            .nodes
            .iter()
            .find(|entry| entry.id == node.id)
            .and_then(|entry| entry.module.as_ref())
            .expect("saved wavetable module");
        assert_eq!(saved_module.wavetable, "Basic/Triangle.wt");
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn fm_wavetable_change_hot_swaps_without_rebuild_and_keeps_held_voice() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::FmSynth, Some((320.0, 120.0)));
        let graph = wait_graph(&slot, "fm synth module added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::FmSynth))
        });
        let node = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::FmSynth))
            .expect("fm synth node")
            .clone();
        let control = node.module.clone().expect("fm synth control");

        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: node.id, port: 0 },
            PortType::Midi,
        );
        slot.shared().request_connect(
            PortRef { node: node.id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let graph = wait_graph(&slot, "fm synth wired", |graph| {
            graph.connections.len() == 2
        });
        let generation = graph.generation;

        let host_values = host_values_from(&host);
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 1.0,
            note_id: None,
        });
        let mut initial_peak = 0.0f32;
        for _ in 0..4 {
            initial_peak = initial_peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            initial_peak > 0.02,
            "fm synth should produce sound before wavetable change: {initial_peak}"
        );
        slot.clear_midi_input();
        let before = control
            .loaded_fm_wavetable(0)
            .expect("initial fm operator wavetable preview");

        // Selecting another wavetable must hot-swap the bank on the loader thread, not rebuild
        // the graph (which would reset all built-in module voices).
        let mut new_state = control.state();
        new_state.fm_wavetables[0] = "Basic/Triangle.wt".to_string();
        control.set_state(&new_state);
        slot.shared().request_set_module_state(node.id, new_state);
        assert!(
            wait_until(
                || control.loaded_fm_wavetable(0).is_some_and(|table| {
                    !Arc::ptr_eq(&table, &before)
                }),
                Duration::from_secs(5)
            ),
            "fm operator wavetable selection did not publish the new table"
        );
        assert_eq!(
            slot.shared()
                .status()
                .graph
                .as_ref()
                .map(|graph| graph.generation),
            Some(generation),
            "fm wavetable selection must not rebuild the audio graph"
        );

        // The note was held (no new NoteOn): a graph rebuild would have reset the voice to
        // silence, while the hot-swapped bank kept the FM voice playing.
        let mut continued_peak = 0.0f32;
        for _ in 0..4 {
            continued_peak = continued_peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            continued_peak > 0.02,
            "held FM voice must continue across wavetable hot-swap: {continued_peak}"
        );

        let swapped = control
            .loaded_fm_wavetable(0)
            .expect("swapped fm operator wavetable preview");
        let saved = slot.persisted_patch().snapshot();
        let saved_module = saved
            .nodes
            .iter()
            .find(|entry| entry.id == node.id)
            .and_then(|entry| entry.module.as_ref())
            .expect("saved fm synth module");
        assert_eq!(saved_module.fm_wavetables[0], "Basic/Triangle.wt");

        // Undoing the selection hot-swaps the previous wavetable back without rebuilding.
        slot.shared().request_undo();
        let default_key = host_core::wavetable::DEFAULT_WAVETABLE_KEY;
        assert!(
            wait_until(
                || {
                    let saved = slot.persisted_patch().snapshot();
                    saved
                        .nodes
                        .iter()
                        .find(|entry| entry.id == node.id)
                        .and_then(|entry| entry.module.as_ref())
                        .is_some_and(|module| module.fm_wavetables.first().is_some_and(|key| key == default_key))
                        && control.loaded_fm_wavetable(0).is_some_and(|table| {
                            !Arc::ptr_eq(&table, &swapped)
                        })
                },
                Duration::from_secs(5)
            ),
            "undoing the wavetable selection did not hot-swap the previous table"
        );
        assert_eq!(
            slot.shared()
                .status()
                .graph
                .as_ref()
                .map(|graph| graph.generation),
            Some(generation),
            "undoing an FM wavetable selection must not rebuild the audio graph"
        );
        let mut undo_peak = 0.0f32;
        for _ in 0..4 {
            undo_peak = undo_peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            undo_peak > 0.02,
            "held FM voice must continue across wavetable undo: {undo_peak}"
        );

        // An unrelated graph rebuild with unchanged FM keys must reuse the cached bank.
        let current = control
            .loaded_fm_wavetable(0)
            .expect("current fm operator wavetable preview");
        slot.shared()
            .request_add_module_at(ModuleKind::Lfo, Some((620.0, 120.0)));
        let rebuilt = wait_graph(&slot, "unrelated rebuild", |graph| {
            graph.nodes.len() == 4
        });
        assert!(rebuilt.generation > generation);
        let cached = control
            .loaded_fm_wavetable(0)
            .expect("cached fm operator wavetable preview");
        assert!(
            Arc::ptr_eq(&current, &cached),
            "an unrelated rebuild must reuse the loaded FM wavetable bank"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn unconnected_modulators_and_wavetable_receive_daw_midi_and_sound() {
        // Reproduces a patch with Wavetable Level driven by an ADSR whose MIDI input is not wired:
        // built-in modules with MIDI inputs fall back to the DAW MIDI stream from Input.
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_module_at(ModuleKind::Wavetable, Some((320.0, 120.0)));
        slot.shared().request_add_module_at(ModuleKind::Envelope, Some((620.0, 120.0)));
        let graph = wait_graph(&slot, "wavetable + envelope added", |graph| {
            graph.nodes.iter().filter(|node| node.kind == NodeKind::Module).count() == 2
        });
        let wavetable = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Wavetable))
            .expect("wavetable node")
            .clone();
        let envelope = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Envelope))
            .expect("envelope node")
            .clone();
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: wavetable.id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot.shared().request_connect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: wavetable.id, port: 0 },
            PortType::Midi,
        );
        let _ = wait_graph(&slot, "wavetable wired", |graph| graph.connections.len() == 2);
        slot.shared().request_add_macro_assignment(
            modulator_source_id(envelope.id),
            wavetable.id,
            3, // Level
        );
        let _ = wait_graph(&slot, "envelope drives level", |graph| {
            graph.macro_assignments.iter().any(|assignment| {
                assignment.macro_id == modulator_source_id(envelope.id)
                    && assignment.node == wavetable.id
                    && assignment.parameter == 3
            })
        });

        let host_values = host_values_from(&host);
        let send_note = |slot: &mut PluginSlot, key: u8| {
            slot.clear_midi_input();
            slot.push_midi_input(MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.9,
                note_id: None,
            });
        };
        send_note(&mut slot, 60);
        let mut peak = 0.0f32;
        for block in 0..320 {
            if block > 0 {
                slot.clear_midi_input();
            }
            peak = peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            peak > 0.005,
            "unconnected ADSR must still trigger from DAW MIDI and unlock Wavetable Level: peak {peak}"
        );

        // Polyphony: add two more notes while the first is held and still get sound.
        send_note(&mut slot, 64);
        send_note(&mut slot, 67);
        let mut chord_peak = 0.0f32;
        for block in 0..80 {
            if block > 0 {
                slot.clear_midi_input();
            }
            chord_peak = chord_peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(chord_peak > 0.005, "polyphonic chord should keep sounding: {chord_peak}");

        // Even without any explicit MIDI cable, a Wavetable receives the DAW MIDI stream.
        let host2 = Arc::new(HostParamState::new());
        let mut slot2 = PluginSlot::new(Arc::clone(&host2), noop_edit());
        slot2.activate(48_000.0, 64);
        let _ = wait_graph(&slot2, "default graph", |graph| graph.nodes.len() == 2);
        slot2.shared().request_add_module_at(ModuleKind::Wavetable, Some((320.0, 120.0)));
        let graph = wait_graph(&slot2, "wavetable added", |graph| {
            graph.nodes.iter().any(|node| node.module_kind == Some(ModuleKind::Wavetable))
        });
        let wavetable2 = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Wavetable))
            .expect("wavetable node")
            .clone();
        slot2.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        slot2.shared().request_connect(
            PortRef { node: wavetable2.id, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        let _ = wait_graph(&slot2, "wavetable audio wired", |graph| {
            graph.connections.len() == 1
                && graph.connections.iter().any(|connection| {
                    connection.kind == PortType::Audio && connection.from.node == wavetable2.id
                })
        });
        let host_values2 = host_values_from(&host2);
        slot2.clear_midi_input();
        slot2.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.9,
            note_id: None,
        });
        let mut implicit_peak = 0.0f32;
        for _ in 0..4 {
            implicit_peak = implicit_peak.max(process_peak(&mut slot2, 64, 0.0, &host_values2));
        }
        assert!(
            implicit_peak > 0.005,
            "Wavetable without a MIDI cable should still play from DAW MIDI: {implicit_peak}"
        );
        slot.deactivate();
        slot2.deactivate();
        drop(slot);
        drop(slot2);
    }

    #[test]
    fn sampler_plays_loaded_wav_from_daw_midi_without_explicit_midi_cable() {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("slot-sampler-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let sample_path = dir.join("tone.wav");
        let frames = 4_800usize;
        let left: Vec<f32> = (0..frames)
            .map(|index| (std::f32::consts::TAU * 440.0 * index as f32 / 48_000.0).sin() * 0.6)
            .collect();
        let right = left.clone();
        let buffer = host_core::sample::SampleBuffer::from_stereo(left, right, 48_000.0, "tone");
        host_core::sample::write_wav_file(&sample_path, &buffer).expect("write sample");
        let key = sample_path.to_string_lossy().into_owned();

        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Sampler, Some((320.0, 120.0)));
        let graph = wait_graph(&slot, "sampler added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::Sampler))
        });
        let sampler = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Sampler))
            .expect("sampler node")
            .clone();
        let control = sampler.module.clone().expect("sampler control");
        let mut state = control.state();
        state.sample = key.clone();
        slot.shared().request_set_module_state(sampler.id, state);
        let graph = wait_graph(&slot, "sampler sample loaded", |graph| {
            graph.nodes.iter().any(|node| {
                node.id == sampler.id
                    && node
                        .module
                        .as_ref()
                        .is_some_and(|control| control.sample_path() == key)
                    && node
                        .module
                        .as_ref()
                        .is_some_and(|control| {
                            control.loaded_sample().is_some_and(|sample| !sample.is_empty())
                        })
            })
        });
        assert!(
            control
                .loaded_sample()
                .is_some_and(|sample| sample.frames() == frames),
            "sample preview should be loaded after the state update"
        );
        let _ = graph;
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: sampler.id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "sampler audio wired", |graph| {
            graph.connections.len() == 1
                && graph.connections.iter().any(|connection| {
                    connection.kind == PortType::Audio && connection.from.node == sampler.id
                })
        });
        let host_values = host_values_from(&host);
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 0.9,
            note_id: None,
        });
        let mut peak = 0.0f32;
        for _ in 0..12 {
            peak = peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            peak > 0.005,
            "Sampler should play the loaded WAV from DAW MIDI without a MIDI cable: {peak}"
        );
        slot.deactivate();
        drop(slot);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_plugin_uses_the_scanned_plugin_class_id() {
        let Some(vst3_path) = bundled_path("gain.vst3") else {
            return;
        };
        let gain_id = host_core::list_vst3_classes(&vst3_path)
            .expect("list gain classes")
            .into_iter()
            .find(|class| class.is_audio_module())
            .expect("gain audio module class")
            .cid_hex();
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin_with_id(
            vst3_path.clone(),
            gain_id.clone(),
            Some((300.0, 80.0)),
        );
        let graph = wait_graph(&slot, "gain added by id", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.kind == NodeKind::Plugin)
        });
        let node = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin)
            .expect("gain node");
        assert_eq!(node.plugin_id.as_deref(), Some(gain_id.as_str()));
        assert_eq!(node.name, "Gain");

        // An unknown class id is rejected instead of loading another class of the module.
        slot.shared().request_add_plugin_with_id(
            vst3_path,
            "00000000-0000-0000-0000-000000000000".to_string(),
            Some((520.0, 80.0)),
        );
        assert!(
            wait_until(
                || slot
                    .shared()
                    .status()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("not found")),
                Duration::from_secs(5)
            ),
            "unknown class id should report an explicit error"
        );
        let graph = slot.shared().status().graph.expect("graph after failed add");
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Plugin)
                .count(),
            1,
            "the failed add must not leave an extra plugin node"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn granular_synth_plays_from_daw_midi_without_explicit_midi_cable() {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("slot-granular-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let sample_path = dir.join("grains.wav");
        let frames = 24_000usize;
        let left: Vec<f32> = (0..frames)
            .map(|index| (std::f32::consts::TAU * 220.0 * index as f32 / 48_000.0).sin() * 0.6)
            .collect();
        let right = left.clone();
        let buffer = host_core::sample::SampleBuffer::from_stereo(left, right, 48_000.0, "grains");
        host_core::sample::write_wav_file(&sample_path, &buffer).expect("write sample");
        let key = sample_path.to_string_lossy().into_owned();

        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Granular, Some((320.0, 120.0)));
        let graph = wait_graph(&slot, "granular added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::Granular))
        });
        let granular = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Granular))
            .expect("granular node")
            .clone();
        let control = granular.module.clone().expect("granular control");
        let mut state = control.state();
        state.sample = key.clone();
        slot.shared().request_set_module_state(granular.id, state);
        let _ = wait_graph(&slot, "granular sample loaded", |graph| {
            graph.nodes.iter().any(|node| {
                node.id == granular.id
                    && node
                        .module
                        .as_ref()
                        .is_some_and(|control| control.sample_path() == key)
                    && node.module.as_ref().is_some_and(|control| {
                        control.loaded_sample().is_some_and(|sample| !sample.is_empty())
                    })
            })
        });
        slot.shared().request_disconnect(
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
        slot.shared().request_connect(
            PortRef {
                node: granular.id,
                port: 0,
            },
            PortRef {
                node: OUTPUT_NODE_ID,
                port: 0,
            },
            PortType::Audio,
        );
        let _ = wait_graph(&slot, "granular audio wired", |graph| {
            graph.connections.len() == 1
                && graph.connections.iter().any(|connection| {
                    connection.kind == PortType::Audio && connection.from.node == granular.id
                })
        });
        let host_values = host_values_from(&host);
        // No MIDI note: the granular synth is silent.
        let silent = process_peak(&mut slot, 64, 0.0, &host_values);
        assert!(silent < 1e-5, "granular synth should be silent without MIDI: {silent}");
        // DAW MIDI note (no explicit MIDI cable): grains are spawned and sound.
        slot.clear_midi_input();
        slot.push_midi_input(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 64,
            velocity: 0.9,
            note_id: None,
        });
        let mut peak = 0.0f32;
        for _ in 0..16 {
            peak = peak.max(process_peak(&mut slot, 64, 0.0, &host_values));
        }
        assert!(
            peak > 0.005,
            "Granular should play grains from DAW MIDI without a MIDI cable: {peak}"
        );
        slot.deactivate();
        drop(slot);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_plugin_preserves_existing_module_and_new_plugin_parameters() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared()
            .request_add_module_at(ModuleKind::Granular, Some((320.0, 120.0)));
        let graph = wait_graph(&slot, "granular added", |graph| {
            graph
                .nodes
                .iter()
                .any(|node| node.module_kind == Some(ModuleKind::Granular))
        });
        let granular = graph
            .nodes
            .iter()
            .find(|node| node.module_kind == Some(ModuleKind::Granular))
            .expect("granular node")
            .clone();
        let control = granular.module.clone().expect("granular control");
        let defaults = ModuleState::default_for(ModuleKind::Granular).params;

        // Simulate parameter edits made through the UI (module value + generic host slot sync).
        // Before any plugin exists, Granular occupies host slots 0..23.
        for (parameter, value) in [(1u32, 0.25f32), (3, 0.7), (18, 0.2)] {
            slot.shared()
                .request_set_module_parameter(granular.id, parameter, value);
            assert!(wait_until(
                || (control.parameter(parameter) - value).abs() < 1e-4,
                Duration::from_secs(5)
            ));
            host.store(parameter as usize - 1, value, true);
        }
        let expected = control.state().params.clone();
        assert_eq!(expected.len(), defaults.len());

        // Adding a plugin puts its exposed parameters before the module parameters, shifting
        // Granular to different generic host slots.
        slot.shared()
            .request_add_plugin_at(gain_path, Some((40.0, 300.0)));
        let after = wait_graph(&slot, "gain added", |graph| {
            graph.nodes.len() == 4
                && graph.nodes.iter().any(|node| node.kind == NodeKind::Plugin)
        });

        // Every Granular parameter must keep its value despite the host slot shift.
        let restored = control.state().params;
        for (index, (actual, wanted)) in restored.iter().zip(expected.iter()).enumerate() {
            assert!(
                (actual - wanted).abs() < 1e-5,
                "Granular parameter {} changed after adding a plugin: {actual} vs {wanted}",
                index + 1
            );
        }
        for descriptor in ModuleKind::Granular.parameters() {
            if let Some(info) = after.params.iter().find(|info| {
                info.node_id == Some(granular.id) && info.hosted_id == Some(descriptor.id)
            }) {
                assert!(
                    (info.current_value as f32 - expected[descriptor.id as usize - 1]).abs()
                        < 1e-4,
                    "exposed Granular parameter {} must report the preserved value",
                    descriptor.id
                );
            }
        }

        // The newly loaded plugin must start from its own defaults, not from the stale generic
        // host value left in slot 0 by the old Granular parameter layout.
        let gain_id = after
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Plugin)
            .expect("gain node")
            .id;
        let gain_params: Vec<_> = after
            .params
            .iter()
            .filter(|info| info.node_id == Some(gain_id) && info.hosted_id.is_some())
            .collect();
        assert!(!gain_params.is_empty(), "gain plugin must expose parameters");
        for info in gain_params {
            assert!(
                (info.current_value - info.default_normalized).abs() < 1e-3,
                "new plugin parameter {} must keep its default ({}), got {}",
                info.title,
                info.default_normalized,
                info.current_value
            );
        }
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn disabling_macro_resends_generic_host_value_to_plugin() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain = macro_param_id(&graph, gain_id, "Gain");
        let gain_slot = param_index(&graph, gain_id);
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        for (from, to) in [(INPUT_NODE_ID, gain_id), (gain_id, OUTPUT_NODE_ID)] {
            slot.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                PortType::Audio,
            );
        }
        let _ = wait_graph(&slot, "gain wired", |graph| {
            graph
                .connections
                .iter()
                .any(|connection| connection.to.node == OUTPUT_NODE_ID)
        });

        // Baseline: host generic parameter drives Gain to 0.25.
        host_params.store(gain_slot, 0.25, true);
        let host_values = host_values_from(&host_params);
        let mut baseline = 0.0f32;
        for _ in 0..80 {
            baseline = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected_low = 0.1f32 * 0.061307;
        assert!(
            (baseline - expected_low).abs() < 2e-3,
            "host parameter 0.25 should set gain to 0.061307: got {baseline}"
        );

        // Macro 1 overrides Gain with a constant 0.75.
        slot.shared().request_add_macro_assignment(1, gain_id, gain);
        let graph = wait_graph(&slot, "macro assignment added", |graph| {
            graph.macro_assignments.len() == 1
        });
        let assignment_id = graph.macro_assignments[0].id;
        let mut forced = graph.macro_assignments[0].clone();
        forced.min = 0.75;
        forced.max = 0.75;
        slot.shared().request_update_macro_assignment(forced);
        let _ = wait_graph(&slot, "macro range applied", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.id == assignment_id
                    && (assignment.min - 0.75).abs() < 1e-6)
        });
        let mut driven = 0.0f32;
        for _ in 0..80 {
            driven = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected_high = 0.1f32 * 7.468619;
        assert!(
            (driven - expected_high).abs() < 3e-2,
            "active macro should drive Gain to 0.75: got {driven}"
        );

        // Disabling the assignment must restore the generic host value (0.25), even though the
        // host value itself did not change while the macro was overriding it.
        let current = slot.shared().status().graph.unwrap();
        let mut disabled = current
            .macro_assignments
            .iter()
            .find(|assignment| assignment.id == assignment_id)
            .unwrap()
            .clone();
        disabled.enabled = false;
        slot.shared().request_update_macro_assignment(disabled);
        let _ = wait_graph(&slot, "assignment disabled", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.id == assignment_id && !assignment.enabled)
        });
        let mut restored = 0.0f32;
        for _ in 0..80 {
            restored = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        assert!(
            (restored - expected_low).abs() < 2e-3,
            "disabling the macro must restore the host value 0.25 (got {restored}, expected {expected_low})"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn host_parameter_changes_made_while_bypassed_apply_after_unbypass() {
        let Some(gain_path) = bundled_path("gain.vst3") else {
            return;
        };
        let host_params = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host_params), noop_edit());
        slot.activate(48_000.0, 64);
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        slot.shared().request_add_plugin(gain_path);
        let graph = wait_graph(&slot, "gain added", |graph| graph.nodes.len() == 3);
        let gain_id = node_id_by_format(&graph, "VST3");
        let gain_slot = param_index(&graph, gain_id);
        slot.shared().request_disconnect(
            PortRef { node: INPUT_NODE_ID, port: 0 },
            PortRef { node: OUTPUT_NODE_ID, port: 0 },
            PortType::Audio,
        );
        for (from, to) in [(INPUT_NODE_ID, gain_id), (gain_id, OUTPUT_NODE_ID)] {
            slot.shared().request_connect(
                PortRef { node: from, port: 0 },
                PortRef { node: to, port: 0 },
                PortType::Audio,
            );
        }
        let _ = wait_graph(&slot, "gain wired", |graph| {
            graph
                .connections
                .iter()
                .any(|connection| connection.to.node == OUTPUT_NODE_ID)
        });

        host_params.store(gain_slot, 0.25, true);
        let host_values = host_values_from(&host_params);
        let mut peak = 0.0f32;
        for _ in 0..80 {
            peak = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected_low = 0.1f32 * 0.061307;
        assert!(
            (peak - expected_low).abs() < 2e-3,
            "initial host value 0.25 should attenuate the plugin: got {peak}"
        );

        // Bypass the node, change the generic host parameter while bypassed, then unbypass.
        slot.shared().request_set_bypass(gain_id, true);
        let _ = wait_graph(&slot, "node bypassed", |graph| {
            graph.nodes.iter().any(|node| node.id == gain_id && node.bypass)
        });
        host_params.store(gain_slot, 0.75, true);
        let host_values = host_values_from(&host_params);
        let mut dry = 0.0f32;
        for _ in 0..8 {
            dry = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        assert!(
            (dry - 0.1).abs() < 2e-3,
            "bypassed node should pass dry audio: got {dry}"
        );
        slot.shared().request_set_bypass(gain_id, false);
        let _ = wait_graph(&slot, "node unbypassed", |graph| {
            graph.nodes.iter().any(|node| node.id == gain_id && !node.bypass)
        });
        let mut restored = 0.0f32;
        for _ in 0..80 {
            restored = process_peak(&mut slot, 64, 0.1, &host_values);
        }
        let expected_high = 0.1f32 * 7.468619;
        assert!(
            (restored - expected_high).abs() < 3e-2,
            "host value changed while bypassed (0.75) must apply after unbypass: got {restored}, expected {expected_high}"
        );
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn hostile_patch_node_ids_are_sanitized() {
        let mixer_node = |id: NodeId, name: &str| SavedNode {
            id,
            kind: SavedNodeKind::Mixer,
            name: name.to_string(),
            position: [0.0, 0.0],
            bypass: false,
            plugin: None,
            mixer: Some(SavedMixerNode {
                lanes: 1,
                settings: Vec::new(),
            }),
            module: None,
            output: None,
        };
        let saved = SavedPatch {
            version: PATCH_FORMAT_VERSION,
            title: "Hostile".to_string(),
            nodes: vec![
                mixer_node(0, "Zero"),
                mixer_node(u32::MAX, "Max"),
                mixer_node(5, "Ok"),
            ],
            connections: Vec::new(),
            host_params_touched: 0,
            host_params_values: Vec::new(),
            macros: Vec::new(),
            macro_assignments: Vec::new(),
            next_macro_id: 0,
            next_macro_assignment_id: 0,
        };
        let (mut plan, warnings) = GraphPlan::from_saved_patch(&saved);
        assert!(plan.nodes.iter().all(|node| node.id != 0 && node.id != u32::MAX));
        assert!(plan.nodes.iter().any(|node| node.id == 5));
        assert!(!warnings.is_empty());
        let existing: Vec<NodeId> = plan.nodes.iter().map(|node| node.id).collect();
        let new_id = plan.allocate_id().expect("free node id");
        assert!(!existing.contains(&new_id));
    }

    #[test]
    fn macro_pool_router_retired_values_are_reclaimed_when_no_reader_is_active() {
        let router = MacroPoolRouter::new();
        // No store() callback in flight: retired values are dropped immediately.
        router.retire(vec![Arc::new(AtomicU32::new(0))]);
        assert!(router
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());
        // Simulate a store() callback that loaded the old pointer before rerouting.
        router.active_readers.store(1, Ordering::SeqCst);
        router.retire(vec![Arc::new(AtomicU32::new(0))]);
        assert_eq!(
            router
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1
        );
        // Once the reader left, the next retire pass reclaims the list.
        router.active_readers.store(0, Ordering::SeqCst);
        router.retire(Vec::new());
        assert!(router
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());
    }

    #[test]
    fn mixer_lane_parameters_are_exposed_as_macros_and_host_params() {
        let host = Arc::new(HostParamState::new());
        let mut slot = PluginSlot::new(Arc::clone(&host), noop_edit());
        slot.activate(48_000.0, 64);
        let shared = Arc::clone(slot.shared());
        let _ = wait_graph(&slot, "default graph", |graph| graph.nodes.len() == 2);
        shared.request_add_mixer(2);
        let graph = wait_graph(&slot, "mixer added", |graph| {
            graph.nodes.iter().any(|node| node.kind == NodeKind::Mixer)
        });
        let mixer = graph
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Mixer)
            .expect("mixer node");
        assert!(mixer.mixer.is_some());
        assert_eq!(
            mixer.parameters.len(),
            2 * 4,
            "each mixer lane exposes Gain, Pan, Mute and Solo"
        );
        let gain_id = mixer_parameter_id(0, MixerParamKind::Gain);
        let gain = mixer
            .parameters
            .iter()
            .find(|param| param.id == gain_id)
            .expect("lane 0 gain parameter");
        assert!(gain.title.contains("Gain"), "title: {}", gain.title);
        assert_eq!(gain.units, "dB");
        assert!((gain.default_normalized - 0.5).abs() < 1e-6);
        let solo_id = mixer_parameter_id(1, MixerParamKind::Solo);
        assert!(mixer.parameters.iter().any(|param| param.id == solo_id));

        // Mixer parameters take the remaining generic host slots when plugins/modules did not.
        let exposed: Vec<_> = graph
            .params
            .iter()
            .filter(|param| param.node_id == Some(mixer.id))
            .collect();
        assert_eq!(exposed.len(), 8);
        assert!(exposed
            .iter()
            .any(|param| param.hosted_id == Some(gain_id) && param.index < EXPOSED_PARAMETER_COUNT));

        // Macro assignments can target mixer parameters and survive a graph rebuild.
        shared.request_add_macro_assignment(1, mixer.id, gain_id);
        let graph = wait_graph(&slot, "macro assigned to mixer", |graph| {
            graph
                .macro_assignments
                .iter()
                .any(|assignment| assignment.node == mixer.id && assignment.parameter == gain_id)
        });
        assert_eq!(graph.macro_assignments.len(), 1);
        // Another rebuild (e.g. renaming) keeps the mixer parameter exposed and assignment valid.
        shared.request_add_mixer(1);
        let graph = wait_graph(&slot, "second mixer added", |graph| {
            graph
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Mixer)
                .count()
                == 2
        });
        assert!(graph
            .macro_assignments
            .iter()
            .any(|assignment| assignment.node == mixer.id && assignment.parameter == gain_id));
        assert!(graph
            .nodes
            .iter()
            .find(|node| node.id == mixer.id)
            .is_some_and(|node| node.parameters.len() == 8));
        slot.deactivate();
        drop(slot);
    }

    #[test]
    fn graph_plan_id_allocators_skip_used_ids() {
        let mut plan = GraphPlan::default_patch();
        plan.next_id = 3;
        assert_eq!(plan.allocate_id(), Some(3));
        assert_eq!(plan.allocate_id(), Some(4));
        // Point next_id at an existing node id: the allocator skips it instead of duplicating.
        plan.next_id = INPUT_NODE_ID;
        let allocated = plan.allocate_id().expect("free node id");
        assert_ne!(allocated, INPUT_NODE_ID);
        assert_ne!(allocated, OUTPUT_NODE_ID);
        assert_eq!(plan.allocate_id(), Some(allocated + 1));
        // Macro ids skip existing ones too.
        plan.macros.push(MacroDefinition::new(9, "Macro 9", [0, 0, 0], 0.0));
        plan.next_macro_id = 9;
        let macro_id = plan.allocate_macro_id().expect("free macro id");
        assert_ne!(macro_id, 9);
        assert!(plan.macros.iter().all(|entry| entry.id != macro_id));
    }

    #[test]
    fn held_note_tracking_handles_asymmetric_note_ids_and_overflow() {
        let mut notes: Vec<HeldHostedNote> = Vec::with_capacity(HELD_NOTES_CAPACITY);
        let mut overflow = false;
        let note_on = |channel: u8, key: u8, note_id: Option<i32>| MidiEvent::NoteOn {
            offset: 0,
            channel,
            key,
            velocity: 1.0,
            note_id,
        };
        let note_off = |channel: u8, key: u8, note_id: Option<i32>| MidiEvent::NoteOff {
            offset: 0,
            channel,
            key,
            velocity: 0.0,
            note_id,
        };
        // NoteOn without id released by a NoteOff carrying an id.
        update_held_notes(&mut notes, &mut overflow, &[note_on(0, 60, None)]);
        assert_eq!(notes.len(), 1);
        update_held_notes(&mut notes, &mut overflow, &[note_off(0, 60, Some(7))]);
        assert!(notes.is_empty());
        // NoteOn with id released by a NoteOff without id.
        update_held_notes(&mut notes, &mut overflow, &[note_on(0, 60, Some(3))]);
        update_held_notes(&mut notes, &mut overflow, &[note_off(0, 60, None)]);
        assert!(notes.is_empty());
        // Overlapping ids on the same key: an exact id only releases that note.
        update_held_notes(
            &mut notes,
            &mut overflow,
            &[note_on(0, 60, Some(1)), note_on(0, 60, Some(2))],
        );
        update_held_notes(&mut notes, &mut overflow, &[note_off(0, 60, Some(1))]);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].note_id, Some(2));

        // Filling the table up to capacity is tracked; one more NoteOn flags an overflow so the
        // panic flush sweeps every key instead of dropping it silently.
        notes.clear();
        overflow = false;
        let mut events = Vec::new();
        for channel in 0..16u8 {
            for key in 0..128u8 {
                events.push(note_on(channel, key, None));
            }
        }
        update_held_notes(&mut notes, &mut overflow, &events);
        assert_eq!(notes.len(), HELD_NOTES_CAPACITY);
        assert!(!overflow);
        update_held_notes(&mut notes, &mut overflow, &[note_on(0, 60, Some(99))]);
        assert!(overflow);
        assert_eq!(notes.len(), HELD_NOTES_CAPACITY);
    }
}
