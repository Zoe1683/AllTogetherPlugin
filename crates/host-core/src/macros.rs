//! Macro controls and their compiled modulation plan.
//!
//! A macro is a normalized control (`0.0..=1.0`) stored in an atomic so the UI/DAW and the audio
//! thread can share it without locks. Each assignment maps one macro onto one hosted plugin
//! parameter over a normalized `[min, max]` range, with a linear or inverted curve.
//!
//! The assignment table is compiled off the audio thread into [`CompiledMacros`] (grouped by
//! compiled graph node) and published atomically together with the compiled graph. At process
//! time the audio thread only reads macro values from atomics and walks the preallocated
//! assignment slices: no allocation, no lock and no logging.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use crate::graph::NodeId;
use crate::instance::ParamId;

/// Number of macros exposed as fixed nih-plug parameters for DAW automation. Macros beyond this
/// pool still work in the host UI and audio engine, but cannot be automated by the DAW.
pub const MACRO_POOL_COUNT: usize = 16;
/// Maximum number of parameter assignments per modulation source (macro, LFO/envelope/step
/// sequencer/sidechain module or MIDI CC). The loader rejects any edit that would exceed this cap.
pub const MAX_ASSIGNMENTS_PER_MACRO: usize = 16;

/// Stable identifier of a macro (preserved across saves/restores and reordering).
pub type MacroId = u64;
/// Stable identifier of one macro-to-parameter assignment.
pub type MacroAssignmentId = u64;

/// Placeholder parameter id of a matrix row whose target parameter has not been chosen yet. The
/// loader accepts draft rows with this id but never compiles/processes them until a real parameter
/// is picked in the matrix.
pub const UNSET_TARGET_PARAMETER: ParamId = ParamId::MAX;

/// Curve applied to a macro value before mapping it to the `[min, max]` target range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacroCurve {
    /// `0 -> min`, `1 -> max`.
    #[default]
    Linear,
    /// `0 -> max`, `1 -> min`.
    Inverted,
}

impl MacroCurve {
    /// Maps a normalized macro value through the curve, returning a factor in `0..=1`.
    pub fn apply(self, macro_value: f32) -> f32 {
        let value = sanitize_unit(macro_value);
        match self {
            MacroCurve::Linear => value,
            MacroCurve::Inverted => 1.0 - value,
        }
    }
}

/// Clamps a normalized value to `0..=1`; non-finite values become `0.0`.
#[inline]
pub fn sanitize_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Reads a macro value from its shared atomic slot.
#[inline]
pub fn load_macro_value(value: &Arc<AtomicU32>) -> f32 {
    sanitize_unit(f32::from_bits(value.load(Ordering::Acquire)))
}

/// Stores a sanitized macro value into its shared atomic slot.
#[inline]
pub fn store_macro_value(value: &Arc<AtomicU32>, normalized: f32) {
    value.store(sanitize_unit(normalized).to_bits(), Ordering::Release);
}

/// Runtime definition of one macro: stable identity, display metadata and shared value atomic.
#[derive(Debug, Clone)]
pub struct MacroDefinition {
    pub id: MacroId,
    pub name: String,
    pub color: [u8; 3],
    /// Normalized value (`0.0..=1.0`, f32 bits) shared with the audio thread.
    pub value: Arc<AtomicU32>,
}

impl MacroDefinition {
    pub fn new(id: MacroId, name: impl Into<String>, color: [u8; 3], value: f32) -> Self {
        Self {
            id,
            name: name.into(),
            color,
            value: Arc::new(AtomicU32::new(sanitize_unit(value).to_bits())),
        }
    }

    /// Current normalized macro value.
    pub fn value(&self) -> f32 {
        load_macro_value(&self.value)
    }

    /// Updates the normalized macro value.
    pub fn set_value(&self, normalized: f32) {
        store_macro_value(&self.value, normalized);
    }
}

/// Assignment of one macro to one hosted plugin parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct MacroAssignment {
    pub id: MacroAssignmentId,
    pub macro_id: MacroId,
    pub node: NodeId,
    pub parameter: ParamId,
    /// Normalized target parameter value reached when the macro is at 0 (linear curve).
    pub min: f32,
    /// Normalized target parameter value reached when the macro is at 1 (linear curve).
    pub max: f32,
    pub curve: MacroCurve,
    pub enabled: bool,
}

