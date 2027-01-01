// The vst3_com macro expanded by `nih_export_vst3!` triggers this future-compatibility lint on
// current rustc; the warning does not come from our own code.
#![allow(semicolon_in_expressions_from_non_local_macros)]

mod browser;
mod egui_editor;
mod patch;
mod presets;
mod scanner;
mod shortcuts;
mod slot;
mod theme;
mod ui;
mod usage;
mod widgets;

use host_core::macros::MACRO_POOL_COUNT;
use host_core::modules::TransportState;
use host_core::MidiEvent;
use nih_plug::prelude::*;
use crate::egui_editor::{create_egui_editor, egui, EguiState};
use std::any::Any;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use patch::{PersistedPatch, SavedPatch};
use slot::{
    HostEditCallback, HostParamState, MacroPoolRouter, PluginSlot, EXPOSED_PARAMETER_COUNT,
};

/// Shared slot holding the Arc<dyn GuiContext> captured when the host editor is spawned. Used by
/// hosted-UI edits (milestone 3 backend, milestone 4 window) to notify the DAW through the host's
/// `ParamSetter`. Never touched by the audio thread.
type GuiContextSlot = Arc<Mutex<Option<Arc<dyn GuiContext>>>>;

fn lock_gui_context(slot: &GuiContextSlot) -> MutexGuard<'_, Option<Arc<dyn GuiContext>>> {
    // A poisoned mutex only means a UI panic happened; the option is still usable and this code
    // never runs on the audio thread.
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Parameter edits coming from a hosted plugin's own editor window.
///
/// The hosted editor window runs on its own UI thread, while nih-plug's `GuiContext` /
/// `ParamSetter` must only be used from the host editor's UI thread. The hosted callback
/// therefore only records the latest normalized value per generic parameter in these lock-free
/// atomics; the host UI applies them through `ParamSetter` on its next frame.
struct PendingHostEdits {
    values: [AtomicU32; EXPOSED_PARAMETER_COUNT],
    dirty: AtomicU32,
}

impl PendingHostEdits {
    fn new() -> Self {
        Self {
            values: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
            dirty: AtomicU32::new(0),
        }
    }

    /// Records a normalized value for generic parameter `index` (called from the hosted UI
    /// thread or from the audio thread for CLAP output events; lock-free only).
    fn record(&self, index: usize, normalized: f64) {
        if index >= EXPOSED_PARAMETER_COUNT || !normalized.is_finite() {
            return;
        }
        let value = normalized.clamp(0.0, 1.0) as f32;
        self.values[index].store(value.to_bits(), Ordering::Release);
        self.dirty.fetch_or(1u32 << index, Ordering::Release);
    }

    /// Returns the bitmask of parameters edited since the previous call and clears it.
    fn take_mask(&self) -> u32 {
        self.dirty.swap(0, Ordering::AcqRel)
    }

    /// Latest recorded value for parameter `index` (clamped to `0..=1`).
    fn value(&self, index: usize) -> f32 {
        let raw = self.values[index].load(Ordering::Acquire);
        let value = f32::from_bits(raw);
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

impl Default for PendingHostEdits {
    fn default() -> Self {
        Self::new()
    }
}

/// Compile-time identity of one presentation of the host plugin.
///
/// The DSP, graph, editor and persistence are shared; only the display name, VST3 class ID and
/// subcategories and CLAP ID/features differ between the standard instrument variant, the
/// dedicated FX variant used by DAWs that separate instruments from effects, and the standalone
/// executable.
pub trait TogetherVariant: Send + Sync + 'static {
    /// Name shown in the DAW / window title.
    const NAME: &'static str;
    /// Unique VST3 class ID (must differ between exported variants so both can coexist).
    const VST3_CLASS_ID: [u8; 16];
    /// VST3 subcategories advertised to the host.
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory];
    /// Unique CLAP plugin ID (reverse-DNS) for this variant.
    const CLAP_ID: &'static str;
    /// Short CLAP description shown by hosts.
    const CLAP_DESCRIPTION: &'static str;
    /// CLAP features (`instrument` / `audio-effect` / ...) used by hosts to categorize the plugin.
    const CLAP_FEATURES: &'static [ClapFeature];
    /// Standalone variant: load/save `%APPDATA%\AllTogetherPlugin\standalone-autosave.json`.
    const STANDALONE_AUTOSAVE: bool;
}

/// Standard / instrument variant (`AllTogetherPlugin`): VST3 `Instrument` + CLAP instrument and
/// effect with the full host graph.
pub struct StandardVariant;

impl TogetherVariant for StandardVariant {
    const NAME: &'static str = "AllTogetherPlugin";
    const VST3_CLASS_ID: [u8; 16] = *b"TogetherHostVst3";
    // Advertise only `Instrument` (no `Fx`) so hosts that split instruments and effects list the
    // standard VST3 as an instrument; the dedicated FX variant below stays `Fx` only.
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Instrument];
    const CLAP_ID: &'static str = "com.together.together-plugin";
    const CLAP_DESCRIPTION: &'static str = "AllTogetherPlugin - VST3/CLAP host with a node graph";
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::AudioEffect,
        ClapFeature::Utility,
    ];
    const STANDALONE_AUTOSAVE: bool = false;
}

/// FX-only variant (`AllTogetherPlugin FX`): identical features, but advertises only `Fx` / CLAP
/// `audio-effect` (no instrument category) under a distinct name, VST3 class ID and CLAP ID for
/// host browsers that split instruments and effects.
pub struct FxVariant;

