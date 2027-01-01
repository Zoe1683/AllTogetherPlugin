//! CLAP plugin instance: lifecycle, audio processing, parameters, state and editor handle.
//!
//! Uses `clack-host` (safe wrappers over the CLAP ABI) and `clack-extensions` (host side of the
//! standard extensions). The plugin is loaded, configured and stopped on non-audio threads; the
//! audio thread only calls [`StartedPluginAudioProcessor::process`] through [`ClapInstance::process`],
//! which neither allocates nor locks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clack_extensions::audio_ports::{AudioPortFlags, AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::gui::{GuiApiType, GuiConfiguration, PluginGui};
use clack_extensions::latency::PluginLatency;
use clack_extensions::note_ports::{
    NoteDialect, NoteDialects, NotePortInfoBuffer, PluginNotePorts,
};
use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_extensions::state::PluginState;
use clack_host::events::event_types::{
    MidiEvent as ClapRawMidiEvent, NoteExpressionEvent, NoteExpressionType, NoteOffEvent,
    NoteOnEvent, ParamValueEvent, TransportEvent, TransportFlags,
};
use clack_host::events::io::{OutputEventBuffer, TryPushError};
use clack_host::events::{EventFlags, EventHeader, UnknownEvent};
use clack_host::utils::{BeatTime, SecondsTime};
use clack_host::events::spaces::CoreEventSpace;
use clack_host::events::Match;
use clack_host::prelude::{
    AudioPortBuffer, AudioPortBufferType, AudioPorts, ClapId, EventBuffer, HostInfo, InputChannel,
    InputEvents, OutputEvents, Pckn, PluginAudioConfiguration, PluginInstance, PluginSharedHandle,
    StartedPluginAudioProcessor, StoppedPluginAudioProcessor,
};
use clack_host::utils::Cookie;

use crate::error::{HostError, Result};
use crate::i18n::tr;
use crate::tr_fmt;
use crate::instance::{
    AudioBusInfo, InstanceInfo, MidiPortInfo, ParameterEditCallback, PluginEditor, PluginFormat,
    PluginInstance as PluginInstanceTrait, PluginParamInfo, ProcessBuffers,
};
use crate::midi::MidiEvent;

use super::editor::ClapEditor;
use super::host::{ClapHost, ClapHostControl, ClapHostMain, ClapHostShared, ClapMain};
use super::library::{load_entry, resolve_clap_binary};

const HOST_NAME: &str = "AllTogetherPlugin";
const HOST_VENDOR: &str = "AllTogetherPlugin";
const HOST_URL: &str = "https://example.invalid/together-plugin";
const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum number of events written into the preallocated input/output event buffers per block.
/// Any event beyond this limit is dropped instead of allocating on the audio thread.
const EVENT_CAPACITY: usize = 512;

/// Bounded wrapper around clack's `EventBuffer`: unlike its `OutputEventBuffer` implementation
/// (which never reports `Full` and lets the backing `Vec` grow during `process()`), this drops
/// excess output events once the preallocated event count is reached.
struct BoundedOutputEvents {
    buffer: EventBuffer,
    max_events: usize,
}

impl BoundedOutputEvents {
    fn with_capacity(events: usize) -> Self {
        Self {
            buffer: EventBuffer::with_capacity(events),
            max_events: events,
        }
    }

    fn clear(&mut self) {
        self.buffer.clear();
    }

    fn iter(&self) -> impl Iterator<Item = &UnknownEvent> {
        self.buffer.iter()
    }
}

impl OutputEventBuffer for BoundedOutputEvents {
    fn try_push(
        &mut self,
        event: &UnknownEvent,
    ) -> std::result::Result<(), TryPushError> {
        if self.buffer.len() as usize >= self.max_events {
            return Err(TryPushError::new());
        }
        self.buffer.push(event);
        Ok(())
    }
}

/// Cached CLAP parameter metadata (plain value range + format-agnostic description).
#[derive(Debug, Clone)]
struct ClapParamMeta {
    info: PluginParamInfo,
    min: f64,
    max: f64,
    /// Opaque plugin-provided parameter cookie (`clap_param_info.cookie`). It must be echoed in
    /// every `clap_event_param_value` event: some plugins dereference it directly.
    cookie: Cookie,
}

impl ClapParamMeta {
    /// CLAP plain value -> normalized `0..=1`.
    fn normalize(&self, plain: f64) -> f64 {
        let range = self.max - self.min;
        if range.is_finite() && range > 0.0 && plain.is_finite() {
            ((plain - self.min) / range).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Normalized `0..=1` -> CLAP plain value.
    fn denormalize(&self, normalized: f64) -> f64 {
        let normalized = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let range = self.max - self.min;
        if !range.is_finite() || range <= 0.0 {
            return self.min;
        }
        if self.info.step_count > 0 {
            // Stepped/bool parameters only accept discrete plain values; round to the nearest
            // legal step instead of sending fractional values between steps.
            let steps = self.info.step_count as f64;
            let step = (normalized * steps).round().clamp(0.0, steps);
            self.min + (step / steps) * range
        } else {
            self.min + normalized * range
        }
    }
}

/// Builds a CLAP parameter-value event carrying the plugin's parameter cookie (`get_info`).
///
/// # Safety
/// The cookie must still belong to the parameter `id` of the live plugin instance. We never issue
/// a full parameter rescan while an instance is alive, so the cached cookie stays valid for the
/// lifetime of the instance and of the event (which is consumed synchronously in `process`/`flush`).
fn param_value_event(
    time: u32,
    id: ClapId,
    meta: &ClapParamMeta,
    plain: f64,
    cookie_valid: bool,
) -> ParamValueEvent {
    let event = ParamValueEvent::new(time, id, Pckn::match_all(), plain);
    if !cookie_valid {
        // A pending parameter rescan may have invalidated plugin-side cookies: send an empty
        // cookie (explicitly allowed by the CLAP safety contract) instead of a dangling one.
        return event;
    }
    // SAFETY: see the function contract above; `meta.cookie` was read from `clap_plugin_params`
    // for this exact parameter id and the plugin has not been asked to rescan its parameters.
    unsafe { event.with_cookie(meta.cookie) }
}

/// Audio processing lifecycle state of the plugin instance.
enum ProcessorState {
    /// Not activated yet (or deactivated after a failed re-configuration).
    Inactive,
    /// Activated, processing not started yet (`configure()` was called).
    Stopped(StoppedPluginAudioProcessor<ClapHost>),
    /// Processing started (`start()` was called); used on the audio thread.
    Started(StartedPluginAudioProcessor<ClapHost>),
}

/// Iterator over the channels of one input port, yielding mutable scratch buffers.
struct InputChannelIter<'a> {
    channels: std::slice::IterMut<'a, Vec<f32>>,
    num_samples: usize,
}

impl<'a> Iterator for InputChannelIter<'a> {
    type Item = InputChannel<'a, f32>;