impl MacroAssignment {
    /// Sanitizes the range fields (finite, clamped to `0..=1`).
    pub fn sanitized(&self) -> Self {
        let sanitize_bound = |value: f32, fallback: f32| {
            if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                fallback
            }
        };
        Self {
            id: self.id,
            macro_id: self.macro_id,
            node: self.node,
            parameter: self.parameter,
            min: sanitize_bound(self.min, 0.0),
            max: sanitize_bound(self.max, 1.0),
            curve: self.curve,
            enabled: self.enabled,
        }
    }

    /// Contribution of this assignment for `macro_value`, or `None` when the assignment is
    /// disabled. The result lies in `0..=1` for sanitized bounds.
    pub fn contribution(&self, macro_value: f32) -> Option<f32> {
        if !self.enabled {
            return None;
        }
        let assignment = self.sanitized();
        let factor = assignment.curve.apply(macro_value);
        Some(assignment.min + (assignment.max - assignment.min) * factor)
    }
}

/// One macro value as seen by the audio thread. `pool_slot` is the index of the nih-plug macro
/// parameter when this macro belongs to the fixed DAW automation pool (`0..MACRO_POOL_COUNT`).
#[derive(Debug, Clone)]
pub struct CompiledMacroValue {
    pub id: MacroId,
    pub pool_slot: Option<usize>,
    pub value: Arc<AtomicU32>,
}

impl CompiledMacroValue {
    #[inline]
    pub fn load(&self) -> f32 {
        load_macro_value(&self.value)
    }

    #[inline]
    pub fn store(&self, normalized: f32) {
        store_macro_value(&self.value, normalized);
    }
}

/// Compiled assignment targeting one hosted plugin parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompiledNodeMacro {
    /// Index into [`NodeMacroContext::macros`].
    pub macro_index: usize,
    pub parameter: ParamId,
    pub min: f32,
    pub max: f32,
    pub curve: MacroCurve,
    pub enabled: bool,
}

impl CompiledNodeMacro {
    /// Contribution for a macro value, or `None` when disabled.
    #[inline]
    pub fn contribution(&self, macro_value: f32) -> Option<f32> {
        if !self.enabled {
            return None;
        }
        let factor = self.curve.apply(macro_value);
        Some(self.min + (self.max - self.min) * factor)
    }
}

/// Preallocated view handed to one plugin processor for a single block: the shared macro values
/// and the assignments targeting that plugin node, sorted by parameter id.
#[derive(Debug, Clone, Copy)]
pub struct NodeMacroContext<'a> {
    pub macros: &'a [CompiledMacroValue],
    pub assignments: &'a [CompiledNodeMacro],
}

impl<'a> NodeMacroContext<'a> {
    pub const EMPTY: Self = Self {
        macros: &[],
        assignments: &[],
    };

    /// Reads macro `index` from its atomic slot (`0.0` if out of range).
    #[inline]
    pub fn macro_value(&self, index: usize) -> f32 {
        self.macros.get(index).map(|entry| entry.load()).unwrap_or(0.0)
    }
}

/// Last incoming MIDI control change received from the DAW, shown in the editor footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastMidiCc {
    /// MIDI channel (`0..=15`; user interfaces display channel + 1).
    pub channel: u8,
    /// Controller number (`0..=127`).
    pub controller: u8,
    /// Raw MIDI value (`0..=127`).
    pub value: u8,
}

/// Lock-free normalized values (`0..=1`) of incoming MIDI control changes, one atomic per
/// controller number (`0..=127`). The audio thread updates it from the DAW MIDI stream and the
/// matrix reads it as a MIDI-CC modulation source; the UI reads the same atomics to display the
/// current value.
#[derive(Debug, Clone)]
pub struct MidiCcState {
    values: [Arc<AtomicU32>; crate::modules::MIDI_CC_COUNT],
    /// Packed [`LastMidiCc`] (`channel << 16 | controller << 8 | value`), or
    /// [`Self::NO_LAST_TOUCHED`] before any CC has been received.
    last_touched: Arc<AtomicU64>,
}

impl Default for MidiCcState {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiCcState {
    const NO_LAST_TOUCHED: u64 = u64::MAX;