impl TogetherVariant for FxVariant {
    const NAME: &'static str = "AllTogetherPlugin FX";
    const VST3_CLASS_ID: [u8; 16] = *b"TogetherHostFxV3";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Fx];
    const CLAP_ID: &'static str = "com.together.together-plugin-fx";
    const CLAP_DESCRIPTION: &'static str =
        "AllTogetherPlugin FX - VST3/CLAP host with a node graph (effect variant)";
    const CLAP_FEATURES: &'static [ClapFeature] =
        &[ClapFeature::AudioEffect, ClapFeature::Utility];
    const STANDALONE_AUTOSAVE: bool = false;
}

/// Marker used by the standalone executable (never exported as VST3/CLAP).
pub struct StandaloneVariant;

impl TogetherVariant for StandaloneVariant {
    const NAME: &'static str = "AllTogetherPlugin";
    const VST3_CLASS_ID: [u8; 16] = *b"TogetherHostVst3";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Instrument];
    const CLAP_ID: &'static str = "com.together.together-plugin";
    const CLAP_DESCRIPTION: &'static str = "AllTogetherPlugin - VST3/CLAP host with a node graph";
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::AudioEffect,
        ClapFeature::Utility,
    ];
    const STANDALONE_AUTOSAVE: bool = true;
}

/// AllTogetherPlugin: VST3/CLAP host plugin with an audio node graph (milestone 6).
pub struct AllTogetherPlugin<V: TogetherVariant = StandardVariant> {
    params: Arc<TogetherParams>,
    host_params: Arc<HostParamState>,
    gui_context: GuiContextSlot,
    pending_edits: Arc<PendingHostEdits>,
    slot: PluginSlot,
    /// Background out-of-process plugin scanner (owns its dedicated worker thread, never touched
    /// from the audio thread or the editor UI thread).
    scanner: Arc<scanner::ScanController>,
    /// Transport playing state of the previous block (audio thread only), used to send note-offs
    /// when the playback stops.
    was_playing: bool,
    /// Last total graph latency reported to the DAW (audio thread only); avoids redundant
    /// `set_latency_samples` calls.
    reported_latency: u32,
    _variant: PhantomData<V>,
}

/// Public alias for the dedicated FX VST3 export.
pub type AllTogetherPluginFx = AllTogetherPlugin<FxVariant>;

/// Public alias for the standalone executable.
pub type AllTogetherPluginStandalone = AllTogetherPlugin<StandaloneVariant>;

/// One generic host parameter (P1..P32), normalized 0..1 and linked by index to a hosted parameter.
#[derive(Params)]
struct GenericParam {
    #[id = "val"]
    value: FloatParam,
}

impl GenericParam {
    fn new(index: usize, host_params: &Arc<HostParamState>) -> Self {
        // The standalone variant restores its autosave patch before nih-plug constructs the
        // parameters, which fills `HostParamState` with the saved values. Start the nih-plug
        // parameter at that restored value so process() does not send a spurious 0.0 parameter
        // change to the hosted plugins (which would mute e.g. instruments at startup).
        let initial = host_params.value(index);
        let host_params = Arc::clone(host_params);
        let value = FloatParam::new(
            format!("P{}", index + 1),
            if initial.is_finite() {
                initial.clamp(0.0, 1.0)
            } else {
                0.0
            },
            FloatRange::Linear {
                min: 0.0,
                max: 1.0,
            },
        )
        .with_value_to_string(Arc::new(|plain| format!("{:.1} %", plain * 100.0)))
        // Called by nih-plug from the audio thread (automation in process) or the UI thread
        // (editor / host echoes). Only lock-free atomics are touched here.
        .with_callback(Arc::new(move |plain| {
            host_params.store(index, plain, true);
        }));
        Self { value }
    }
}

/// One fixed pool parameter exposed to the DAW for automating a macro (`Macro 1`..`Macro 16`).
/// The normalized value is read by `process()` and written into the shared macro atomics at the
/// start of each block; the editor updates it through `ParamSetter` when a pool macro knob moves.
#[derive(Params)]
struct MacroPoolParam {
    #[id = "macro"]
    value: FloatParam,
}

impl MacroPoolParam {
    fn new(index: usize, router: Arc<MacroPoolRouter>) -> Self {
        let value = FloatParam::new(
            format!("Macro {}", index + 1),
            0.0,
            FloatRange::Linear {
                min: 0.0,
                max: 1.0,
            },
        )
        .with_value_to_string(Arc::new(|plain| format!("{:.1} %", plain * 100.0)))
        // Called by nih-plug from the audio thread (DAW automation) or the UI thread
        // (`ParamSetter` / host echoes). Only a lock-free atomic store is done here.
        .with_callback(Arc::new(move |plain| {
            router.store(index, plain);
        }));
        Self { value }
    }
}

#[derive(Params)]
struct TogetherParams {
    /// Fixed set of 32 generic parameters exposed to the DAW as `val_1`..`val_32`.
    #[nested(array)]
    generic: [GenericParam; EXPOSED_PARAMETER_COUNT],
    /// Fixed pool of macro parameters exposed to the DAW (`Macro 1`..`Macro 16`). Macros beyond
    /// this pool are UI/audio-only.
    #[nested(array)]
    macro_pool: [MacroPoolParam; MACRO_POOL_COUNT],
    /// Editor window size, saved with the plugin state (same pattern as nih-plug's egui example).
    #[persist = "editor-state"]
    editor_state: Arc<EguiState>,
    /// Versioned node-graph patch: title, nodes (format, path, plugin id, state blobs, bypass,
    /// position), mixers and audio/MIDI connections. Persisted as JSON by nih-plug.
    #[persist = "graph"]
    patch: PersistedPatch,
}

