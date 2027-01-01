//! The format-agnostic plugin instance trait and its data types.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::error::Result;
use crate::midi::MidiEvent;
use crate::modules::TransportState;

/// Backend-native parameter identifier (for VST3, a `ParamID`).
pub type ParamId = u32;

/// A parameter change sent to the hosted plugin inside an audio block.
///
/// This is the format-agnostic counterpart of VST3 `IParameterChanges` / `IParamValueQueue` or
/// CLAP parameter events. The value is normalized (`0.0..=1.0`) and `sample_offset` is the offset
/// inside the current block (clamped by the backend to the block length).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamChange {
    pub id: ParamId,
    pub normalized: f64,
    pub sample_offset: u32,
}

/// Callback invoked when the user changes a parameter from the **hosted plugin's own interface**
/// (for VST3, this is `IComponentHandler::performEdit`; for CLAP, this is a `ParamValue` output
/// event emitted during `process()`).
///
/// The callback receives the backend-native parameter id and its new normalized value. For VST3
/// it is invoked on the plugin's UI thread; for CLAP it is invoked from the audio thread right
/// after `process()` returns. Implementations must therefore be realtime-safe when a CLAP plugin
/// is hosted (lock-free, no allocation, no blocking) and must never call back into the hosted
/// plugin.
pub type ParameterEditCallback = Arc<dyn Fn(ParamId, f64) + Send + Sync>;

/// Handle to a hosted plugin's editor window, shared between the plugin instance and the host
/// user interface.
///
/// The host UI thread drives the floating window through this handle while the plugin instance
/// keeps processing on the audio thread. None of these methods may be called on the audio thread;
/// the editor itself runs its own UI thread (see [`PluginEditor::open`]).
pub trait PluginEditor: Send + Sync {
    /// Whether the floating editor window is currently open.
    fn is_open(&self) -> bool;

    /// Requests the floating editor window to open. Returns once the request is accepted; the
    /// window itself is created on its own UI thread. Must be called from a non-audio thread.
    fn open(&self) -> Result<()>;

    /// Asks the editor window to close without waiting for its thread to finish.
    fn close(&self);

    /// Closes the editor window and waits until the native view has been detached and released.
    /// Must not be called from the audio thread or from the editor window's own thread.
    fn wait_closed(&self);

    /// Renders the editor window's client area to a PNG image file at `path`.
    fn capture(&self, path: &Path) -> Result<()>;

    /// Returns and clears the last asynchronous editor error (window creation or attachment).
    fn take_error(&self) -> Option<String>;
}

/// Supported plugin formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginFormat {
    Vst3,
    Clap,
}

impl PluginFormat {
    /// Short human-readable name ("VST3", "CLAP").
    pub fn as_str(self) -> &'static str {
        match self {
            PluginFormat::Vst3 => "VST3",
            PluginFormat::Clap => "CLAP",
        }
    }
}

/// General information about a loaded plugin instance.
#[derive(Debug, Clone)]
pub struct InstanceInfo {
    /// Plugin identifier inside its binary/bundle: VST3 class id (32 hex digits) or CLAP plugin
    /// id (`com.vendor.plugin`). Saved with the graph so a restored node can be matched to the
    /// same plugin.
    pub plugin_id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub format: PluginFormat,
    /// Resolved path of the loaded binary (DLL / `.clap`).
    pub path: PathBuf,
}

/// Description of an audio bus declared by a plugin.
#[derive(Debug, Clone)]
pub struct AudioBusInfo {
    pub name: String,
    pub channel_count: usize,
    pub is_main: bool,
}

/// Description of a MIDI (note) port declared by a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPortInfo {
    pub name: String,
    pub is_main: bool,
}

/// Format-agnostic description of a plugin parameter.
#[derive(Debug, Clone)]
pub struct PluginParamInfo {
    pub id: ParamId,
    pub title: String,
    pub short_title: String,
    pub units: String,
    pub step_count: i32,
    pub default_normalized: f64,
    pub can_automate: bool,
    pub read_only: bool,
    pub hidden: bool,
    pub is_bypass: bool,
}

/// One audio input bus: one slice per channel, each slice holding `num_samples` samples.
pub struct AudioInputBus<'a> {
    pub channels: &'a [&'a [f32]],
}

/// One audio output bus: one mutable slice per channel.
pub struct AudioOutputBus<'a> {
    pub channels: &'a mut [&'a mut [f32]],
}

/// Everything a plugin needs to process one block.
///
/// All slices are preallocated by the caller; a backend must not allocate inside `process()`.
pub struct ProcessBuffers<'a> {
    /// Number of samples to process in this block (must not exceed the configured maximum).
    pub num_samples: usize,
    /// One entry per audio input bus, matching the plugin's declared input layout.
    pub inputs: &'a [AudioInputBus<'a>],
    /// One entry per audio output bus, matching the plugin's declared output layout.
    pub outputs: &'a mut [AudioOutputBus<'a>],
    /// MIDI events coming into the plugin for this block, ordered by offset.
    pub midi_in: &'a [MidiEvent],
    /// Buffer receiving MIDI events produced by the plugin (cleared by the backend before use).
    pub midi_out: &'a mut Vec<MidiEvent>,
    /// Parameter changes to apply during this block (ordered by offset). Backends translate them
    /// to their native format without allocating.
    pub param_changes: &'a [ParamChange],
    /// DAW transport information for this block (tempo, time signature, position, play state).
    /// Backends forward it through their native process context/transport event.
    pub transport: TransportState,
}

/// Common interface implemented by every plugin backend (VST3, CLAP).
///
/// A `PluginInstance` owns the loaded plugin. It is `Send` so it can be moved to another thread
/// between blocks (loading, configuring and stopping still belong to the non-audio thread for
/// VST3/CLAP safety rules; `process` is called from the audio thread).
pub trait PluginInstance: Send {
    /// General information about the loaded plugin.
    fn info(&self) -> &InstanceInfo;