    pub fn new() -> Self {
        Self {
            values: std::array::from_fn(|_| Arc::new(AtomicU32::new(0.0f32.to_bits()))),
            last_touched: Arc::new(AtomicU64::new(Self::NO_LAST_TOUCHED)),
        }
    }

    fn index(controller: u8) -> usize {
        usize::from(controller.min((crate::modules::MIDI_CC_COUNT - 1) as u8))
    }

    /// Shared atomic slot of controller `controller` (`0..=127`).
    pub fn handle(&self, controller: u8) -> Arc<AtomicU32> {
        Arc::clone(&self.values[Self::index(controller)])
    }

    /// Latest normalized value of controller `controller` (`0..=1`).
    pub fn value(&self, controller: u8) -> f32 {
        load_macro_value(&self.values[Self::index(controller)])
    }

    /// Stores a sanitized normalized value for controller `controller`.
    pub fn store(&self, controller: u8, normalized: f32) {
        store_macro_value(&self.values[Self::index(controller)], normalized);
    }

    /// Records one incoming raw MIDI control change: updates the controller's normalized value
    /// and the "last touched MIDI CC" footer readout lock-free (audio-thread safe).
    pub fn store_event(&self, channel: u8, controller: u8, value: u8) {
        let value = value.min(127);
        self.store(controller, value as f32 / 127.0);
        let packed = (u64::from(channel.min(15)) << 16)
            | (u64::from(controller.min(127)) << 8)
            | u64::from(value);
        self.last_touched.store(packed, Ordering::Release);
    }

    /// Last MIDI control change received from the DAW (never set by notes, pitch bend, pressure
    /// or program changes).
    pub fn last_touched(&self) -> Option<LastMidiCc> {
        let raw = self.last_touched.load(Ordering::Acquire);
        if raw == Self::NO_LAST_TOUCHED {
            return None;
        }
        Some(LastMidiCc {
            channel: ((raw >> 16) & 0xFF) as u8,
            controller: ((raw >> 8) & 0xFF) as u8,
            value: (raw & 0xFF) as u8,
        })
    }
}

/// Last incoming MIDI aftertouch received from the DAW, shown in the editor footer next to the
/// last MIDI CC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastAftertouch {
    /// MIDI channel (`0..=15`; user interfaces display channel + 1).
    pub channel: u8,
    /// `true` for polyphonic key pressure, `false` for channel pressure.
    pub poly: bool,
    /// MIDI key (`0..=127`; only meaningful when `poly` is true).
    pub key: u8,
    /// Raw pressure (`0..=127`).
    pub value: u8,
}

/// Lock-free normalized values (`0..=1`) of incoming MIDI aftertouch: one atomic for channel
/// pressure and one for polyphonic key pressure. The audio thread updates them from the DAW MIDI
/// stream and the matrix reads them as aftertouch modulation sources; the UI reads the same
/// atomics to display the current value.
#[derive(Debug, Clone)]
pub struct AftertouchState {
    /// Index 0 = channel pressure, index 1 = polyphonic key pressure.
    values: [Arc<AtomicU32>; 2],
    /// Packed [`LastAftertouch`]
    /// (`channel << 16 | poly << 15 | key << 8 | value`), or [`Self::NO_LAST_TOUCHED`] before
    /// any aftertouch message has been received.
    last_touched: Arc<AtomicU64>,
}

impl Default for AftertouchState {
    fn default() -> Self {
        Self::new()
    }
}

impl AftertouchState {
    const NO_LAST_TOUCHED: u64 = u64::MAX;

    pub fn new() -> Self {
        Self {
            values: std::array::from_fn(|_| Arc::new(AtomicU32::new(0.0f32.to_bits()))),
            last_touched: Arc::new(AtomicU64::new(Self::NO_LAST_TOUCHED)),
        }
    }

    fn index(poly: bool) -> usize {
        usize::from(poly)
    }

    /// Shared atomic slot of the channel (`poly = false`) or polyphonic (`poly = true`) source.
    pub fn handle(&self, poly: bool) -> Arc<AtomicU32> {
        Arc::clone(&self.values[Self::index(poly)])
    }

    /// Latest normalized aftertouch value (`0..=1`).
    pub fn value(&self, poly: bool) -> f32 {
        load_macro_value(&self.values[Self::index(poly)])
    }