impl TogetherParams {
    fn new(
        host_params: &Arc<HostParamState>,
        patch: PersistedPatch,
        macro_router: Arc<MacroPoolRouter>,
    ) -> Self {
        Self {
            generic: std::array::from_fn(|index| GenericParam::new(index, host_params)),
            macro_pool: std::array::from_fn(|index| {
                MacroPoolParam::new(index, Arc::clone(&macro_router))
            }),
            editor_state: EguiState::from_size(1280, 800),
            patch,
        }
    }

    /// Shared handle to the persisted graph patch (used by the preset/export UI).
    pub(crate) fn persisted_patch(&self) -> &PersistedPatch {
        &self.patch
    }
}

/// Builds the callback invoked when a hosted plugin's UI changes a parameter. It maps the
/// generic index back to the host's `FloatParam` through the pending lock-free edit table; the
/// actual `ParamSetter` call (nih-plug's `GuiContext::performEdit`) is done by `ui_update` on the
/// host editor's UI thread.
fn make_host_edit_callback(pending_edits: Arc<PendingHostEdits>) -> HostEditCallback {
    Arc::new(move |index, normalized| {
        pending_edits.record(index, normalized);
    })
}

/// Restores the standalone executable's previous session, if any. Only called for the standalone
/// variant on the main thread; VST3/DAW state persistence is handled by nih-plug as before.
fn restore_standalone_autosave(slot: &PluginSlot) {
    let path = presets::standalone_autosave_path();
    let Ok(saved) = presets::read_preset_file(&path) else {
        return;
    };
    let persisted = slot.persisted_patch();
    <PersistedPatch as nih_plug::params::persist::PersistentField<'_, SavedPatch>>::set(
        &persisted, saved,
    );
}

/// Saves the standalone executable's current graph/plugins on exit. Runs on the main thread only.
fn save_standalone_autosave(params: &TogetherParams) {
    // Never write an autosave with stale hosted-plugin states: skip it if the capture failed.
    let Ok(patch) = params
        .persisted_patch()
        .snapshot_checked(std::time::Duration::from_millis(500))
    else {
        return;
    };
    let _ = presets::write_preset_file(&presets::standalone_autosave_path(), &patch);
}

impl<V: TogetherVariant> Default for AllTogetherPlugin<V> {
    fn default() -> Self {
        let host_params = Arc::new(HostParamState::new());
        let gui_context: GuiContextSlot = Arc::new(Mutex::new(None));
        let pending_edits = Arc::new(PendingHostEdits::new());
        let on_hosted_edit = make_host_edit_callback(Arc::clone(&pending_edits));
        let slot = PluginSlot::new(Arc::clone(&host_params), on_hosted_edit);
        if V::STANDALONE_AUTOSAVE {
            restore_standalone_autosave(&slot);
        }
        let macro_router = slot.macro_router();
        let params = Arc::new(TogetherParams::new(
            &host_params,
            slot.persisted_patch(),
            macro_router,
        ));
        Self {
            params,
            host_params,
            gui_context,
            pending_edits,
            slot,
            scanner: Arc::new(scanner::ScanController::new()),
            was_playing: false,
            reported_latency: 0,
            _variant: PhantomData,
        }
    }
}

/// Callback run when the host editor is torn down by the DAW (closes hosted floating windows).
type EditorCloseCallback = Arc<dyn Fn() + Send + Sync>;

/// Wraps the egui editor to capture the `GuiContext` handed out by nih-plug when the editor is
/// spawned, so hosted-plugin UI edits can notify the DAW from the host UI thread.
struct GuiContextCaptureEditor {
    inner: Box<dyn Editor>,
    gui_context: GuiContextSlot,
    on_close: EditorCloseCallback,
    shortcuts: Arc<shortcuts::ShortcutBridge>,
    text_input: Arc<shortcuts::TextInputBridge>,
}

struct GuiContextCaptureHandle {
    _inner: Box<dyn Any + Send>,
    gui_context: GuiContextSlot,
    on_close: EditorCloseCallback,
    shortcut_hook: Option<shortcuts::EditorShortcutHook>,
    editor_ui_thread_installed: bool,
}

impl Drop for GuiContextCaptureHandle {
    fn drop(&mut self) {
        // Remove the low-level keyboard hook before the editor window disappears.
        let _ = self.shortcut_hook.take();
        {
            let mut guard = lock_gui_context(&self.gui_context);
            *guard = None;
        }
        // Closing the host plugin's editor must also close every hosted plugin's floating window.
        (self.on_close)();
        if self.editor_ui_thread_installed {
            host_core::uninstall_editor_ui_thread();
        }
    }
}