    fn next(&mut self) -> Option<Self::Item> {
        let buffer = self.channels.next()?;
        let len = self.num_samples.min(buffer.len());
        Some(InputChannel::from_buffer(&mut buffer[..len], false))
    }
}

type InputPortBuffer<'a> = AudioPortBuffer<
    InputChannelIter<'a>,
    std::iter::Empty<InputChannel<'a, f64>>,
>;

/// Iterator over the input ports (exact-size, allocation-free).
struct InputPortsIter<'a> {
    remaining: &'a mut [Vec<f32>],
    counts: &'a [usize],
    num_samples: usize,
    index: usize,
}

impl<'a> Iterator for InputPortsIter<'a> {
    type Item = InputPortBuffer<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let count = *self.counts.get(self.index)?;
        self.index += 1;
        let remaining = std::mem::take(&mut self.remaining);
        let (head, tail) = remaining.split_at_mut(count.min(remaining.len()));
        self.remaining = tail;
        let channels = InputChannelIter {
            channels: head.iter_mut(),
            num_samples: self.num_samples,
        };
        Some(AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::F32(channels),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.counts.len().saturating_sub(self.index);
        (left, Some(left))
    }
}

impl ExactSizeIterator for InputPortsIter<'_> {}

/// Iterator over the channels of one output port, yielding mutable scratch buffers.
struct OutputChannelIter<'a> {
    channels: std::slice::IterMut<'a, Vec<f32>>,
    num_samples: usize,
}

impl<'a> Iterator for OutputChannelIter<'a> {
    type Item = &'a mut [f32];

    fn next(&mut self) -> Option<Self::Item> {
        let buffer = self.channels.next()?;
        let len = self.num_samples.min(buffer.len());
        Some(&mut buffer[..len])
    }
}

type OutputPortBuffer<'a> =
    AudioPortBuffer<OutputChannelIter<'a>, std::iter::Empty<&'a mut [f64]>>;

/// Iterator over the output ports (exact-size, allocation-free).
struct OutputPortsIter<'a> {
    remaining: &'a mut [Vec<f32>],
    counts: &'a [usize],
    num_samples: usize,
    index: usize,
}

impl<'a> Iterator for OutputPortsIter<'a> {
    type Item = OutputPortBuffer<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let count = *self.counts.get(self.index)?;
        self.index += 1;
        let remaining = std::mem::take(&mut self.remaining);
        let (head, tail) = remaining.split_at_mut(count.min(remaining.len()));
        self.remaining = tail;
        let channels = OutputChannelIter {
            channels: head.iter_mut(),
            num_samples: self.num_samples,
        };
        Some(AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::F32(channels),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.counts.len().saturating_sub(self.index);
        (left, Some(left))
    }
}

impl ExactSizeIterator for OutputPortsIter<'_> {}

fn plugin_params_ext(plugin: &PluginInstance<ClapHost>) -> Option<PluginParams> {
    let shared: PluginSharedHandle<'_> = plugin.plugin_shared_handle();
    shared.get_extension::<PluginParams>()
}

fn query_audio_buses(
    plugin: &mut PluginInstance<ClapHost>,
    is_input: bool,
) -> Result<Vec<AudioBusInfo>> {
    let ext: Option<PluginAudioPorts> = {
        let shared = plugin.plugin_shared_handle();
        shared.get_extension::<PluginAudioPorts>()
    };
    let Some(ext) = ext else {
        return Ok(Vec::new());
    };
    let handle = plugin.plugin_handle();
    let count = ext.count(&handle, is_input);
    let mut buses = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut buffer = AudioPortInfoBuffer::new();
        let Some(info) = ext.get(&handle, index, is_input, &mut buffer) else {
            continue;
        };
        buses.push(AudioBusInfo {
            name: String::from_utf8_lossy(info.name).into_owned(),
            channel_count: info.channel_count as usize,
            is_main: info.flags.contains(AudioPortFlags::IS_MAIN) || index == 0,
        });
    }
    Ok(buses)
}

fn query_parameters(plugin: &mut PluginInstance<ClapHost>) -> Result<Vec<ClapParamMeta>> {
    let ext: Option<PluginParams> = {
        let shared = plugin.plugin_shared_handle();
        shared.get_extension::<PluginParams>()
    };
    let Some(ext) = ext else {
        return Ok(Vec::new());
    };
    let handle = plugin.plugin_handle();
    let count = ext.count(&handle);
    let mut params = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut buffer = ParamInfoBuffer::new();
        let Some(info) = ext.get_info(&handle, index, &mut buffer) else {
            continue;
        };
        let min = info.min_value;
        let max = info.max_value;
        let range = max - min;
        let normalize = |plain: f64| -> f64 {
            if range.is_finite() && range > 0.0 && plain.is_finite() {
                ((plain - min) / range).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let flags = info.flags;
        let name = String::from_utf8_lossy(info.name).into_owned();
        let stepped = flags.contains(ParamInfoFlags::IS_STEPPED);
        let step_count = if stepped {
            if range.is_finite() && range >= 1.0 {
                range.round().min(i32::MAX as f64) as i32
            } else {
                1
            }
        } else {
            0
        };
        let param_info = PluginParamInfo {
            id: info.id.get(),
            title: name.clone(),
            short_title: name,
            units: String::new(),
            step_count,
            default_normalized: normalize(info.default_value),
            can_automate: flags.contains(ParamInfoFlags::IS_AUTOMATABLE),
            read_only: flags.contains(ParamInfoFlags::IS_READONLY),
            hidden: flags.contains(ParamInfoFlags::IS_HIDDEN),
            is_bypass: flags.contains(ParamInfoFlags::IS_BYPASS),
        };
        params.push(ClapParamMeta {
            info: param_info,
            min,
            max,
            cookie: info.cookie,
        });
    }
    Ok(params)
}

fn query_midi_ports(
    plugin: &mut PluginInstance<ClapHost>,
    is_input: bool,
) -> Result<(Vec<MidiPortInfo>, NoteDialects)> {
    let ext: Option<PluginNotePorts> = {
        let shared = plugin.plugin_shared_handle();
        shared.get_extension::<PluginNotePorts>()
    };
    let Some(ext) = ext else {
        return Ok((Vec::new(), NoteDialects::empty()));
    };
    let handle = plugin.plugin_handle();
    let count = ext.count(&handle, is_input);
    let mut ports = Vec::with_capacity(count as usize);
    let mut dialects = NoteDialects::empty();
    for index in 0..count {
        let mut buffer = NotePortInfoBuffer::new();
        let Some(info) = ext.get(&handle, index, is_input, &mut buffer) else {
            continue;
        };
        if index == 0 {
            dialects = info.supported_dialects;
        }
        ports.push(MidiPortInfo {
            name: String::from_utf8_lossy(info.name).into_owned(),
            is_main: index == 0,
        });
    }
    Ok((ports, dialects))
}

fn query_has_editor(plugin: &mut PluginInstance<ClapHost>) -> bool {
    let gui: Option<PluginGui> = {
        let shared = plugin.plugin_shared_handle();
        shared.get_extension::<PluginGui>()
    };
    let Some(gui) = gui else {
        return false;
    };
    let handle = plugin.plugin_handle();
    gui.is_api_supported(
        &handle,
        GuiConfiguration {
            api_type: GuiApiType::WIN32,
            is_floating: false,
        },
    )
}

/// Builds the sorted `(parameter id, index)` table used for binary-search parameter lookups
/// without allocating on the audio thread.
fn build_param_lookup(params: &[ClapParamMeta]) -> Vec<(u32, u32)> {
    let mut lookup: Vec<(u32, u32)> = params
        .iter()
        .enumerate()
        .map(|(index, meta)| (meta.info.id, index as u32))
        .collect();
    lookup.sort_unstable_by_key(|(id, _)| *id);
    lookup
}

/// Looks up parameter metadata by id using the precomputed sorted table.
fn param_meta<'a>(
    params: &'a [ClapParamMeta],
    lookup: &[(u32, u32)],
    id: u32,
) -> Option<&'a ClapParamMeta> {
    let slot = lookup
        .binary_search_by_key(&id, |(candidate, _)| *candidate)
        .ok()?;
    params.get(lookup[slot].1 as usize)
}