    /// Stores a sanitized normalized aftertouch value.
    pub fn store(&self, poly: bool, normalized: f32) {
        store_macro_value(&self.values[Self::index(poly)], normalized);
    }

    fn normalized_to_raw(pressure: f32) -> u8 {
        if pressure.is_finite() {
            (pressure.clamp(0.0, 1.0) * 127.0).round() as u8
        } else {
            0
        }
    }

    /// Records one incoming channel-pressure message: updates the aftertouch value and the
    /// "last touched aftertouch" footer readout lock-free (audio-thread safe).
    pub fn store_channel_pressure(&self, channel: u8, pressure: f32) {
        let pressure = sanitize_unit(pressure);
        self.store(false, pressure);
        let raw = (u64::from(channel.min(15)) << 16)
            | (u64::from(Self::normalized_to_raw(pressure)) & 0x7F);
        self.last_touched.store(raw, Ordering::Release);
    }

    /// Records one incoming polyphonic key-pressure message: updates the poly aftertouch value and
    /// the "last touched aftertouch" footer readout lock-free (audio-thread safe).
    pub fn store_poly_pressure(&self, channel: u8, key: u8, pressure: f32) {
        let pressure = sanitize_unit(pressure);
        self.store(true, pressure);
        let raw = (u64::from(channel.min(15)) << 16)
            | (1u64 << 15)
            | (u64::from(key.min(127)) << 8)
            | (u64::from(Self::normalized_to_raw(pressure)) & 0x7F);
        self.last_touched.store(raw, Ordering::Release);
    }

    /// Last aftertouch message received from the DAW (never set by notes, CCs, pitch bend or
    /// program changes).
    pub fn last_touched(&self) -> Option<LastAftertouch> {
        let raw = self.last_touched.load(Ordering::Acquire);
        if raw == Self::NO_LAST_TOUCHED {
            return None;
        }
        Some(LastAftertouch {
            channel: ((raw >> 16) & 0xFF) as u8,
            poly: (raw >> 15) & 1 != 0,
            key: ((raw >> 8) & 0x7F) as u8,
            value: (raw & 0x7F) as u8,
        })
    }
}

/// Off-audio-thread macro description compiled into a graph: macros with their pool slots plus
/// every assignment. Assignments referencing an unknown macro or node are ignored at compile time.
#[derive(Debug, Clone, Default)]
pub struct MacroPlan {
    pub macros: Vec<CompiledMacroValue>,
    /// Additional modulation sources (modulator modules such as LFO/envelope), identified by
    /// their source id (see `modules::modulator_source_id`). They are appended to the compiled
    /// source list with `pool_slot: None`.
    pub modulator_sources: Vec<CompiledMacroValue>,
    pub assignments: Vec<MacroAssignment>,
}

impl MacroPlan {
    /// Builds a compilation plan from runtime macro definitions (in display order) and
    /// assignments. The first [`MACRO_POOL_COUNT`] macros are the DAW-automatable pool.
    pub fn new(macros: impl IntoIterator<Item = MacroDefinition>, assignments: Vec<MacroAssignment>) -> Self {
        let macros = macros
            .into_iter()
            .enumerate()
            .map(|(index, definition)| CompiledMacroValue {
                id: definition.id,
                pool_slot: (index < MACRO_POOL_COUNT).then_some(index),
                value: definition.value,
            })
            .collect();
        Self {
            macros,
            modulator_sources: Vec::new(),
            assignments,
        }
    }

    /// Registers a modulator module output atomic as a modulation source for assignments.
    pub fn add_modulator_source(&mut self, source_id: u64, value: Arc<AtomicU32>) {
        if self.macros.iter().any(|entry| entry.id == source_id)
            || self
                .modulator_sources
                .iter()
                .any(|entry| entry.id == source_id)
        {
            return;
        }
        self.modulator_sources.push(CompiledMacroValue {
            id: source_id,
            pool_slot: None,
            value,
        });
    }