    /// Audio input buses declared by the plugin.
    fn audio_input_buses(&self) -> &[AudioBusInfo];

    /// Audio output buses declared by the plugin.
    fn audio_output_buses(&self) -> &[AudioBusInfo];

    /// MIDI input ports declared by the plugin.
    fn midi_input_ports(&self) -> &[MidiPortInfo] {
        &[]
    }

    /// MIDI output ports declared by the plugin.
    fn midi_output_ports(&self) -> &[MidiPortInfo] {
        &[]
    }

    /// Configures the sample rate and maximum block size, activates the plugin and prepares its
    /// audio buffers. Must be called before [`PluginInstance::start`] and must not run on the
    /// audio thread.
    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()>;

    /// Starts processing after [`PluginInstance::configure`] (VST3 `setProcessing(true)`).
    /// Parameters should be set before this call when possible.
    fn start(&mut self) -> Result<()>;

    /// Processes one block of audio (and MIDI). Safe to call from the audio thread: no
    /// allocation, no locking, no I/O, no logging and no panicking.
    fn process(&mut self, buffers: &mut ProcessBuffers<'_>) -> Result<()>;

    /// Stops and releases everything, including unloading the plugin binary. Idempotent; the
    /// instance cannot be used afterwards.
    fn stop(&mut self);

    /// Reported processing latency in samples.
    fn latency_samples(&self) -> u32;

    /// Shared flag set by the plugin when it signals that its latency may have changed (VST3
    /// `IComponentHandler::restartComponent(kLatencyChanged)`, CLAP `host_latency.changed()`).
    ///
    /// The host polls this lock-free flag from its loader thread and re-reads
    /// [`PluginInstance::latency_samples`] when it is set; reading the flag never touches the
    /// plugin instance itself. Returns `None` when the backend has no such notification.
    fn latency_change_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Shared flag set by a CLAP plugin when it requests its `on_main_thread` callback. Polled
    /// lock-free by the loader; `service_host_callback` is then called while audio is paused.
    fn host_callback_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Returns a thread-safe closure servicing a pending `on_main_thread` request on the loader
    /// thread without touching the audio-owned instance state (CLAP main-thread handle).
    fn host_callback_service(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }

    /// Lock-free flag set by the plugin when it asks the host to restart / reconfigure it
    /// (CLAP `host.request_restart()`, parameter or audio-port rescan). Polled by the loader
    /// without touching the instance; when set, the loader reconfigures the plugin while audio
    /// is paused so its parameter and bus lists are re-queried.
    fn restart_request_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Clears the restart request flag. Called on the loader thread while the audio thread is
    /// parked, before reconfiguring the plugin.
    fn take_restart_request(&mut self) -> bool {
        false
    }

    /// Lock-free flag set when the plugin reports that parameter values or titles changed
    /// (VST3 `restartComponent(kParamValuesChanged | kParamTitlesChanged)`). The host refreshes
    /// its cached parameter metadata/values while audio is paused, without recreating the
    /// instance.
    fn parameter_refresh_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Clears the parameter refresh flag. Called on the loader thread while the audio thread is
    /// parked.
    fn take_parameter_refresh(&mut self) -> bool {
        false
    }

    /// Number of exposed parameters.
    fn parameter_count(&self) -> usize;

    /// Metadata of the parameter at `index` (`0..parameter_count()`).
    fn parameter_info(&self, index: usize) -> Result<PluginParamInfo>;

    /// Current normalized value (`0.0..=1.0`) of a parameter.
    fn parameter_value(&self, id: ParamId) -> Result<f64>;

    /// Sets a parameter from its normalized value (`0.0..=1.0`).
    fn set_parameter(&mut self, id: ParamId, normalized: f64) -> Result<()>;

    /// Registers (or clears with `None`) the callback notified when the hosted plugin's own
    /// interface changes a parameter. Must not be called on the audio thread. The callback itself
    /// is invoked by the backend from the plugin's UI thread (VST3) or from the audio thread at
    /// the end of `process()` (CLAP); it must be realtime-safe for CLAP.
    fn set_parameter_edit_callback(&mut self, callback: Option<ParameterEditCallback>);

    /// Human-readable (plugin-provided) display string for a normalized parameter value.
    fn parameter_display(&self, id: ParamId, normalized: f64) -> Result<String>;

    /// Converts a normalized parameter value to the plugin's plain value.
    fn parameter_normalized_to_plain(&self, id: ParamId, normalized: f64) -> Result<f64>;

    /// Converts a plain parameter value to the normalized value (`0.0..=1.0`).
    fn parameter_plain_to_normalized(&self, id: ParamId, plain: f64) -> Result<f64>;

    /// Serializes the complete plugin state (component + controller when separate).
    fn state(&self) -> Result<Vec<u8>>;

    /// Restores a state previously produced by [`PluginInstance::state`].
    fn set_state(&mut self, data: &[u8]) -> Result<()>;

    /// Whether the plugin offers an editor view.
    fn has_editor(&self) -> bool;

    /// Shared handle to the plugin's editor window, when the backend provides one. The handle can
    /// be kept and driven from the main/UI thread independently of this instance. Must not be
    /// called from the audio thread.
    fn editor(&self) -> Option<Arc<dyn PluginEditor>> {
        None
    }

    /// Opens the plugin editor (implemented in milestone 4 for VST3). Prefer [`Self::editor`]
    /// from the UI thread: this method cannot be called while the instance is owned by the audio
    /// thread.
    fn open_editor(&mut self) -> Result<()>;

    /// Closes the plugin editor.
    fn close_editor(&mut self) -> Result<()>;
}