/// A loaded CLAP plugin instance.
///
/// The plugin's main-thread instance is owned by [`ClapMain`] (shared with the editor handle);
/// the audio processor is stored in `processor` and only touched by the audio thread in
/// `process()`. The mutex around the main instance is never locked on the audio thread.
pub struct ClapInstance {
    info: InstanceInfo,
    input_buses: Vec<AudioBusInfo>,
    output_buses: Vec<AudioBusInfo>,
    midi_input_ports: Vec<MidiPortInfo>,
    midi_output_ports: Vec<MidiPortInfo>,
    midi_input_dialects: NoteDialects,
    params: Vec<ClapParamMeta>,
    /// Sorted `(parameter id, index in `params`)` pairs for allocation-free binary-search
    /// lookup in `process()`.
    param_lookup: Vec<(u32, u32)>,
    main: Arc<ClapMain>,
    /// Set by the plugin through `clap_host_latency.changed()`; polled by the loader thread.
    latency_changed: Arc<AtomicBool>,
    host_callback_flag: Arc<AtomicBool>,
    params_rescanned: Arc<AtomicBool>,
    /// Set by the plugin when it requests a restart / parameter or port rescan.
    restart_flag: Arc<AtomicBool>,
    editor: Option<Arc<ClapEditor>>,
    processor: ProcessorState,
    max_block_size: usize,
    sample_rate: f64,
    input_channel_counts: Vec<usize>,
    output_channel_counts: Vec<usize>,
    input_scratch: Vec<Vec<f32>>,
    output_scratch: Vec<Vec<f32>>,
    input_ports: AudioPorts,
    output_ports: AudioPorts,
    input_events: EventBuffer,
    output_events: BoundedOutputEvents,
    /// Parameter values set with `set_parameter()` while the plugin is processing; sent as input
    /// events at offset 0 of the next `process()` call.
    pending_set: Vec<(u32, f64)>,
    edit_callback: Option<ParameterEditCallback>,
    stopped: bool,
}

impl ClapInstance {
    /// Loads the first plugin exposed by the CLAP library at `path` (`.clap` file).
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_id(path, "")
    }

    /// Loads the CLAP plugin identified by `plugin_id` from the library at `path` (`.clap`
    /// file). An empty `plugin_id` selects the first plugin descriptor with an id and a name.
    pub fn load_with_id(path: &Path, plugin_id: &str) -> Result<Self> {
        let binary: PathBuf = resolve_clap_binary(path)?;
        let entry = load_entry(&binary)?;

        let wanted = plugin_id.trim();
        let (plugin_id_cstr, name, vendor, version) = {
            let factory = entry.get_plugin_factory().ok_or_else(|| {
                HostError::Other(tr_fmt!(
                    "'{}' exposes no CLAP plugin factory",
                    "'{}' n'expose pas de fabrique de plugins CLAP",
                    binary.display()
                ))
            })?;
            let descriptor = if wanted.is_empty() {
                factory
                    .plugin_descriptors()
                    .find(|descriptor| descriptor.id().is_some() && descriptor.name().is_some())
            } else {
                factory
                    .plugin_descriptors()
                    .find(|descriptor| {
                        descriptor
                            .id()
                            .is_some_and(|id| id.to_bytes() == wanted.as_bytes())
                    })
            }
            .ok_or_else(|| {
                if wanted.is_empty() {
                    HostError::Other(tr_fmt!("no CLAP plugin in '{}'", "aucun plugin CLAP dans '{}'", binary.display()))
                } else {
                    HostError::Other(tr_fmt!(
                        "CLAP plugin '{}' not found in '{}'",
                        "plugin CLAP '{}' introuvable dans '{}'",
                        wanted,
                        binary.display()
                    ))
                }
            })?;
            let id = descriptor
                .id()
                .map(|id| id.to_owned())
                .ok_or_else(|| HostError::Other(tr("CLAP descriptor without an id", "descripteur CLAP sans identifiant").into()))?;
            let name = descriptor
                .name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let vendor = descriptor
                .vendor()
                .map(|vendor| vendor.to_string_lossy().into_owned())
                .unwrap_or_default();
            let version = descriptor
                .version()
                .map(|version| version.to_string_lossy().into_owned())
                .unwrap_or_default();
            (id, name, vendor, version)
        };

        let host_info = HostInfo::new(HOST_NAME, HOST_VENDOR, HOST_URL, HOST_VERSION)
            .map_err(|err| HostError::Other(tr_fmt!("invalid CLAP host info: {err}", "informations hôte CLAP invalides : {err}")))?;
        let control = Arc::new(ClapHostControl::new());
        let shared_control = Arc::clone(&control);
        let mut plugin = PluginInstance::<ClapHost>::new(
            move |_| ClapHostShared {
                control: Arc::clone(&shared_control),
            },
            |shared| ClapHostMain {
                control: Arc::clone(&shared.control),
            },
            &entry,
            &plugin_id_cstr,
            &host_info,
        )
        .map_err(|err| HostError::Other(tr_fmt!("could not create CLAP instance: {err}", "création de l'instance CLAP impossible : {err}")))?;

        let input_buses = query_audio_buses(&mut plugin, true)?;
        let output_buses = query_audio_buses(&mut plugin, false)?;
        let (midi_input_ports, midi_input_dialects) = query_midi_ports(&mut plugin, true)?;
        let (midi_output_ports, _) = query_midi_ports(&mut plugin, false)?;
        let params = query_parameters(&mut plugin)?;
        let param_lookup = build_param_lookup(&params);
        let has_editor = query_has_editor(&mut plugin);

        let latency_changed = Arc::clone(&control.latency_changed);
        let host_callback_flag = control.callback_flag();
        let params_rescanned = control.params_rescanned_flag();
        let restart_flag = control.restart_flag();
        let main = Arc::new(ClapMain::new(plugin));
        let editor = if has_editor {
            Some(Arc::new(ClapEditor::new(
                Arc::clone(&main),
                Arc::clone(&control.hwnd),
                name.clone(),
            )))
        } else {
            None
        };

        Ok(Self {
            info: InstanceInfo {
                plugin_id: plugin_id_cstr.to_string_lossy().into_owned(),
                name,
                vendor,
                version,
                format: PluginFormat::Clap,
                path: binary,
            },
            input_buses,
            output_buses,
            midi_input_ports,
            midi_output_ports,
            midi_input_dialects,
            params,
            param_lookup,
            main,
            latency_changed,
            host_callback_flag,
            params_rescanned,
            restart_flag,
            editor,
            processor: ProcessorState::Inactive,
            max_block_size: 0,
            sample_rate: 48_000.0,
            input_channel_counts: Vec::new(),
            output_channel_counts: Vec::new(),
            input_scratch: Vec::new(),
            output_scratch: Vec::new(),
            input_ports: AudioPorts::with_capacity(0, 0),
            output_ports: AudioPorts::with_capacity(0, 0),
            input_events: EventBuffer::new(),
            output_events: BoundedOutputEvents::with_capacity(EVENT_CAPACITY),
            pending_set: Vec::new(),
            edit_callback: None,
            stopped: false,
        })
    }

    fn meta(&self, id: u32) -> Option<&ClapParamMeta> {
        param_meta(&self.params, &self.param_lookup, id)
    }

    /// Runs `f` on the plugin's main-thread instance under the shared mutex.
    fn with_plugin<R>(
        &self,
        f: impl FnOnce(&mut PluginInstance<ClapHost>) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self.main.lock();
        let plugin = guard
            .as_mut()
            .ok_or(HostError::InvalidState(tr("the CLAP plugin is unloaded", "le plugin CLAP est déchargé")))?;
        f(plugin)
    }

    /// Stops processing, destroys the editor window, deactivates and releases the plugin instance
    /// (which unloads the DLL once the last handle is dropped). Idempotent.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        // The editor window must destroy the plugin GUI while the plugin instance is still alive.
        if let Some(editor) = self.editor.take() {
            editor.shutdown();
        }

        let state = std::mem::replace(&mut self.processor, ProcessorState::Inactive);
        let stopped_processor = match state {
            ProcessorState::Started(started) => Some(started.stop_processing()),
            ProcessorState::Stopped(stopped) => Some(stopped),
            ProcessorState::Inactive => None,
        };
        if let Some(stopped_processor) = stopped_processor {
            let mut guard = self.main.lock();
            if let Some(plugin) = guard.as_mut() {
                plugin.deactivate(stopped_processor);
            }
        }

        // Destroy the plugin instance and unload the library (last `PluginEntry` reference).
        let plugin = self.main.take();
        drop(plugin);

        self.pending_set.clear();
        self.input_scratch.clear();
        self.output_scratch.clear();
        self.input_ports = AudioPorts::with_capacity(0, 0);
        self.output_ports = AudioPorts::with_capacity(0, 0);
        self.input_events = EventBuffer::new();
        self.output_events = BoundedOutputEvents::with_capacity(EVENT_CAPACITY);
    }
}