    /// Compiles the plan for a graph whose nodes appear in `node_ids` (compiled index order).
    pub fn compile(&self, node_ids: &[NodeId]) -> CompiledMacros {
        let mut node_assignments: Vec<Vec<CompiledNodeMacro>> =
            (0..node_ids.len()).map(|_| Vec::new()).collect();
        for assignment in &self.assignments {
            let macro_index = self
                .macros
                .iter()
                .position(|entry| entry.id == assignment.macro_id)
                .or_else(|| {
                    self.modulator_sources
                        .iter()
                        .position(|entry| entry.id == assignment.macro_id)
                        .map(|index| self.macros.len() + index)
                });
            let Some(macro_index) = macro_index else {
                continue;
            };
            let Some(node_index) = node_ids.iter().position(|id| *id == assignment.node) else {
                continue;
            };
            let sanitized = assignment.sanitized();
            node_assignments[node_index].push(CompiledNodeMacro {
                macro_index,
                parameter: sanitized.parameter,
                min: sanitized.min,
                max: sanitized.max,
                curve: sanitized.curve,
                enabled: sanitized.enabled,
            });
        }
        for assignments in &mut node_assignments {
            assignments.sort_by_key(|entry| (entry.parameter, entry.macro_index));
        }
        let mut macros = self.macros.clone();
        macros.extend(self.modulator_sources.iter().cloned());
        CompiledMacros {
            macros,
            node_assignments,
        }
    }
}

/// Macro table compiled for one graph. Shared immutably by the compiled graph on the audio thread.
#[derive(Debug, Clone, Default)]
pub struct CompiledMacros {
    macros: Vec<CompiledMacroValue>,
    /// Assignments per compiled graph node (indexed by compiled topological node index).
    node_assignments: Vec<Vec<CompiledNodeMacro>>,
}

impl CompiledMacros {
    pub fn macro_count(&self) -> usize {
        self.macros.len()
    }

    pub fn macros(&self) -> &[CompiledMacroValue] {
        &self.macros
    }

    /// Assignments targeting the compiled node at `node_index`.
    pub fn node_assignments(&self, node_index: usize) -> &[CompiledNodeMacro] {
        self.node_assignments
            .get(node_index)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Audio-thread view for one compiled node.
    #[inline]
    pub fn node_context(&self, node_index: usize) -> NodeMacroContext<'_> {
        NodeMacroContext {
            macros: &self.macros,
            assignments: self.node_assignments(node_index),
        }
    }

    /// Copies the DAW-automated pool values (first [`MACRO_POOL_COUNT`] macros) into their shared
    /// atomics at the start of a block. Empty slices leave the atomics untouched.
    #[inline]
    pub fn apply_pool_values(&self, pool_values: &[f32]) {
        if pool_values.is_empty() {
            return;
        }
        for entry in &self.macros {
            let Some(slot) = entry.pool_slot else {
                continue;
            };
            if let Some(&value) = pool_values.get(slot) {
                entry.store(value);
            }
        }
    }

}