impl Editor for GuiContextCaptureEditor {
    fn spawn(
        &self,
        parent: ParentWindowHandle,
        context: Arc<dyn GuiContext>,
    ) -> Box<dyn Any + Send> {
        {
            let mut guard = lock_gui_context(&self.gui_context);
            *guard = Some(Arc::clone(&context));
        }
        let parent_hwnd = match parent {
            ParentWindowHandle::Win32Hwnd(hwnd) => hwnd as isize,
            _ => 0,
        };
        // In a DAW, this callback runs on the DAW UI thread: register it so hosted editor
        // top-level frames are created on the same thread (keeps REAPER's UI thread active for
        // audio). The standalone wrapper's baseview message loop only pumps the main window, so
        // those frames would never receive WM_SHOWWINDOW/WM_PAINT/resize/close messages; in the
        // standalone the hosted editor window is created directly on the loader host thread
        // instead (its top-level window is owned by the standalone main window).
        let standalone = context.plugin_api() == PluginApi::Standalone;
        let editor_ui_thread_installed = !standalone;
        if editor_ui_thread_installed {
            host_core::install_editor_ui_thread();
        }
        // Snapshot every baseview window in this process before spawning: some hosts (Ableton
        // Live, etc.) do not expose the editor as a direct/descendant child of the HWND passed to
        // `attached`/`set_parent`, so a parent-only `EnumChildWindows` can miss it.
        let windows_before = shortcuts::baseview_windows_in_current_process();
        // GPU initialization inside the renderer can panic (for example when no suitable adapter
        // is available). Catch it here so it never unwinds through the DAW's VST3/CLAP call and
        // clean up the context/thread state installed above instead of leaking it.
        let inner = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.spawn(parent, context)
        })) {
            Ok(inner) => inner,
            Err(_) => {
                {
                    let mut guard = lock_gui_context(&self.gui_context);
                    *guard = None;
                }
                if editor_ui_thread_installed {
                    host_core::uninstall_editor_ui_thread();
                }
                nih_plug::log::error!("AllTogetherPlugin: editor spawn panicked");
                return Box::new(());
            }
        };
        let editor_hwnd = shortcuts::new_baseview_window(&windows_before, parent_hwnd);
        // Hosted editor windows are owned by the DAW's main window (the root owner of the window
        // REAPER/hosts provide for our editor), like the DAW's own FX windows, so focusing them
        // does not make the DAW treat its application as inactive (which closes REAPER's audio
        // device when stopped and silences hosted virtual keyboards).
        let owner_source = if parent_hwnd != 0 {
            parent_hwnd
        } else {
            editor_hwnd
        };
        let owner_hwnd = shortcuts::root_owner_window(owner_source);
        if owner_hwnd != 0 {
            host_core::set_host_editor_owner_window(owner_hwnd);
        }
        let shortcut_hook = shortcuts::EditorShortcutHook::install(
            editor_hwnd,
            Arc::clone(&self.shortcuts),
            Arc::clone(&self.text_input),
        );
        Box::new(GuiContextCaptureHandle {
            _inner: inner,
            gui_context: Arc::clone(&self.gui_context),
            on_close: Arc::clone(&self.on_close),
            shortcut_hook,
            editor_ui_thread_installed,
        })
    }

    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }

    fn set_scale_factor(&self, factor: f32) -> bool {
        self.inner.set_scale_factor(factor)
    }

    fn param_value_changed(&self, id: &str, normalized_value: f32) {
        self.inner.param_value_changed(id, normalized_value);
    }

    fn param_modulation_changed(&self, id: &str, modulation_offset: f32) {
        self.inner.param_modulation_changed(id, modulation_offset);
    }

    fn param_values_changed(&self) {
        self.inner.param_values_changed();
    }
}

/// Number of stereo audio outputs exposed by the host plugin to the DAW: one main stereo pair
/// plus 31 auxiliary stereo pairs (32 stereo outputs = 64 channels, the maximum supported by the
/// Output/Sortie node and by REAPER's 64 track channels).
const DAW_STEREO_OUTPUTS: usize = host_core::graph::MAX_OUTPUT_PORTS;
const DAW_AUX_OUTPUT_COUNT: usize = DAW_STEREO_OUTPUTS - 1;
const DAW_OUTPUT_CHANNELS: usize = DAW_STEREO_OUTPUTS * 2;

/// Auxiliary stereo output buses beyond the main output pair, always exposed to the DAW so the
/// Output node can enable up to 32 stereo outputs without renegotiating the bus layout.
static DAW_AUX_OUTPUT_PORTS: [NonZeroU32; DAW_AUX_OUTPUT_COUNT] =
    [new_nonzero_u32(2); DAW_AUX_OUTPUT_COUNT];

/// Display names of the auxiliary stereo output buses ("Output 2" .. "Output 32").
static DAW_AUX_OUTPUT_NAMES: [&str; DAW_AUX_OUTPUT_COUNT] = [
    "Output 2",
    "Output 3",
    "Output 4",
    "Output 5",
    "Output 6",
    "Output 7",
    "Output 8",
    "Output 9",
    "Output 10",
    "Output 11",
    "Output 12",
    "Output 13",
    "Output 14",
    "Output 15",
    "Output 16",
    "Output 17",
    "Output 18",
    "Output 19",
    "Output 20",
    "Output 21",
    "Output 22",
    "Output 23",
    "Output 24",
    "Output 25",
    "Output 26",
    "Output 27",
    "Output 28",
    "Output 29",
    "Output 30",
    "Output 31",
    "Output 32",
];