impl Drop for ClapInstance {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, windows))]
impl ClapInstance {
    /// Test-only access to the concrete editor handle (lets editor tests inspect the HWND).
    pub(crate) fn concrete_editor(&self) -> Option<Arc<ClapEditor>> {
        self.editor.clone()
    }
}

/// Raw MIDI 1.0 bytes for an internal event (used for the CLAP MIDI dialect and for controllers,
/// which have no dedicated CLAP core event type).
fn clap_raw_midi_bytes(event: &MidiEvent) -> Option<[u8; 3]> {
    let channel = |channel: u8| channel & 0x0F;
    let scale7 = |value: f32| {
        if value.is_finite() {
            (value.clamp(0.0, 1.0) * 127.0).round().clamp(0.0, 127.0) as u8
        } else {
            0
        }
    };
    match *event {
        MidiEvent::NoteOn {
            channel: ch,
            key,
            velocity,
            ..
        } => Some([0x90 | channel(ch), key & 0x7F, scale7(velocity)]),
        MidiEvent::NoteOff {
            channel: ch,
            key,
            velocity,
            ..
        } => Some([0x80 | channel(ch), key & 0x7F, scale7(velocity)]),
        MidiEvent::PolyPressure {
            channel: ch,
            key,
            pressure,
            ..
        } => Some([0xA0 | channel(ch), key & 0x7F, scale7(pressure)]),
        MidiEvent::ControlChange {
            channel: ch,
            controller,
            value,
            ..
        } => Some([0xB0 | channel(ch), controller & 0x7F, value & 0x7F]),
        MidiEvent::ProgramChange {
            channel: ch,
            program,
            ..
        } => Some([0xC0 | channel(ch), program & 0x7F, 0]),
        MidiEvent::ChannelPressure {
            channel: ch,
            pressure,
            ..
        } => Some([0xD0 | channel(ch), scale7(pressure), 0]),
        MidiEvent::PitchBend {
            channel: ch,
            value,
            ..
        } => {
            let value = value.min(16383);
            Some([
                0xE0 | channel(ch),
                (value & 0x7F) as u8,
                ((value >> 7) & 0x7F) as u8,
            ])
        }
    }
}