/// Sums enabled contributions from a `NodeMacroContext` for one target parameter, clamping the
/// result to `0..=1`. Returns `None` when no enabled assignment targets `parameter`.
///
/// `assignments` must be sorted by parameter id (as produced by [`MacroPlan::compile`]): a binary
/// search locates the matching parameter range directly.
#[inline]
pub fn resolve_node_parameter(context: NodeMacroContext<'_>, parameter: ParamId) -> Option<f32> {
    // Compiled assignment slices are sorted by parameter id: locate the matching range directly
    // instead of scanning every assignment of the node for each parameter.
    let assignments = context.assignments;
    let start = assignments.partition_point(|assignment| assignment.parameter < parameter);
    if start >= assignments.len() || assignments[start].parameter != parameter {
        return None;
    }
    let end = start
        + assignments[start..]
            .partition_point(|assignment| assignment.parameter == parameter);
    let mut sum = 0.0f32;
    let mut any = false;
    for assignment in &assignments[start..end] {
        if let Some(contribution) = assignment.contribution(context.macro_value(assignment.macro_index)) {
            sum += contribution;
            any = true;
        }
    }
    any.then(|| sanitize_unit(sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(id: u64, macro_id: MacroId, node: NodeId, parameter: ParamId) -> MacroAssignment {
        MacroAssignment {
            id,
            macro_id,
            node,
            parameter,
            min: 0.0,
            max: 1.0,
            curve: MacroCurve::Linear,
            enabled: true,
        }
    }

    #[test]
    fn curve_and_assignment_contributions_follow_min_max_and_enabled() {
        let mut a = assignment(1, 10, 3, 7);
        a.min = 0.2;
        a.max = 0.8;
        assert!((a.contribution(0.0).unwrap() - 0.2).abs() < 1e-6);
        assert!((a.contribution(0.5).unwrap() - 0.5).abs() < 1e-6);
        assert!((a.contribution(1.0).unwrap() - 0.8).abs() < 1e-6);
        a.curve = MacroCurve::Inverted;
        assert!((a.contribution(0.0).unwrap() - 0.8).abs() < 1e-6);
        assert!((a.contribution(1.0).unwrap() - 0.2).abs() < 1e-6);
        a.enabled = false;
        assert!(a.contribution(0.5).is_none());
        // NaN macro values behave as 0 and out-of-range values are clamped.
        let linear = assignment(2, 10, 3, 7);
        assert_eq!(linear.contribution(f32::NAN), Some(0.0));
        assert_eq!(linear.contribution(5.0), Some(1.0));
        // Non-finite bounds are sanitized to 0/1 defaults.
        let mut dirty = assignment(3, 10, 3, 7);
        dirty.min = f32::NAN;
        dirty.max = f32::INFINITY;
        assert_eq!(dirty.sanitized().min, 0.0);
        assert_eq!(dirty.sanitized().max, 1.0);
    }

    #[test]
    fn compiled_plan_groups_assignments_per_node_and_sums_then_clamps() {
        let first = MacroDefinition::new(1, "Macro 1", [80, 140, 255], 0.5);
        let second = MacroDefinition::new(2, "Macro 2", [255, 140, 60], 0.25);
        // Keep a handle on the shared atomics so the test can drive the "UI" side.
        let first_value = Arc::clone(&first.value);
        let second_value = Arc::clone(&second.value);
        let mut inverted = assignment(3, 1, 4, 9);
        inverted.curve = MacroCurve::Inverted;
        inverted.max = 0.6;
        let mut inverted_param8 = assignment(4, 1, 3, 8);
        inverted_param8.curve = MacroCurve::Inverted;
        inverted_param8.max = 0.6;
        let plan = MacroPlan::new(
            vec![first, second],
            vec![
                // Two macros target the same parameter on node 3: contributions add up.
                assignment(1, 1, 3, 5),
                assignment(2, 2, 3, 5),
                // Another parameter on node 3, from macro 1 with an inverted curve.
                inverted_param8,
                // An inverted assignment on node 4.
                inverted,
                // Unknown macro/node entries are ignored during compilation.
                assignment(5, 99, 3, 5),
                assignment(6, 1, 99, 5),
            ],
        );
        assert_eq!(plan.macros.len(), 2);
        assert_eq!(plan.macros[0].pool_slot, Some(0));
        assert_eq!(plan.macros[1].pool_slot, Some(1));
        let compiled = plan.compile(&[1, 3, 4]);
        assert_eq!(compiled.node_assignments(0).len(), 0);
        assert_eq!(compiled.node_assignments(1).len(), 3);
        assert_eq!(compiled.node_assignments(2).len(), 1);
        // Sorted by parameter id.
        let params: Vec<ParamId> = compiled
            .node_assignments(1)
            .iter()
            .map(|entry| entry.parameter)
            .collect();
        assert_eq!(params, vec![5, 5, 8]);

        let context = compiled.node_context(1);
        // 0.5 + 0.25 = 0.75 for parameter 5.
        assert!((resolve_node_parameter(context, 5).unwrap() - 0.75).abs() < 1e-6);
        // Inverted with max=0.6: macro 0.5 -> 0.3 for parameter 8.
        assert!((resolve_node_parameter(context, 8).unwrap() - 0.3).abs() < 1e-6);
        assert_eq!(resolve_node_parameter(context, 123), None);

        // Saturating sum is clamped to 1.
        store_macro_value(&first_value, 0.9);
        store_macro_value(&second_value, 0.8);
        assert_eq!(resolve_node_parameter(context, 5), Some(1.0));

        // Pool values are copied into the shared atomics at block start.
        compiled.apply_pool_values(&[0.25, 0.75]);
        assert!((load_macro_value(&first_value) - 0.25).abs() < 1e-6);
        assert!((load_macro_value(&second_value) - 0.75).abs() < 1e-6);
        // An absent pool slice leaves the atomics untouched.
        compiled.apply_pool_values(&[]);
        assert!((load_macro_value(&first_value) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn midi_cc_state_exposes_shared_atomics_for_the_matrix_sources() {
        let state = MidiCcState::new();
        assert_eq!(state.value(74), 0.0);
        let handle = state.handle(74);
        store_macro_value(&handle, 0.5);
        assert!((state.value(74) - 0.5).abs() < 1e-6);
        state.store(74, 2.0);
        assert_eq!(load_macro_value(&handle), 1.0);
        state.store(74, f32::NAN);
        assert_eq!(state.value(74), 0.0);
        // Out-of-range controller numbers saturate at the last controller slot.
        assert!(Arc::ptr_eq(&state.handle(255), &state.handle(127)));

        // Incoming raw CC events update both the value atomic and the last-touched readout.
        assert_eq!(state.last_touched(), None);
        state.store_event(3, 74, 127);
        assert_eq!(
            state.last_touched(),
            Some(LastMidiCc {
                channel: 3,
                controller: 74,
                value: 127,
            })
        );
        assert!((state.value(74) - 1.0).abs() < 1e-6);
        state.store_event(0, 1, 64);
        assert_eq!(
            state.last_touched(),
            Some(LastMidiCc {
                channel: 0,
                controller: 1,
                value: 64,
            })
        );
    }

    #[test]
    fn aftertouch_state_tracks_channel_and_poly_sources_with_last_touched() {
        let state = AftertouchState::new();
        assert_eq!(state.value(false), 0.0);
        assert_eq!(state.value(true), 0.0);
        assert_eq!(state.last_touched(), None);

        let channel_handle = state.handle(false);
        let poly_handle = state.handle(true);
        state.store(false, 0.5);
        assert!((state.value(false) - 0.5).abs() < 1e-6);
        assert_eq!(state.value(true), 0.0);
        store_macro_value(&poly_handle, 0.25);
        assert!((state.value(true) - 0.25).abs() < 1e-6);
        state.store(false, 2.0);
        assert_eq!(load_macro_value(&channel_handle), 1.0);
        state.store(false, f32::NAN);
        assert_eq!(state.value(false), 0.0);

        state.store_channel_pressure(2, 64.0 / 127.0);
        assert!((state.value(false) - 64.0 / 127.0).abs() < 1e-6);
        assert_eq!(
            state.last_touched(),
            Some(LastAftertouch {
                channel: 2,
                poly: false,
                key: 0,
                value: 64,
            })
        );
        state.store_poly_pressure(5, 60, 1.0);
        assert_eq!(state.value(true), 1.0);
        assert_eq!(
            state.last_touched(),
            Some(LastAftertouch {
                channel: 5,
                poly: true,
                key: 60,
                value: 127,
            })
        );
        // Non-finite pressure behaves as 0 instead of producing NaN.
        state.store_poly_pressure(0, 72, f32::NAN);
        assert_eq!(state.value(true), 0.0);
        assert_eq!(
            state.last_touched(),
            Some(LastAftertouch {
                channel: 0,
                poly: true,
                key: 72,
                value: 0,
            })
        );
    }

    #[test]
    fn disabled_assignments_are_ignored_and_pool_slots_stop_after_sixteen() {
        let macros: Vec<MacroDefinition> = (1..=18)
            .map(|id| MacroDefinition::new(id, format!("Macro {id}"), [100, 100, 100], 0.0))
            .collect();
        let mut disabled = assignment(1, 1, 3, 5);
        disabled.enabled = false;
        let plan = MacroPlan::new(macros, vec![disabled]);
        assert_eq!(plan.macros[15].pool_slot, Some(15));
        assert_eq!(plan.macros[16].pool_slot, None);
        let compiled = plan.compile(&[3]);
        assert_eq!(compiled.macro_count(), 18);
        assert_eq!(resolve_node_parameter(compiled.node_context(0), 5), None);

        // Pool values only touch the first 16 macros.
        compiled.macros()[17].store(0.4);
        let pool: Vec<f32> = (0..16).map(|index| index as f32 / 16.0).collect();
        compiled.apply_pool_values(&pool);
        assert!((compiled.macros()[15].load() - 15.0 / 16.0).abs() < 1e-6);
        assert!((compiled.macros()[17].load() - 0.4).abs() < 1e-6);
    }
}