impl<V: TogetherVariant> Plugin for AllTogetherPlugin<V> {
    const NAME: &'static str = V::NAME;
    const VENDOR: &'static str = "Together";
    const URL: &'static str = "https://example.com/together-plugin";
    const EMAIL: &'static str = "info@example.com";

    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: NonZeroU32::new(2),
        main_output_channels: NonZeroU32::new(2),
        // One stereo auxiliary (sidechain) input bus so the DAW can route another track into the
        // graph's Input node sidechain output port.
        aux_input_ports: &[new_nonzero_u32(2)],
        // Main stereo output + 31 auxiliary stereo outputs: the Output/Sortie node selects how
        // many of these 32 stereo pairs actually carry audio from the graph.
        aux_output_ports: &DAW_AUX_OUTPUT_PORTS,
        names: PortNames {
            layout: None,
            // Let nih-plug generate the main port names ("Input"/"Output"); only name the aux bus.
            main_input: None,
            main_output: None,
            aux_inputs: &["Sidechain"],
            aux_outputs: &DAW_AUX_OUTPUT_NAMES,
        },
    }];

    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::MidiCCs;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        let shared = Arc::clone(self.slot.shared());
        let params = Arc::clone(&self.params);
        let host_params = Arc::clone(&self.host_params);
        let pending_edits = Arc::clone(&self.pending_edits);
        let shortcuts = Arc::new(shortcuts::ShortcutBridge::new());
        let text_input = Arc::new(shortcuts::TextInputBridge::new());
        let scanner = Arc::clone(&self.scanner);
        let favorites = Arc::new(browser::FavoritesStore::new());
        let settings = Arc::new(browser::BrowserSettingsStore::new());
        let hosted_edit_log = self.slot.hosted_edit_log();
        let inner = create_egui_editor(
            self.params.editor_state.clone(),
            ui::UiState::new(
                Arc::clone(&shortcuts),
                Arc::clone(&text_input),
                scanner,
                favorites,
                settings,
                hosted_edit_log,
            ),
            |_ctx, _state| {},
            move |egui_ctx, setter, state| {
                ui::ui_update(
                    egui_ctx,
                    setter,
                    state,
                    &shared,
                    &params,
                    &host_params,
                    &pending_edits,
                );
            },
        )?;
        let shared_for_close = Arc::clone(self.slot.shared());
        let on_close: EditorCloseCallback = Arc::new(move || {
            for editor in shared_for_close.current_editors() {
                editor.close();
                editor.wait_closed();
            }
        });
        Some(Box::new(GuiContextCaptureEditor {
            inner,
            gui_context: Arc::clone(&self.gui_context),
            on_close,
            shortcuts,
            text_input,
        }))
    }

    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        context: &mut impl InitContext<Self>,
    ) -> bool {
        // Non-audio thread: hand the DAW sample rate and maximum block size to the loader, which
        // (re)builds the compiled graph for this configuration.
        self.reported_latency = 0;
        context.set_latency_samples(0);
        self.slot.activate(
            buffer_config.sample_rate as f64,
            buffer_config.max_buffer_size as usize,
        );
        true
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        // Report the graph's total latency to the DAW for plugin delay compensation. Only call
        // into nih-plug when the value actually changed (graph rebuilt with different latency).
        let graph_latency = self.slot.latency_samples();
        if graph_latency != self.reported_latency {
            self.reported_latency = graph_latency;
            // The nih-plug standalone wrapper does not implement latency reporting and asserts if
            // it is called; skip the call there while still tracking the value.
            if context.plugin_api() != PluginApi::Standalone {
                context.set_latency_samples(graph_latency);
            }
        }

        // Snapshot the DAW transport for built-in modules and hosted plugins (copy only, no
        // allocation) and detect playback stop to release any held notes.
        let transport = {
            let host_transport = context.transport();
            TransportState {
                playing: host_transport.playing,
                recording: host_transport.recording,
                tempo: host_transport.tempo.unwrap_or(120.0),
                time_sig_numerator: host_transport
                    .time_sig_numerator
                    .map(|value| value.max(1) as u32)
                    .unwrap_or(4),
                time_sig_denominator: host_transport
                    .time_sig_denominator
                    .map(|value| value.max(1) as u32)
                    .unwrap_or(4),
                pos_samples: host_transport.pos_samples().unwrap_or(0),
                pos_beats: host_transport.pos_beats().unwrap_or(0.0),
            }
            .sanitized()
        };
        let playing = transport.playing;
        if self.was_playing && !playing {
            self.slot.request_all_notes_off();
        }
        self.was_playing = playing;

        // Copy the DAW MIDI input into the slot's preallocated buffer (no allocation).
        self.slot.clear_midi_input();
        while let Some(event) = context.next_event() {
            if let Some(midi) = midi_from_plugin_event(event) {
                self.slot.push_midi_input(midi);
            }
        }

        // Read the 32 generic host parameters (atomically updated by nih-plug) into a stack
        // array, then delegate to the slot which only uses atomics, preallocated buffers and
        // lock-free MIDI buffers (see `PluginSlot::process_block`). The buffer already holds the
        // dry input.
        let num_samples = buffer.samples();
        if num_samples > 0 {
            let mut host_values = [0.0f32; EXPOSED_PARAMETER_COUNT];
            for (index, param) in self.params.generic.iter().enumerate() {
                if let Some(slot) = host_values.get_mut(index) {
                    let value = param.value.value();
                    *slot = if value.is_finite() {
                        value.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
            // Copy the DAW auxiliary (sidechain) input channels without allocating. The graph
            // Input node exposes them on its "Sidechain" output port.
            let AuxiliaryBuffers { inputs, outputs } = aux;
            let mut sidechain_channels: [&[f32]; 2] = [&[], &[]];
            if let Some(aux_input) = inputs.first() {
                for (slot, channel) in sidechain_channels
                    .iter_mut()
                    .zip(aux_input.as_slice_immutable().iter())
                {
                    let len = channel.len().min(num_samples);
                    *slot = &channel[..len];
                }
            }
            // Gather every DAW output channel without allocating: the main stereo pair first,
            // then each auxiliary stereo output bus in order. This matches the Output node's
            // stereo ports (port 0 = main output, port i = auxiliary output i).
            let mut output_slots: [std::mem::MaybeUninit<&mut [f32]>; DAW_OUTPUT_CHANNELS] =
                std::array::from_fn(|_| std::mem::MaybeUninit::uninit());
            let mut output_channel_count = 0usize;
            for channel in buffer.as_slice().iter_mut() {
                if output_channel_count >= DAW_OUTPUT_CHANNELS {
                    break;
                }
                output_slots[output_channel_count].write(&mut **channel);
                output_channel_count += 1;
            }
            for aux_output in outputs.iter_mut() {
                for channel in aux_output.as_slice().iter_mut() {
                    if output_channel_count >= DAW_OUTPUT_CHANNELS {
                        break;
                    }
                    output_slots[output_channel_count].write(&mut **channel);
                    output_channel_count += 1;
                }
            }
            // SAFETY: every element of `output_slots[..output_channel_count]` was written exactly
            // once in the loops above, `MaybeUninit<T>` has the same layout as `T`, and each
            // gathered slice points to a distinct host output channel valid for this process call.
            let output_channels: &mut [&mut [f32]] = unsafe {
                std::slice::from_raw_parts_mut(
                    output_slots.as_mut_ptr().cast::<&mut [f32]>(),
                    output_channel_count,
                )
            };
            // The DAW macro pool parameters already forward their values to the macro atomics
            // through lock-free callbacks (`MacroPoolRouter`), so the audio thread only reads
            // atomics inside the graph (no extra array copy or lock).
            self.slot.process_block_with_transport_and_sidechain(
                output_channels,
                &sidechain_channels,
                num_samples,
                &host_values,
                transport,
            );
        }

        // Forward MIDI produced by the graph back to the DAW.
        for &event in self.slot.midi_output() {
            if let Some(note_event) = midi_to_plugin_event(event) {
                context.send_event(note_event);
            }
        }
        ProcessStatus::Normal
    }

    fn deactivate(&mut self) {
        // Non-audio thread: hand the active hosted graph back to the loader for disposal. The
        // loader then captures the latest hosted-plugin states into the persisted patch before
        // stopping the instances (needed by the standalone autosave below).
        self.slot.deactivate();
        // Standalone: save the session after the loader captured the live hosted-plugin states
        // (snapshot waits for the loader's queued Deactivate + CaptureStates commands).
        if V::STANDALONE_AUTOSAVE {
            save_standalone_autosave(&self.params);
        }
    }
}

/// Converts a MIDI event coming from the DAW (nih-plug representation) to the internal type.
fn midi_from_plugin_event(event: NoteEvent<()>) -> Option<MidiEvent> {
    match event {
        NoteEvent::NoteOn {
            timing,
            voice_id,
            channel,
            note,
            velocity,
        } => Some(MidiEvent::NoteOn {
            offset: timing,
            channel,
            key: note,
            velocity,
            note_id: voice_id,
        }),
        NoteEvent::NoteOff {
            timing,
            voice_id,
            channel,
            note,
            velocity,
        } => Some(MidiEvent::NoteOff {
            offset: timing,
            channel,
            key: note,
            velocity,
            note_id: voice_id,
        }),
        NoteEvent::PolyPressure {
            timing,
            voice_id,
            channel,
            note,
            pressure,
        } => Some(MidiEvent::PolyPressure {
            offset: timing,
            channel,
            key: note,
            pressure: if pressure.is_finite() {
                pressure.clamp(0.0, 1.0)
            } else {
                0.0
            },
            note_id: voice_id,
        }),
        NoteEvent::MidiCC {
            timing,
            channel,
            cc,
            value,
        } => Some(MidiEvent::ControlChange {
            offset: timing,
            channel,
            controller: cc,
            value: if value.is_finite() {
                (value.clamp(0.0, 1.0) * 127.0).round() as u8
            } else {
                0
            },
        }),
        NoteEvent::MidiPitchBend {
            timing,
            channel,
            value,
        } => Some(MidiEvent::PitchBend {
            offset: timing,
            channel,
            value: if value.is_finite() {
                (value.clamp(0.0, 1.0) * 16383.0).round() as u16
            } else {
                8192
            },
        }),
        NoteEvent::MidiChannelPressure {
            timing,
            channel,
            pressure,
        } => Some(MidiEvent::ChannelPressure {
            offset: timing,
            channel,
            pressure: if pressure.is_finite() {
                pressure.clamp(0.0, 1.0)
            } else {
                0.0
            },
        }),
        NoteEvent::MidiProgramChange {
            timing,
            channel,
            program,
        } => Some(MidiEvent::ProgramChange {
            offset: timing,
            channel,
            program,
        }),
        _ => None,
    }
}

/// Converts an internal MIDI event to the nih-plug representation sent back to the DAW.
fn midi_to_plugin_event(event: MidiEvent) -> Option<NoteEvent<()>> {
    match event {
        MidiEvent::NoteOn {
            offset,
            channel,
            key,
            velocity,
            note_id,
        } => Some(NoteEvent::NoteOn {
            timing: offset,
            voice_id: note_id,
            channel,
            note: key,
            velocity,
        }),
        MidiEvent::NoteOff {
            offset,
            channel,
            key,
            velocity,
            note_id,
        } => Some(NoteEvent::NoteOff {
            timing: offset,
            voice_id: note_id,
            channel,
            note: key,
            velocity,
        }),
        MidiEvent::PolyPressure {
            offset,
            channel,
            key,
            pressure,
            note_id,
        } => Some(NoteEvent::PolyPressure {
            timing: offset,
            voice_id: note_id,
            channel,
            note: key,
            pressure,
        }),
        MidiEvent::ControlChange {
            offset,
            channel,
            controller,
            value,
        } => Some(NoteEvent::MidiCC {
            timing: offset,
            channel,
            cc: controller,
            value: value as f32 / 127.0,
        }),
        MidiEvent::PitchBend {
            offset,
            channel,
            value,
        } => Some(NoteEvent::MidiPitchBend {
            timing: offset,
            channel,
            value: value as f32 / 16383.0,
        }),
        MidiEvent::ChannelPressure {
            offset,
            channel,
            pressure,
        } => Some(NoteEvent::MidiChannelPressure {
            timing: offset,
            channel,
            pressure,
        }),
        MidiEvent::ProgramChange {
            offset,
            channel,
            program,
        } => Some(NoteEvent::MidiProgramChange {
            timing: offset,
            channel,
            program,
        }),
    }
}

impl<V: TogetherVariant> Vst3Plugin for AllTogetherPlugin<V> {
    const VST3_CLASS_ID: [u8; 16] = V::VST3_CLASS_ID;
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = V::VST3_SUBCATEGORIES;
}

impl<V: TogetherVariant> ClapPlugin for AllTogetherPlugin<V> {
    const CLAP_ID: &'static str = V::CLAP_ID;
    const CLAP_DESCRIPTION: Option<&'static str> = Some(V::CLAP_DESCRIPTION);
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = V::CLAP_FEATURES;
}

#[cfg(all(feature = "main-plugin", feature = "fx-plugin"))]
compile_error!("features `main-plugin` and `fx-plugin` are mutually exclusive: build one VST3/CLAP variant pair per library");

#[cfg(feature = "main-plugin")]
nih_export_vst3! { AllTogetherPlugin<StandardVariant> }

#[cfg(feature = "main-plugin")]
nih_export_clap! { AllTogetherPlugin<StandardVariant> }

#[cfg(feature = "fx-plugin")]
nih_export_vst3! { AllTogetherPlugin<FxVariant> }

#[cfg(feature = "fx-plugin")]
nih_export_clap! { AllTogetherPlugin<FxVariant> }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vst3_variants_declare_instrument_and_fx_subcategories() {
        assert_eq!(
            <AllTogetherPlugin<StandardVariant> as Plugin>::NAME,
            "AllTogetherPlugin"
        );
        assert_eq!(<AllTogetherPluginFx as Plugin>::NAME, "AllTogetherPlugin FX");
        assert_ne!(
            <AllTogetherPluginFx as Vst3Plugin>::VST3_CLASS_ID,
            <AllTogetherPlugin<StandardVariant> as Vst3Plugin>::VST3_CLASS_ID
        );
        assert_eq!(
            <AllTogetherPlugin<StandardVariant> as Vst3Plugin>::VST3_SUBCATEGORIES,
            &[Vst3SubCategory::Instrument]
        );
        assert!(!<AllTogetherPlugin<StandardVariant> as Vst3Plugin>::VST3_SUBCATEGORIES
            .contains(&Vst3SubCategory::Fx));
        assert_eq!(
            <AllTogetherPluginFx as Vst3Plugin>::VST3_SUBCATEGORIES,
            &[Vst3SubCategory::Fx]
        );
        assert!(!<AllTogetherPluginFx as Vst3Plugin>::VST3_SUBCATEGORIES
            .contains(&Vst3SubCategory::Instrument));
        assert_eq!(
            [
                FxVariant::STANDALONE_AUTOSAVE,
                StandaloneVariant::STANDALONE_AUTOSAVE
            ],
            [false, true]
        );
        assert_eq!(
            <AllTogetherPluginStandalone as Plugin>::NAME,
            "AllTogetherPlugin"
        );
    }

    #[test]
    fn clap_variants_expose_distinct_ids_and_instrument_or_fx_features() {
        let standard_id = <AllTogetherPlugin<StandardVariant> as ClapPlugin>::CLAP_ID;
        let fx_id = <AllTogetherPluginFx as ClapPlugin>::CLAP_ID;
        assert_eq!(standard_id, "com.together.together-plugin");
        assert_eq!(fx_id, "com.together.together-plugin-fx");
        assert_ne!(standard_id, fx_id);
        let standard_features = <AllTogetherPlugin<StandardVariant> as ClapPlugin>::CLAP_FEATURES;
        let fx_features = <AllTogetherPluginFx as ClapPlugin>::CLAP_FEATURES;
        assert!(standard_features.contains(&ClapFeature::Instrument));
        assert!(standard_features.contains(&ClapFeature::AudioEffect));
        assert!(!fx_features.contains(&ClapFeature::Instrument));
        assert!(fx_features.contains(&ClapFeature::AudioEffect));
        assert!(<AllTogetherPluginFx as ClapPlugin>::CLAP_DESCRIPTION
            .is_some_and(|description| description.contains("FX")));
    }

    #[test]
    fn pending_host_edits_keeps_latest_value_per_parameter_and_clears_mask() {
        let pending = PendingHostEdits::new();
        assert_eq!(pending.take_mask(), 0);

        pending.record(0, 0.25);
        pending.record(0, 0.75);
        pending.record(5, 2.0); // clamped to 1.0
        pending.record(7, f64::NAN); // ignored
        let mask = pending.take_mask();
        assert_eq!(mask, (1 << 0) | (1 << 5));
        assert!((pending.value(0) - 0.75).abs() < 1e-6);
        assert!((pending.value(5) - 1.0).abs() < 1e-6);
        assert_eq!(pending.take_mask(), 0);

        // A parameter edited again is reported again.
        pending.record(31, -1.0);
        assert_eq!(pending.take_mask(), 1 << 31);
        assert_eq!(pending.value(31), 0.0);

        // The slot callback installed for hosted UI edits feeds the same pending table.
        let forwarded = Arc::new(PendingHostEdits::new());
        let callback = make_host_edit_callback(Arc::clone(&forwarded));
        callback(3, 0.5);
        assert_eq!(forwarded.take_mask(), 1 << 3);
        assert!((forwarded.value(3) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn generic_params_start_from_restored_host_values() {
        let host_params = Arc::new(HostParamState::new());
        let mut values = [0.0f32; EXPOSED_PARAMETER_COUNT];
        values[0] = 0.5;
        values[5] = 0.7072;
        values[31] = 0.37;
        let mask = (1u32 << 0) | (1u32 << 5) | (1u32 << 31);
        host_params.restore_values_and_touched(&values, mask);
        let param = GenericParam::new(0, &host_params);
        assert!((param.value.value() - 0.5).abs() < 1e-6);
        let param = GenericParam::new(5, &host_params);
        assert!((param.value.value() - 0.7072).abs() < 1e-6);
        let param = GenericParam::new(31, &host_params);
        assert!((param.value.value() - 0.37).abs() < 1e-6);
        let param = GenericParam::new(1, &host_params);
        assert!(param.value.value().abs() < 1e-6);
        // Constructing the nih-plug parameters must not mark additional slots as touched.
        assert_eq!(host_params.touched_mask(), mask);
    }

    #[test]
    fn midi_event_conversion_round_trips_every_variant() {
        let events = [
            MidiEvent::NoteOn {
                offset: 3,
                channel: 2,
                key: 69,
                velocity: 0.5,
                note_id: Some(7),
            },
            MidiEvent::NoteOff {
                offset: 4,
                channel: 2,
                key: 69,
                velocity: 0.25,
                note_id: None,
            },
            MidiEvent::PolyPressure {
                offset: 5,
                channel: 2,
                key: 60,
                pressure: 0.75,
                note_id: Some(9),
            },
            MidiEvent::ControlChange {
                offset: 6,
                channel: 2,
                controller: 7,
                value: 64,
            },
            MidiEvent::PitchBend {
                offset: 7,
                channel: 2,
                value: 8192,
            },
            MidiEvent::ChannelPressure {
                offset: 8,
                channel: 2,
                pressure: 0.25,
            },
            MidiEvent::ProgramChange {
                offset: 9,
                channel: 2,
                program: 5,
            },
        ];
        for event in events {
            let note_event = midi_to_plugin_event(event).expect("convert to nih-plug event");
            let back = midi_from_plugin_event(note_event).expect("convert back to MidiEvent");
            assert_eq!(back, event);
        }
        assert!(midi_to_plugin_event(MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 1.0,
            note_id: None,
        })
        .is_some());
    }

    #[test]
    fn graph_patch_is_persisted_as_json_in_nih_plug_params_fields() {
        use crate::patch::{SavedPatch, PATCH_FORMAT_VERSION};

        let plugin = AllTogetherPlugin::<StandardVariant>::default();
        let params = plugin.params();
        let fields = params.serialize_fields();
        let graph_json = fields.get("graph").expect("persisted 'graph' field");
        let saved: SavedPatch =
            serde_json::from_str(graph_json).expect("persisted graph field is JSON");
        assert_eq!(saved.version, PATCH_FORMAT_VERSION);
        assert_eq!(saved.title, "My Patch");
        assert_eq!(saved.nodes.len(), 2);
        assert_eq!(saved.nodes[0].id, host_core::graph::INPUT_NODE_ID);
        assert_eq!(saved.nodes[1].id, host_core::graph::OUTPUT_NODE_ID);
        assert_eq!(saved.connections.len(), 1);

        // Deserializing the nih-plug fields on another instance restores the persisted patch
        // through `PersistentField::set` and posts the restore command to the loader thread.
        let plugin2 = AllTogetherPlugin::<StandardVariant>::default();
        let params2 = plugin2.params();
        let mut restored_fields = params2.serialize_fields();
        restored_fields.insert("graph".to_string(), graph_json.clone());
        params2.deserialize_fields(&restored_fields);
        let fields_after = params2.serialize_fields();
        assert_eq!(
            fields_after.get("graph"),
            Some(graph_json),
            "patch must round-trip through nih-plug fields unchanged"
        );
    }
}