fn push_clap_midi_input(
    buffer: &mut EventBuffer,
    event: &MidiEvent,
    num_samples: usize,
    dialects: NoteDialects,
) {
    if buffer.len() >= EVENT_CAPACITY as u32 {
        return;
    }
    let max_offset = num_samples.saturating_sub(1).min(u32::MAX as usize) as u32;
    let time = event.offset().min(max_offset);
    let pckn_for = |channel: u8, key: u8, note_id: Option<i32>| -> Pckn {
        Pckn::new(
            0u16,
            channel.min(15) as u16,
            key.min(127) as u16,
            match note_id {
                Some(id) if id >= 0 => Match::Specific(id as u32),
                _ => Match::All,
            },
        )
    };
    let clap_dialect = dialects.supports(NoteDialect::Clap);
    let midi_dialect = dialects.supports(NoteDialect::Midi);
    let push_raw = |buffer: &mut EventBuffer| {
        if buffer.len() >= EVENT_CAPACITY as u32 {
            return;
        }
        if let Some(bytes) = clap_raw_midi_bytes(event) {
            buffer.push(&ClapRawMidiEvent::new(time, 0, bytes));
        }
    };
    match *event {
        MidiEvent::NoteOn {
            channel,
            key,
            velocity,
            note_id,
            ..
        } => {
            let velocity = if velocity.is_finite() {
                velocity.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if clap_dialect {
                buffer.push(&NoteOnEvent::new(
                    time,
                    pckn_for(channel, key, note_id),
                    velocity as f64,
                ));
            } else if midi_dialect {
                push_raw(buffer);
            }
        }
        MidiEvent::NoteOff {
            channel,
            key,
            velocity,
            note_id,
            ..
        } => {
            let velocity = if velocity.is_finite() {
                velocity.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if clap_dialect {
                buffer.push(&NoteOffEvent::new(
                    time,
                    pckn_for(channel, key, note_id),
                    velocity as f64,
                ));
            } else if midi_dialect {
                push_raw(buffer);
            }
        }
        MidiEvent::PolyPressure {
            channel,
            key,
            pressure,
            note_id,
            ..
        } => {
            let pressure = if pressure.is_finite() {
                pressure.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if clap_dialect {
                buffer.push(&NoteExpressionEvent::new(
                    time,
                    pckn_for(channel, key, note_id),
                    NoteExpressionType::Pressure,
                    pressure as f64,
                ));
            } else if midi_dialect {
                push_raw(buffer);
            }
        }
        _ => {
            if midi_dialect {
                push_raw(buffer);
            }
        }
    }
}

fn clap_output_event_to_midi(
    event: &clack_host::events::UnknownEvent,
    num_samples: usize,
) -> Option<MidiEvent> {
    let max_offset = num_samples.saturating_sub(1).min(u32::MAX as usize) as u32;
    match event.as_core_event()? {
        CoreEventSpace::NoteOn(e) => {
            let raw = e.as_raw();
            Some(MidiEvent::NoteOn {
                offset: raw.header.time.min(max_offset),
                channel: raw.channel.clamp(0, 15) as u8,
                key: raw.key.clamp(0, 127) as u8,
                velocity: if raw.velocity.is_finite() {
                    raw.velocity.clamp(0.0, 1.0) as f32
                } else {
                    0.0
                },
                note_id: (raw.note_id >= 0).then_some(raw.note_id),
            })
        }
        CoreEventSpace::NoteOff(e) => {
            let raw = e.as_raw();
            Some(MidiEvent::NoteOff {
                offset: raw.header.time.min(max_offset),
                channel: raw.channel.clamp(0, 15) as u8,
                key: raw.key.clamp(0, 127) as u8,
                velocity: if raw.velocity.is_finite() {
                    raw.velocity.clamp(0.0, 1.0) as f32
                } else {
                    0.0
                },
                note_id: (raw.note_id >= 0).then_some(raw.note_id),
            })
        }
        CoreEventSpace::NoteExpression(e) => {
            if e.expression_type() != Some(NoteExpressionType::Pressure) {
                return None;
            }
            let raw = e.as_raw();
            Some(MidiEvent::PolyPressure {
                offset: raw.header.time.min(max_offset),
                channel: raw.channel.clamp(0, 15) as u8,
                key: raw.key.clamp(0, 127) as u8,
                pressure: if raw.value.is_finite() {
                    raw.value.clamp(0.0, 1.0) as f32
                } else {
                    0.0
                },
                note_id: (raw.note_id >= 0).then_some(raw.note_id),
            })
        }
        CoreEventSpace::Midi(e) => {
            let offset = e.as_raw().header.time.min(max_offset);
            let [status, data1, data2] = e.data();
            let channel = status & 0x0F;
            let d1 = data1 & 0x7F;
            let d2 = data2 & 0x7F;
            match status & 0xF0 {
                0x80 => Some(MidiEvent::NoteOff {
                    offset,
                    channel,
                    key: d1,
                    velocity: d2 as f32 / 127.0,
                    note_id: None,
                }),
                0x90 => {
                    if d2 == 0 {
                        Some(MidiEvent::NoteOff {
                            offset,
                            channel,
                            key: d1,
                            velocity: 0.0,
                            note_id: None,
                        })
                    } else {
                        Some(MidiEvent::NoteOn {
                            offset,
                            channel,
                            key: d1,
                            velocity: d2 as f32 / 127.0,
                            note_id: None,
                        })
                    }
                }
                0xA0 => Some(MidiEvent::PolyPressure {
                    offset,
                    channel,
                    key: d1,
                    pressure: d2 as f32 / 127.0,
                    note_id: None,
                }),
                0xB0 => Some(MidiEvent::ControlChange {
                    offset,
                    channel,
                    controller: d1,
                    value: d2,
                }),
                0xC0 => Some(MidiEvent::ProgramChange {
                    offset,
                    channel,
                    program: d1,
                }),
                0xD0 => Some(MidiEvent::ChannelPressure {
                    offset,
                    channel,
                    pressure: d1 as f32 / 127.0,
                }),
                0xE0 => Some(MidiEvent::PitchBend {
                    offset,
                    channel,
                    value: d1 as u16 | ((d2 as u16) << 7),
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

impl PluginInstanceTrait for ClapInstance {
    fn info(&self) -> &InstanceInfo {
        &self.info
    }

    fn audio_input_buses(&self) -> &[AudioBusInfo] {
        &self.input_buses
    }

    fn audio_output_buses(&self) -> &[AudioBusInfo] {
        &self.output_buses
    }

    fn midi_input_ports(&self) -> &[MidiPortInfo] {
        &self.midi_input_ports
    }

    fn midi_output_ports(&self) -> &[MidiPortInfo] {
        &self.midi_output_ports
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        if self.stopped {
            return Err(HostError::InvalidState("configure after stop"));
        }
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(HostError::Other(format!(
                "invalid sample rate {sample_rate} (expected a finite positive number)"
            )));
        }
        if max_block_size == 0 || max_block_size > u32::MAX as usize {
            return Err(HostError::Other(format!(
                "invalid maximum block size {max_block_size}"
            )));
        }

        // Re-configuration: stop processing and deactivate first, keeping the plugin instance.
        let state = std::mem::replace(&mut self.processor, ProcessorState::Inactive);
        let stopped_processor = match state {
            ProcessorState::Started(started) => Some(started.stop_processing()),
            ProcessorState::Stopped(stopped) => Some(stopped),
            ProcessorState::Inactive => None,
        };
        if let Some(stopped_processor) = stopped_processor {
            let mut guard = self.main.lock();
            if let Some(plugin) = guard.as_mut() {
                plugin.deactivate(stopped_processor);
            }
        }

        // Refresh the audio port layout and parameter metadata while the plugin is inactive
        // (this also picks up a parameter rescan requested while the plugin was processing).
        let (
            input_buses,
            output_buses,
            params,
            midi_input_ports,
            midi_output_ports,
            midi_input_dialects,
        ) = {
            let mut guard = self.main.lock();
            let plugin = guard
                .as_mut()
                .ok_or(HostError::InvalidState(tr("the CLAP plugin is unloaded", "le plugin CLAP est déchargé")))?;
            let (midi_input_ports, midi_input_dialects) = query_midi_ports(plugin, true)?;
            let (midi_output_ports, _) = query_midi_ports(plugin, false)?;
            (
                query_audio_buses(plugin, true)?,
                query_audio_buses(plugin, false)?,
                query_parameters(plugin)?,
                midi_input_ports,
                midi_output_ports,
                midi_input_dialects,
            )
        };
        self.input_buses = input_buses;
        self.output_buses = output_buses;
        self.params = params;
        self.param_lookup = build_param_lookup(&self.params);
        self.midi_input_ports = midi_input_ports;
        self.midi_output_ports = midi_output_ports;
        self.midi_input_dialects = midi_input_dialects;
        self.params_rescanned.store(false, Ordering::Release);

        let input_channel_counts: Vec<usize> = self
            .input_buses
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        let output_channel_counts: Vec<usize> = self
            .output_buses
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        let total_in: usize = input_channel_counts.iter().sum();
        let total_out: usize = output_channel_counts.iter().sum();
        self.input_scratch = (0..total_in)
            .map(|_| vec![0.0f32; max_block_size])
            .collect();
        self.output_scratch = (0..total_out)
            .map(|_| vec![0.0f32; max_block_size])
            .collect();
        self.input_ports = AudioPorts::with_capacity(total_in, input_channel_counts.len());
        self.output_ports = AudioPorts::with_capacity(total_out, output_channel_counts.len());
        self.input_events = EventBuffer::with_capacity(EVENT_CAPACITY);
        self.output_events = BoundedOutputEvents::with_capacity(EVENT_CAPACITY);
        // Keep `pending_set`: values set while the plugin had no inactive handle are delivered
        // as input events on the first block after activation instead of being lost.
        self.max_block_size = max_block_size;
        self.sample_rate = sample_rate;
        self.input_channel_counts = input_channel_counts;
        self.output_channel_counts = output_channel_counts;

        let configuration = PluginAudioConfiguration {
            sample_rate,
            min_frames_count: 1,
            max_frames_count: max_block_size as u32,
        };
        let mut guard = self.main.lock();
        let plugin = guard
            .as_mut()
            .ok_or(HostError::InvalidState(tr("the CLAP plugin is unloaded", "le plugin CLAP est déchargé")))?;
        let stopped = plugin
            .activate(|_, _| (), configuration)
            .map_err(|err| HostError::Other(tr_fmt!("could not activate CLAP plugin: {err}", "activation CLAP impossible : {err}")))?;
        self.processor = ProcessorState::Stopped(stopped);
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        if self.stopped {
            return Err(HostError::InvalidState("start after stop"));
        }
        match &self.processor {
            ProcessorState::Started(_) => return Ok(()),
            ProcessorState::Inactive => {
                return Err(HostError::InvalidState("start before configure"));
            }
            ProcessorState::Stopped(_) => {}
        }
        let state = std::mem::replace(&mut self.processor, ProcessorState::Inactive);
        let ProcessorState::Stopped(stopped) = state else {
            return Err(HostError::InvalidState("start before configure"));
        };
        match stopped.start_processing() {
            Ok(started) => {
                self.processor = ProcessorState::Started(started);
                Ok(())
            }
            Err(err) => {
                self.processor = ProcessorState::Stopped(err.into_stopped_processor());
                Err(HostError::ClapCall("clap_plugin.start_processing"))
            }
        }
    }

    fn process(&mut self, buffers: &mut ProcessBuffers<'_>) -> Result<()> {
        if self.stopped {
            return Err(HostError::InvalidState("process after stop"));
        }
        let num_samples = buffers.num_samples;
        if num_samples == 0 {
            return Ok(());
        }
        if !matches!(self.processor, ProcessorState::Started(_)) {
            return Err(HostError::InvalidState("process before start"));
        }
        let max_block_size = self.max_block_size;
        if num_samples > max_block_size {
            return Err(HostError::BufferMismatch(
                "block size exceeds configured maximum",
            ));
        }
        if buffers.inputs.len() != self.input_buses.len()
            || buffers.outputs.len() != self.output_buses.len()
        {
            return Err(HostError::BufferMismatch(
                "input/output bus count does not match plugin layout",
            ));
        }
        for (given, declared) in buffers.inputs.iter().zip(self.input_buses.iter()) {
            if given.channels.len() != declared.channel_count {
                return Err(HostError::BufferMismatch(
                    "input bus channel count does not match plugin layout",
                ));
            }
            for channel in given.channels.iter() {
                if channel.len() < num_samples {
                    return Err(HostError::BufferMismatch(
                        "input channel buffer shorter than block size",
                    ));
                }
            }
        }
        for (given, declared) in buffers.outputs.iter().zip(self.output_buses.iter()) {
            if given.channels.len() != declared.channel_count {
                return Err(HostError::BufferMismatch(
                    "output bus channel count does not match plugin layout",
                ));
            }
            for channel in given.channels.iter() {
                if channel.len() < num_samples {
                    return Err(HostError::BufferMismatch(
                        "output channel buffer shorter than block size",
                    ));
                }
            }
        }
        if buffers.inputs.iter().map(|bus| bus.channels.len()).sum::<usize>()
            != self.input_scratch.len()
            || buffers
                .outputs
                .iter()
                .map(|bus| bus.channels.len())
                .sum::<usize>()
                != self.output_scratch.len()
        {
            return Err(HostError::BufferMismatch(
                "channel count does not match configured scratch buffers",
            ));
        }

        let sample_rate = self.sample_rate;
        let cookies_valid = !self.params_rescanned.load(Ordering::Acquire);
        // Split borrows: distinct fields are borrowed independently so the audio thread never
        // touches the plugin mutex.
        let Self {
            processor,
            input_scratch,
            output_scratch,
            input_ports,
            output_ports,
            input_events,
            output_events,
            params,
            param_lookup,
            pending_set,
            edit_callback,
            input_channel_counts,
            output_channel_counts,
            midi_input_dialects,
            ..
        } = self;
        let ProcessorState::Started(started) = processor else {
            return Err(HostError::InvalidState("process before start"));
        };

        // Copy the host input into the preallocated scratch buffers (CLAP input channels are
        // exposed as mutable slices to allow in-place processing).
        let mut flat = 0usize;
        for bus in buffers.inputs.iter() {
            for channel in bus.channels.iter() {
                input_scratch[flat][..num_samples].copy_from_slice(&channel[..num_samples]);
                flat += 1;
            }
        }
        for channel in output_scratch.iter_mut() {
            channel[..num_samples].fill(0.0);
        }

        // Build the input event list (parameter changes + pending direct sets) in the
        // preallocated `EventBuffer`; drop events past the fixed capacity instead of allocating.
        input_events.clear();
        for &(id, plain) in pending_set.iter() {
            if input_events.len() >= EVENT_CAPACITY as u32 {
                break;
            }
            let Some(meta) = param_meta(params, param_lookup, id) else {
                continue;
            };
            if let Some(clap_id) = ClapId::from_raw(id) {
                input_events.push(&param_value_event(0, clap_id, meta, plain, cookies_valid));
            }
        }
        pending_set.clear();
        for change in buffers.param_changes {
            if input_events.len() >= EVENT_CAPACITY as u32 {
                break;
            }
            let Some(meta) = param_meta(params, param_lookup, change.id) else {
                continue;
            };
            if !change.normalized.is_finite() {
                continue;
            }
            let Some(clap_id) = ClapId::from_raw(change.id) else {
                continue;
            };
            let plain = meta.denormalize(change.normalized);
            let time = (change.sample_offset as usize).min(num_samples - 1) as u32;
            input_events.push(&param_value_event(time, clap_id, meta, plain, cookies_valid));
        }
        let dialects = *midi_input_dialects;
        for event in buffers.midi_in {
            push_clap_midi_input(input_events, event, num_samples, dialects);
        }
        if input_events.len() > 1 {
            input_events.sort();
        }
        output_events.clear();

        let status = {
            let input_iter = InputPortsIter {
                remaining: input_scratch.as_mut_slice(),
                counts: input_channel_counts.as_slice(),
                num_samples,
                index: 0,
            };
            let input_audio = input_ports.with_input_buffers(input_iter);
            let output_iter = OutputPortsIter {
                remaining: output_scratch.as_mut_slice(),
                counts: output_channel_counts.as_slice(),
                num_samples,
                index: 0,
            };
            let mut output_audio = output_ports.with_output_buffers(output_iter);
            let input_events_ref = InputEvents::from_buffer(&*input_events);
            let mut output_events_ref = OutputEvents::from_buffer(output_events);
            // Forward the DAW transport as a CLAP transport event (passed as of sample 0).
            let transport = buffers.transport.sanitized();
            let mut transport_flags = TransportFlags::HAS_TEMPO
                | TransportFlags::HAS_TIME_SIGNATURE
                | TransportFlags::HAS_BEATS_TIMELINE
                | TransportFlags::HAS_SECONDS_TIMELINE;
            if transport.playing {
                transport_flags |= TransportFlags::IS_PLAYING;
            }
            if transport.recording {
                transport_flags |= TransportFlags::IS_RECORDING;
            }
            let beats_per_bar = (transport.time_sig_numerator as f64
                / transport.time_sig_denominator.max(1) as f64)
                * 4.0;
            let bar_start = if beats_per_bar > 0.0 {
                (transport.pos_beats / beats_per_bar).floor() * beats_per_bar
            } else {
                0.0
            };
            let bar_number = if beats_per_bar > 0.0 {
                (transport.pos_beats / beats_per_bar).floor() as i32
            } else {
                0
            };
            let pos_seconds = if sample_rate > 0.0 {
                transport.pos_samples as f64 / sample_rate
            } else {
                0.0
            };
            let transport_event = TransportEvent {
                header: EventHeader::new_core(0, EventFlags::empty()),
                flags: transport_flags,
                song_pos_beats: BeatTime::from_float(transport.pos_beats),
                song_pos_seconds: SecondsTime::from_float(pos_seconds),
                tempo: transport.tempo,
                tempo_inc: 0.0,
                loop_start_beats: BeatTime::from_int(0),
                loop_end_beats: BeatTime::from_int(0),
                loop_start_seconds: SecondsTime::from_int(0),
                loop_end_seconds: SecondsTime::from_int(0),
                bar_start: BeatTime::from_float(bar_start),
                bar_number,
                time_signature_numerator: transport.time_sig_numerator as u16,
                time_signature_denominator: transport.time_sig_denominator as u16,
            };
            started.process(
                &input_audio,
                &mut output_audio,
                &input_events_ref,
                &mut output_events_ref,
                None,
                Some(&transport_event),
            )
        };

        // Copy the processed audio back to the host output and sanitize NaN/infinities/denormals.
        for (destination, source) in buffers
            .outputs
            .iter_mut()
            .flat_map(|bus| bus.channels.iter_mut())
            .zip(output_scratch.iter())
        {
            let destination = &mut destination[..num_samples];
            let source = &source[..num_samples];
            for (dst, &src) in destination.iter_mut().zip(source.iter()) {
                *dst = if src.is_finite() && (src == 0.0 || src.abs() >= f32::MIN_POSITIVE) {
                    src
                } else {
                    0.0
                };
            }
        }

        // Output events: parameter edits coming from the plugin's own interface (fed to the host
        // callback; must be realtime-safe) and MIDI events produced by the plugin.
        let midi_out = &mut *buffers.midi_out;
        midi_out.clear();
        for event in output_events.iter() {
            match event.as_core_event() {
                Some(CoreEventSpace::ParamValue(param_value)) => {
                    let Some(param_id) = param_value.param_id() else {
                        continue;
                    };
                    let id = param_id.get();
                    if let (Some(meta), Some(callback)) =
                        (param_meta(params, param_lookup, id), edit_callback.as_ref())
                    {
                        let normalized = meta.normalize(param_value.value());
                        callback(id, normalized);
                    }
                }
                Some(_) if midi_out.len() < midi_out.capacity() => {
                    if let Some(midi_event) = clap_output_event_to_midi(event, num_samples) {
                        if midi_out.len() < midi_out.capacity() {
                            midi_out.push(midi_event);
                        }
                    }
                }
                Some(_) => {}
                None => {}
            }
        }

        match status {
            Ok(_) => Ok(()),
            Err(_) => Err(HostError::ClapCall("clap_plugin.process")),
        }
    }

    fn stop(&mut self) {
        self.shutdown();
    }

    fn latency_samples(&self) -> u32 {
        if self.stopped {
            return 0;
        }
        let mut guard = self.main.lock();
        let Some(plugin) = guard.as_mut() else {
            return 0;
        };
        let ext: Option<PluginLatency> = {
            let shared = plugin.plugin_shared_handle();
            shared.get_extension::<PluginLatency>()
        };
        let Some(ext) = ext else {
            return 0;
        };
        let handle = plugin.plugin_handle();
        ext.get(&handle)
    }

    fn latency_change_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.latency_changed))
    }

    fn host_callback_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.host_callback_flag))
    }

    fn restart_request_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.restart_flag))
    }

    fn take_restart_request(&mut self) -> bool {
        !self.stopped && self.restart_flag.swap(false, Ordering::AcqRel)
    }

    fn host_callback_service(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let main = Arc::clone(&self.main);
        let flag = Arc::clone(&self.host_callback_flag);
        Some(Arc::new(move || {
            if !flag.swap(false, Ordering::AcqRel) {
                return;
            }
            let mut guard = main.lock();
            if let Some(plugin) = guard.as_mut() {
                plugin.call_on_main_thread_callback();
            }
        }))
    }

    fn parameter_count(&self) -> usize {
        self.params.len()
    }

    fn parameter_info(&self, index: usize) -> Result<PluginParamInfo> {
        self.params
            .get(index)
            .map(|meta| meta.info.clone())
            .ok_or_else(|| {
                HostError::Other(format!(
                    "parameter index {index} out of range ({} parameters)",
                    self.params.len()
                ))
            })
    }

    fn parameter_value(&self, id: u32) -> Result<f64> {
        let meta = self.meta(id).ok_or(HostError::UnknownParameter(id))?;
        let clap_id = ClapId::from_raw(id).ok_or(HostError::UnknownParameter(id))?;
        self.with_plugin(|plugin| {
            let ext = plugin_params_ext(plugin).ok_or_else(|| {
                HostError::Unsupported(
                    tr("the plugin does not expose the CLAP params extension", "le plugin n'expose pas l'extension CLAP params").to_string(),
                )
            })?;
            let handle = plugin.plugin_handle();
            let plain = ext
                .get_value(&handle, clap_id)
                .ok_or(HostError::ClapCall("clap_plugin_params.get_value"))?;
            Ok(meta.normalize(plain))
        })
    }

    fn set_parameter(&mut self, id: u32, normalized: f64) -> Result<()> {
        if !self.params.iter().any(|meta| meta.info.id == id) {
            return Err(HostError::UnknownParameter(id));
        }
        if !(0.0..=1.0).contains(&normalized) {
            return Err(HostError::InvalidParameterValue(normalized));
        }
        let clap_id = ClapId::from_raw(id).ok_or(HostError::UnknownParameter(id))?;
        let meta = self.meta(id).ok_or(HostError::UnknownParameter(id))?;
        let plain = meta.denormalize(normalized);

        if matches!(self.processor, ProcessorState::Started(_)) {
            // While processing, parameter changes are delivered to the plugin as input events in
            // the next `process()` call, never from the UI/loader thread.
            self.pending_set.push((id, plain));
            return Ok(());
        }

        let cookies_valid = !self.params_rescanned.load(Ordering::Acquire);
        let events = [param_value_event(0, clap_id, meta, plain, cookies_valid)];
        let input_events = InputEvents::from_buffer(&events);
        let mut output_events = OutputEvents::void();

        let mut guard = self.main.lock();
        let plugin = guard
            .as_mut()
            .ok_or(HostError::InvalidState(tr("the CLAP plugin is unloaded", "le plugin CLAP est déchargé")))?;
        let ext = plugin_params_ext(plugin).ok_or_else(|| {
            HostError::Unsupported(tr("the plugin does not expose the CLAP params extension", "le plugin n'expose pas l'extension CLAP params").to_string())
        })?;
        match &mut self.processor {
            ProcessorState::Started(_) => {
                self.pending_set.push((id, plain));
                Ok(())
            }
            ProcessorState::Stopped(stopped) => {
                let mut handle = stopped.plugin_handle();
                ext.flush_active(&mut handle, &input_events, &mut output_events);
                Ok(())
            }
            ProcessorState::Inactive => {
                if let Some(mut inactive) = plugin.inactive_plugin_handle() {
                    ext.flush(&mut inactive, &input_events, &mut output_events);
                    Ok(())
                } else {
                    self.pending_set.push((id, plain));
                    Ok(())
                }
            }
        }
    }

    fn set_parameter_edit_callback(&mut self, callback: Option<ParameterEditCallback>) {
        self.edit_callback = callback;
    }

    fn parameter_display(&self, id: u32, normalized: f64) -> Result<String> {
        let meta = self.meta(id).ok_or(HostError::UnknownParameter(id))?;
        let clap_id = ClapId::from_raw(id).ok_or(HostError::UnknownParameter(id))?;
        let plain = meta.denormalize(normalized);
        let mut text = [0u8; 256];
        self.with_plugin(|plugin| {
            let ext = plugin_params_ext(plugin).ok_or_else(|| {
                HostError::Unsupported(
                    tr("the plugin does not expose the CLAP params extension", "le plugin n'expose pas l'extension CLAP params").to_string(),
                )
            })?;
            let handle = plugin.plugin_handle();
            match ext.value_to_text(&handle, clap_id, plain, &mut text) {
                Ok(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
                Err(_) => Err(HostError::ClapCall("clap_plugin_params.value_to_text")),
            }
        })
    }

    fn parameter_normalized_to_plain(&self, id: u32, normalized: f64) -> Result<f64> {
        let meta = self.meta(id).ok_or(HostError::UnknownParameter(id))?;
        Ok(meta.denormalize(normalized))
    }

    fn parameter_plain_to_normalized(&self, id: u32, plain: f64) -> Result<f64> {
        let meta = self.meta(id).ok_or(HostError::UnknownParameter(id))?;
        Ok(meta.normalize(plain))
    }

    fn state(&self) -> Result<Vec<u8>> {
        self.with_plugin(|plugin| {
            let ext: Option<PluginState> = {
                let shared = plugin.plugin_shared_handle();
                shared.get_extension::<PluginState>()
            };
            let ext = ext.ok_or_else(|| {
                HostError::Unsupported(tr("the plugin does not expose the CLAP state extension", "le plugin n'expose pas l'extension CLAP state").to_string())
            })?;
            let handle = plugin.plugin_handle();
            let mut data = Vec::new();
            ext.save(&handle, &mut data)
                .map_err(|_| HostError::ClapCall("clap_plugin_state.save"))?;
            Ok(data)
        })
    }

    fn set_state(&mut self, data: &[u8]) -> Result<()> {
        let result = self.with_plugin(|plugin| {
            let ext: Option<PluginState> = {
                let shared = plugin.plugin_shared_handle();
                shared.get_extension::<PluginState>()
            };
            let ext = ext.ok_or_else(|| {
                HostError::Unsupported(tr("the plugin does not expose the CLAP state extension", "le plugin n'expose pas l'extension CLAP state").to_string())
            })?;
            let handle = plugin.plugin_handle();
            let mut cursor: &[u8] = data;
            ext.load(&handle, &mut cursor)
                .map_err(|_| HostError::ClapCall("clap_plugin_state.load"))
        });
        if result.is_ok() {
            // Restored state must not be overwritten by parameter sets queued before the load.
            self.pending_set.clear();
        }
        result
    }

    fn has_editor(&self) -> bool {
        #[cfg(windows)]
        {
            self.editor.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn editor(&self) -> Option<Arc<dyn PluginEditor>> {
        #[cfg(windows)]
        {
            self.editor
                .as_ref()
                .map(|editor| Arc::clone(editor) as Arc<dyn PluginEditor>)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn open_editor(&mut self) -> Result<()> {
        match &self.editor {
            Some(editor) => editor.open(),
            None => Err(HostError::InvalidState(tr("the hosted plugin is unloaded", "le plugin hébergé est déchargé"))),
        }
    }

    fn close_editor(&mut self) -> Result<()> {
        if let Some(editor) = &self.editor {
            editor.close();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_value_event_forwards_plugin_cookie() {
        let cookie_pointer = 0x1234usize as *mut std::ffi::c_void;
        let meta = ClapParamMeta {
            info: PluginParamInfo {
                id: 48,
                title: "Beats Per Minute".to_string(),
                short_title: "BPM".to_string(),
                units: String::new(),
                step_count: 0,
                default_normalized: 0.5,
                can_automate: true,
                read_only: false,
                hidden: false,
                is_bypass: false,
            },
            min: 0.0,
            max: 1.0,
            cookie: Cookie::from_raw(cookie_pointer),
        };
        let id = ClapId::from_raw(48).expect("valid CLAP id");
        let event = param_value_event(5, id, &meta, 0.25, true);
        let unknown: &clack_host::events::UnknownEvent = event.as_ref();
        // SAFETY: `unknown` is a core ParamValue event created by `param_value_event`, whose raw
        // layout is `clap_event_param_value`.
        let raw = unsafe {
            &*(unknown.as_raw() as *const clap_sys::events::clap_event_param_value)
        };
        assert_eq!(raw.cookie, cookie_pointer, "plugin parameter cookie must be echoed");
        assert_eq!(raw.param_id, 48);
        assert_eq!(raw.header.time, 5);
        assert_eq!(raw.value, 0.25);
    }
}
