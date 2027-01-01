//! The VST3 implementation of [`PluginInstance`].

use std::mem::zeroed;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};

use vst3::{ComPtr, ComWrapper, Steinberg::Vst::*, Steinberg::*};

use crate::error::{HostError, Result};
use crate::i18n::tr;
use crate::instance::{
    AudioBusInfo, InstanceInfo, MidiPortInfo, ParamChange, ParamId, ParameterEditCallback,
    PluginEditor, PluginFormat, PluginInstance, PluginParamInfo, ProcessBuffers,
};
use crate::midi::MidiEvent;
use crate::paths::resolve_vst3_binary;

use super::editor::Vst3Editor;
use super::host::{
    ComponentHandler, ComponentHandlerState, HostApplication, HostEventList, HostParameterChanges,
    MemoryStream, PlugFrame, HOST_EVENT_CAPACITY, HOST_PARAM_QUEUE_CAPACITY,
};
use super::library::{create_object, read_classes, LoadedLibrary, Vst3ClassInfo};
use super::util::{tuid_to_bytes, wstr_to_string};

/// Number of VST3 MIDI controller slots cached from `IMidiMapping` (CCs 0..=127 plus aftertouch
/// 128, pitch bend 129, program change 130 and poly pressure 131).
const VST3_MIDI_CONTROLLER_COUNT: usize = 132;

/// Builds the sorted `(parameter id, index)` table used for binary-search parameter lookups
/// without allocating on the audio thread.
fn build_param_lookup(params: &[PluginParamInfo]) -> Vec<(ParamId, u32)> {
    let mut lookup: Vec<(ParamId, u32)> = params
        .iter()
        .enumerate()
        .map(|(index, param)| (param.id, index as u32))
        .collect();
    lookup.sort_unstable_by_key(|(id, _)| *id);
    lookup
}

/// Whether `id` exists in the precomputed sorted parameter table.
fn param_known(lookup: &[(ParamId, u32)], id: ParamId) -> bool {
    lookup
        .binary_search_by_key(&id, |(candidate, _)| *candidate)
        .is_ok()
}

/// A loaded VST3 plugin instance (component, controller, audio processor and the DLL itself).
pub struct Vst3Instance {
    info: InstanceInfo,
    /// Loaded DLL; dropped last in [`Vst3Instance::shutdown`]. Shared with the editor handle
    /// so the module stays loaded until the last view has been released.
    library: Option<Arc<LoadedLibrary>>,
    factory: Option<ComPtr<IPluginFactory>>,
    component: Option<ComPtr<IComponent>>,
    controller: Option<ComPtr<IEditController>>,
    controller_is_separate: bool,
    component_initialized: bool,
    controller_initialized: bool,
    processor: Option<ComPtr<IAudioProcessor>>,
    host_context: Option<ComPtr<FUnknown>>,
    component_handler: Option<ComPtr<IComponentHandler>>,
    component_handler_state: Option<Arc<ComponentHandlerState>>,
    latency_change_flag: Option<Arc<AtomicBool>>,
    /// Set when the plugin requests a structural restart through `restartComponent`.
    restart_flag: Option<Arc<AtomicBool>>,
    /// Set when the plugin reports parameter values/titles changed through `restartComponent`.
    parameter_refresh_flag: Option<Arc<AtomicBool>>,
    /// Cached result of probing `IEditController::createView` (a view is created and released at
    /// most once per instance instead of on every `has_editor()` call).
    has_editor_probe: OnceLock<bool>,
    plug_frame: Option<ComPtr<IPlugFrame>>,
    editor: Option<Arc<Vst3Editor>>,
    connections: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    /// Complete audio bus layout declared by the plugin, including zero-channel placeholder buses
    /// (for example Waves instruments expose a "0 In" input bus with 0 channels). Used to call
    /// the plugin with its exact bus count.
    input_buses: Vec<AudioBusInfo>,
    output_buses: Vec<AudioBusInfo>,
    /// Real (non-zero-channel) buses exposed to the host graph and to `process()`.
    host_input_buses: Vec<AudioBusInfo>,
    host_output_buses: Vec<AudioBusInfo>,
    /// For each full bus, the index of the exposed bus carrying its buffers (`None` for
    /// zero-channel placeholder buses).
    input_full_to_host: Vec<Option<usize>>,
    output_full_to_host: Vec<Option<usize>>,
    midi_input_ports: Vec<MidiPortInfo>,
    midi_output_ports: Vec<MidiPortInfo>,
    midi_mapping: Option<ComPtr<IMidiMapping>>,
    /// Cached `IMidiMapping` controller-to-parameter table (`ParamId::MAX` = unmapped),
    /// refreshed on non-audio threads so `process()` never calls into the edit controller.
    midi_controller_map: [[ParamId; VST3_MIDI_CONTROLLER_COUNT]; 16],
    /// Parameter changes applied through `set_parameter()` on a non-audio thread and delivered
    /// to the audio processor through `ProcessData::inputParameterChanges` on the next block
    /// (needed for separated component/controller plugins).
    pending_param_changes: Vec<ParamChange>,
    param_cache: Vec<PluginParamInfo>,
    /// Sorted `(parameter id, index in `param_cache`)` pairs for allocation-free binary-search
    /// lookups in `process()`.
    param_lookup: Vec<(ParamId, u32)>,
    max_block_size: Option<usize>,
    sample_rate: f64,
    active: bool,
    processing: bool,
    stopped: bool,
    scratch: ProcessScratch,
}

/// Preallocated scratch space used to build VST3 `ProcessData` without allocating in `process()`.
#[derive(Default)]
struct ProcessScratch {
    in_buses: Vec<AudioBusBuffers>,
    out_buses: Vec<AudioBusBuffers>,
    in_ptrs: Vec<Vec<*mut Sample32>>,
    out_ptrs: Vec<Vec<*mut Sample32>>,
    parameter_changes: Option<ComWrapper<HostParameterChanges>>,
    parameter_changes_ptr: Option<ComPtr<IParameterChanges>>,
    input_events: Option<ComWrapper<HostEventList>>,
    input_events_ptr: Option<ComPtr<IEventList>>,
    output_events: Option<ComWrapper<HostEventList>>,
    output_events_ptr: Option<ComPtr<IEventList>>,
}

// SAFETY: the raw channel pointers stored in `in_ptrs` / `out_ptrs` are scratch slots that are
// overwritten from the caller's valid channel slices at the start of every `process()` call and
// only read by the plugin during that synchronous call. They are never dereferenced between
// calls, and this scratch is owned by a single `Vst3Instance`. The parameter-change COM objects
// are preallocated here and only accessed synchronously during `process()`.
unsafe impl Send for ProcessScratch {}

impl ProcessScratch {
    fn with_buses(in_channels: &[usize], out_channels: &[usize]) -> Result<Self> {
        let changes = HostParameterChanges::new(HOST_PARAM_QUEUE_CAPACITY).ok_or_else(|| {
            HostError::Other("failed to build IParameterChanges COM objects".into())
        })?;
        let changes_wrapper = ComWrapper::new(changes);
        let changes_ptr = changes_wrapper
            .to_com_ptr::<IParameterChanges>()
            .ok_or_else(|| {
                HostError::Other("failed to build IParameterChanges COM pointer".into())
            })?;
        let input_events = ComWrapper::new(HostEventList::new(HOST_EVENT_CAPACITY));
        let input_events_ptr = input_events
            .to_com_ptr::<IEventList>()
            .ok_or_else(|| HostError::Other("failed to build input IEventList COM pointer".into()))?;
        let output_events = ComWrapper::new(HostEventList::new(HOST_EVENT_CAPACITY));
        let output_events_ptr = output_events
            .to_com_ptr::<IEventList>()
            .ok_or_else(|| HostError::Other("failed to build output IEventList COM pointer".into()))?;
        Ok(Self {
            in_buses: in_channels.iter().map(|&n| zeroed_audio_bus(n)).collect(),
            out_buses: out_channels.iter().map(|&n| zeroed_audio_bus(n)).collect(),
            in_ptrs: in_channels.iter().map(|&n| vec![null_mut(); n]).collect(),
            out_ptrs: out_channels.iter().map(|&n| vec![null_mut(); n]).collect(),
            parameter_changes: Some(changes_wrapper),
            parameter_changes_ptr: Some(changes_ptr),
            input_events: Some(input_events),
            input_events_ptr: Some(input_events_ptr),
            output_events: Some(output_events),
            output_events_ptr: Some(output_events_ptr),
        })
    }
}

fn zeroed_audio_bus(channels: usize) -> AudioBusBuffers {
    // SAFETY: `AudioBusBuffers` is a plain C struct for which an all-zero value is valid.
    let mut bus: AudioBusBuffers = unsafe { zeroed() };
    bus.numChannels = channels as i32;
    bus
}

/// Normalizes a VST3 class id for comparison: lowercase hexadecimal digits only (ignores
/// hyphens, braces and whitespace, so any usual UUID formatting matches).
fn normalize_vst3_class_id(id: &str) -> String {
    id.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Selects the audio module class matching `plugin_id`, or the first audio module class when
/// `plugin_id` is empty. Shell modules (Waves WaveShell, ...) expose several plugin classes in
/// one binary; selecting by id is required to load the plugin the user actually chose.
fn select_audio_module_class(
    path: &Path,
    classes: Vec<Vst3ClassInfo>,
    plugin_id: &str,
) -> Result<Vst3ClassInfo> {
    let wanted = normalize_vst3_class_id(plugin_id);
    if wanted.is_empty() {
        return classes
            .into_iter()
            .find(Vst3ClassInfo::is_audio_module)
            .ok_or_else(|| HostError::NoAudioModuleClass(path.to_path_buf()));
    }
    classes
        .into_iter()
        .filter(Vst3ClassInfo::is_audio_module)
        .find(|class| normalize_vst3_class_id(&class.cid_hex()) == wanted)
        .ok_or_else(|| {
            HostError::Other(crate::tr_fmt!(
                "plugin class '{}' not found in '{}'",
                "classe de plugin '{}' introuvable dans '{}'",
                plugin_id,
                path.display()
            ))
        })
}

impl Vst3Instance {
    /// Loads the VST3 plugin at `path` (bundle directory or binary) and selects its first
    /// `Audio Module Class`.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_id(path, "")
    }

    /// Loads the VST3 plugin class identified by `plugin_id` from `path` (bundle directory or
    /// binary). An empty `plugin_id` selects the first `Audio Module Class`.
    pub fn load_with_id(path: &Path, plugin_id: &str) -> Result<Self> {
        let binary_path = resolve_vst3_binary(path)?;
        let library = LoadedLibrary::load(&binary_path)?;
        let factory = library.get_factory()?;
        let classes = read_classes(&factory)?;
        if classes.is_empty() && normalize_vst3_class_id(plugin_id).is_empty() {
            return Err(HostError::NoAudioModuleClass(path.to_path_buf()));
        }
        let class = select_audio_module_class(path, classes, plugin_id)?;
        // On error, locals drop in reverse order: factory before library.
        Self::from_factory(binary_path, library, factory, class)
    }

    fn from_factory(
        binary_path: PathBuf,
        library: Arc<LoadedLibrary>,
        factory: ComPtr<IPluginFactory>,
        class: Vst3ClassInfo,
    ) -> Result<Self> {
        let host_wrapper = ComWrapper::new(HostApplication);
        let host_context = host_wrapper.to_com_ptr::<FUnknown>().ok_or_else(|| {
            HostError::Other("failed to build IHostApplication COM object".into())
        })?;

        if let Some(factory3) = factory.cast::<IPluginFactory3>() {
            // SAFETY: host_context points to our valid IHostApplication implementation, kept
            // alive in the instance for the whole plugin lifetime.
            let _ = unsafe { factory3.setHostContext(host_context.as_ptr()) };
        }

        let component = create_object::<IComponent>(
            &factory,
            &class.cid,
            &IComponent_iid,
            "IPluginFactory::createInstance(IComponent)",
        )?;
        // SAFETY: component is a valid COM pointer and host_context outlives this call.
        let res = unsafe { component.initialize(host_context.as_ptr()) };
        if res != kResultOk {
            return Err(HostError::vst3("IPluginBase::initialize(component)", res));
        }

        let plugin_id = class.cid_hex();
        let info = InstanceInfo {
            plugin_id,
            name: class.name,
            vendor: class.vendor,
            version: class.version,
            format: PluginFormat::Vst3,
            path: binary_path,
        };
        // From here on, `instance.shutdown()` performs the complete reverse lifecycle on error,
        // including `terminate()` and DLL unload.
        let mut instance = Vst3Instance {
            info,
            library: Some(library),
            factory: Some(factory),
            component: Some(component),
            controller: None,
            controller_is_separate: false,
            component_initialized: true,
            controller_initialized: false,
            processor: None,
            host_context: Some(host_context),
            component_handler: None,
            component_handler_state: None,
            latency_change_flag: None,
            restart_flag: None,
            parameter_refresh_flag: None,
            has_editor_probe: OnceLock::new(),
            plug_frame: None,
            editor: None,
            connections: None,
            input_buses: Vec::new(),
            output_buses: Vec::new(),
            host_input_buses: Vec::new(),
            host_output_buses: Vec::new(),
            input_full_to_host: Vec::new(),
            output_full_to_host: Vec::new(),
            midi_input_ports: Vec::new(),
            midi_output_ports: Vec::new(),
            midi_mapping: None,
            midi_controller_map: [[ParamId::MAX; VST3_MIDI_CONTROLLER_COUNT]; 16],
            pending_param_changes: Vec::with_capacity(HOST_PARAM_QUEUE_CAPACITY),
            param_cache: Vec::new(),
            param_lookup: Vec::new(),
            max_block_size: None,
            sample_rate: 48_000.0,
            active: false,
            processing: false,
            stopped: false,
            scratch: ProcessScratch::default(),
        };
        if let Err(err) = instance.setup_controller() {
            instance.shutdown();
            return Err(err);
        }
        if let Err(err) = instance.finish_init() {
            instance.shutdown();
            return Err(err);
        }
        Ok(instance)
    }

    /// Creates the controller (separate class or same object) and connects both sides.
    fn setup_controller(&mut self) -> Result<()> {
        let component = self
            .component
            .clone()
            .ok_or(HostError::Other("missing component".into()))?;
        let factory = self
            .factory
            .clone()
            .ok_or(HostError::Other("missing factory".into()))?;
        let host_context = self
            .host_context
            .clone()
            .ok_or(HostError::Other("missing host context".into()))?;

        // SAFETY: TUID is a plain byte array valid when zero-initialized.
        let mut controller_cid: TUID = unsafe { zeroed() };
        // SAFETY: component is initialized and controller_cid is writable for one TUID.
        let res = unsafe { component.getControllerClassId(&mut controller_cid) };
        let controller_cid_bytes = tuid_to_bytes(&controller_cid);
        let controller_is_separate =
            res == kResultOk && controller_cid_bytes.iter().any(|&byte| byte != 0);

        if controller_is_separate {
            let controller = create_object::<IEditController>(
                &factory,
                &controller_cid_bytes,
                &IEditController_iid,
                "IPluginFactory::createInstance(IEditController)",
            )?;
            // SAFETY: controller is valid and host_context outlives this call.
            let res = unsafe { controller.initialize(host_context.as_ptr()) };
            if res != kResultOk {
                return Err(HostError::vst3(
                    "IPluginBase::initialize(controller)",
                    res,
                ));
            }
            self.controller_is_separate = true;
            self.controller_initialized = true;

            let cp_component = component.cast::<IConnectionPoint>();
            let cp_controller = controller.cast::<IConnectionPoint>();
            if let (Some(cp_component), Some(cp_controller)) = (cp_component, cp_controller) {
                // SAFETY: both objects implement IConnectionPoint and stay alive in the
                // instance; connect links the component and its separate controller.
                let first = unsafe { cp_component.connect(cp_controller.as_ptr()) };
                let second = unsafe { cp_controller.connect(cp_component.as_ptr()) };
                if first == kResultOk && second == kResultOk {
                    self.connections = Some((cp_component, cp_controller));
                } else if first == kResultOk {
                    // Undo the half-established connection before returning.
                    // SAFETY: the first connect succeeded on these valid objects.
                    unsafe {
                        let _ = cp_component.disconnect(cp_controller.as_ptr());
                    }
                }
            }
            self.controller = Some(controller);
        } else {
            let controller = component.cast::<IEditController>().ok_or_else(|| {
                HostError::Other(
                    "component does not implement IEditController and exposes no controller class"
                        .into(),
                )
            })?;
            self.controller = Some(controller);
        }
        Ok(())
    }

    /// Completes instance setup once component/controller are initialized.
    fn finish_init(&mut self) -> Result<()> {
        let component = self
            .component
            .clone()
            .ok_or_else(|| HostError::Other("missing component".into()))?;
        let controller = self
            .controller
            .clone()
            .ok_or_else(|| HostError::Other("missing controller".into()))?;

        let (component_handler, handler_state) = ComponentHandler::new();
        let handler = ComWrapper::new(component_handler)
            .to_com_ptr::<IComponentHandler>()
            .ok_or_else(|| HostError::Other("failed to build IComponentHandler".into()))?;
        // SAFETY: handler is a valid IComponentHandler kept alive in `self.component_handler`.
        let _ = unsafe { controller.setComponentHandler(handler.as_ptr()) };
        self.component_handler = Some(handler);
        self.latency_change_flag = Some(handler_state.latency_change_flag());
        self.restart_flag = Some(handler_state.restart_request_flag());
        self.parameter_refresh_flag = Some(handler_state.parameter_refresh_flag());
        self.component_handler_state = Some(handler_state);

        // The host frame resizes the floating editor window; the raw HWND is shared with the
        // editor handle and written by the editor window thread.
        let editor_hwnd = Arc::new(AtomicIsize::new(0));
        let frame = ComWrapper::new(PlugFrame::new(Arc::clone(&editor_hwnd)))
            .to_com_ptr::<IPlugFrame>()
            .ok_or_else(|| HostError::Other("failed to build IPlugFrame".into()))?;
        self.plug_frame = Some(frame.clone());

        let processor = component.cast::<IAudioProcessor>().ok_or_else(|| {
            HostError::Other("plugin component does not implement IAudioProcessor".into())
        })?;
        self.processor = Some(processor);

        self.refresh_bus_layout(&component)?;
        self.midi_input_ports = query_midi_ports(&component, BusDirections_::kInput as i32)?;
        self.midi_output_ports = query_midi_ports(&component, BusDirections_::kOutput as i32)?;
        self.midi_mapping = controller.cast::<IMidiMapping>();
        self.param_cache = query_parameters(&controller)?;
        self.param_lookup = build_param_lookup(&self.param_cache);

        // Editor handle driven by the host UI thread (floating Win32 window + IPlugView).
        let library = self
            .library
            .clone()
            .ok_or_else(|| HostError::Other("missing loaded library".into()))?;
        let preloaded_externally = library.was_preloaded_externally();
        self.editor = Some(Arc::new(Vst3Editor::new(
            controller,
            frame,
            editor_hwnd,
            library,
            self.info.name.clone(),
            preloaded_externally,
        )));
        self.refresh_midi_mapping();
        Ok(())
    }

    /// Queries the plugin's `IMidiMapping` table once on a non-audio thread (load/configure/
    /// restore). `process()` only reads the cached table, so the edit controller is never called
    /// from the audio thread.
    fn refresh_midi_mapping(&mut self) {
        let mut table = [[ParamId::MAX; VST3_MIDI_CONTROLLER_COUNT]; 16];
        if let Some(mapping) = self.midi_mapping.as_ref() {
            for channel in 0..16i16 {
                for controller in 0..VST3_MIDI_CONTROLLER_COUNT as i16 {
                    let mut param_id: ParamID = 0;
                    // SAFETY: `mapping` is a valid COM pointer owned by this instance;
                    // `param_id` is writable for one value.
                    let res = unsafe {
                        mapping.getMidiControllerAssignment(
                            0,
                            channel,
                            controller as i16,
                            &mut param_id,
                        )
                    };
                    if res == kResultOk && param_known(&self.param_lookup, param_id) {
                        table[channel as usize][controller as usize] = param_id;
                    }
                }
            }
        }
        self.midi_controller_map = table;
    }

    /// Re-reads the audio bus layout from the plugin and derives the exposed (non-zero-channel)
    /// bus list used by the host graph. Zero-channel placeholder buses stay in the full layout so
    /// `process()` can still report the plugin's exact bus count.
    fn refresh_bus_layout(&mut self, component: &ComPtr<IComponent>) -> Result<()> {
        let input_buses = query_audio_buses(component, BusDirections_::kInput as i32)?;
        let output_buses = query_audio_buses(component, BusDirections_::kOutput as i32)?;
        let (host_input_buses, input_full_to_host) = host_bus_view(&input_buses);
        let (host_output_buses, output_full_to_host) = host_bus_view(&output_buses);
        self.input_buses = input_buses;
        self.output_buses = output_buses;
        self.host_input_buses = host_input_buses;
        self.host_output_buses = host_output_buses;
        self.input_full_to_host = input_full_to_host;
        self.output_full_to_host = output_full_to_host;
        Ok(())
    }

    /// Stops processing, terminates the plugin and releases every COM object, then unloads the
    /// DLL. Safe to call multiple times and after a partially failed initialization.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        // Stop the editor window first: its view must be detached (on the editor's own thread)
        // and released before the controller is terminated or the DLL can be unloaded.
        if let Some(editor) = self.editor.take() {
            editor.shutdown();
        }

        if self.processing {
            if let Some(processor) = &self.processor {
                // SAFETY: processor is a valid COM pointer owned by this instance.
                let _ = unsafe { processor.setProcessing(0) };
            }
            self.processing = false;
        }
        if self.active {
            if let Some(component) = &self.component {
                // SAFETY: component is a valid COM pointer owned by this instance.
                let _ = unsafe { component.setActive(0) };
            }
            self.active = false;
        }
        if let Some((cp_component, cp_controller)) = self.connections.take() {
            // SAFETY: both connection points are valid and were connected in from_factory.
            unsafe {
                let _ = cp_component.disconnect(cp_controller.as_ptr());
                let _ = cp_controller.disconnect(cp_component.as_ptr());
            }
        }
        if self.controller_is_separate && self.controller_initialized {
            if let Some(controller) = &self.controller {
                // SAFETY: controller was initialized by this instance and not yet terminated.
                let _ = unsafe { controller.terminate() };
            }
            self.controller_initialized = false;
        }
        if self.component_initialized {
            if let Some(component) = &self.component {
                // SAFETY: component was initialized by this instance and not yet terminated.
                let _ = unsafe { component.terminate() };
            }
            self.component_initialized = false;
        }

        // Release every plugin COM reference before releasing the factory and the DLL.
        self.controller = None;
        self.midi_mapping = None;
        self.processor = None;
        self.component = None;
        self.component_handler = None;
        self.component_handler_state = None;
        self.latency_change_flag = None;
        self.restart_flag = None;
        self.parameter_refresh_flag = None;
        self.host_context = None;
        self.plug_frame = None;
        self.factory = None;
        // Unload the DLL last (LoadedLibrary calls ExitDll, then frees the library).
        self.library = None;
    }

    fn parameter_exists(&self, id: ParamId) -> bool {
        param_known(&self.param_lookup, id)
    }

    fn require_component(&self) -> Result<&ComPtr<IComponent>> {
        if self.stopped {
            return Err(HostError::InvalidState("plugin is stopped"));
        }
        self.component
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is stopped"))
    }

    fn require_controller(&self) -> Result<&ComPtr<IEditController>> {
        if self.stopped {
            return Err(HostError::InvalidState("plugin is stopped"));
        }
        self.controller
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is stopped"))
    }
}

impl Drop for Vst3Instance {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn query_audio_buses(component: &ComPtr<IComponent>, direction: BusDirection) -> Result<Vec<AudioBusInfo>> {
    // SAFETY: component is an initialized valid COM pointer.
    let count = unsafe { component.getBusCount(MediaTypes_::kAudio as i32, direction) };
    if count < 0 {
        return Err(HostError::Other(format!(
            "IComponent::getBusCount returned {count}"
        )));
    }
    let mut buses = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: `BusInfo` is a plain C struct valid when zero-initialized.
        let mut info: BusInfo = unsafe { zeroed() };
        // SAFETY: component is valid and `info` is writable for one BusInfo.
        let res = unsafe {
            component.getBusInfo(MediaTypes_::kAudio as i32, direction, index, &mut info)
        };
        if res != kResultOk {
            return Err(HostError::vst3("IComponent::getBusInfo", res));
        }
        buses.push(AudioBusInfo {
            name: wstr_to_string(&info.name),
            channel_count: info.channelCount.max(0) as usize,
            is_main: info.busType == BusTypes_::kMain as i32,
        });
    }
    Ok(buses)
}

/// Builds the exposed (non-zero-channel) bus list and, for every full bus, the index of its
/// exposed bus (`None` for zero-channel placeholder buses that receive/provide no buffers).
fn host_bus_view(buses: &[AudioBusInfo]) -> (Vec<AudioBusInfo>, Vec<Option<usize>>) {
    let mut host = Vec::with_capacity(buses.len());
    let mut full_to_host = Vec::with_capacity(buses.len());
    for bus in buses {
        if bus.channel_count > 0 {
            full_to_host.push(Some(host.len()));
            host.push(bus.clone());
        } else {
            full_to_host.push(None);
        }
    }
    (host, full_to_host)
}

fn query_midi_ports(
    component: &ComPtr<IComponent>,
    direction: BusDirection,
) -> Result<Vec<MidiPortInfo>> {
    // SAFETY: component is an initialized valid COM pointer.
    let count = unsafe { component.getBusCount(MediaTypes_::kEvent as i32, direction) };
    if count < 0 {
        return Err(HostError::Other(format!(
            "IComponent::getBusCount(kEvent) returned {count}"
        )));
    }
    let mut ports = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: `BusInfo` is a plain C struct valid when zero-initialized.
        let mut info: BusInfo = unsafe { zeroed() };
        // SAFETY: component is valid and `info` is writable for one BusInfo.
        let res = unsafe {
            component.getBusInfo(MediaTypes_::kEvent as i32, direction, index, &mut info)
        };
        if res != kResultOk {
            continue;
        }
        ports.push(MidiPortInfo {
            name: wstr_to_string(&info.name),
            is_main: info.busType == BusTypes_::kMain as i32 || index == 0,
        });
    }
    Ok(ports)
}

fn empty_vst3_event(type_: u16, sample_offset: i32) -> Event {
    // SAFETY: `Event` is a plain C struct for which an all-zero value is valid; only the union
    // payload is left unset and is always written before the event is handed to the plugin.
    let mut event: Event = unsafe { zeroed() };
    event.busIndex = 0;
    event.sampleOffset = sample_offset;
    event.ppqPosition = 0.0;
    event.flags = 0;
    event.r#type = type_;
    event
}

fn clamped_event_offset(event: &MidiEvent, num_samples: usize) -> u32 {
    let max_offset = num_samples.saturating_sub(1).min(i32::MAX as usize) as u32;
    event.offset().min(max_offset)
}

/// Some VST3 plug-ins return `kNotImplemented` (E_NOTIMPL) or `kResultFalse` from
/// `IAudioProcessor::setProcessing` even though they process audio correctly (for example AIR
/// Mini Grand returns E_NOTIMPL from `setProcessing(true)`). Commercial hosts proceed in that
/// case; only genuine errors are rejected.
fn set_processing_tolerated(result: i32) -> bool {
    result == kResultOk || result == kResultFalse || result == kNotImplemented
}

/// Converts a note/pressure event to its VST3 event representation. CC, pitch bend, channel
/// pressure and program changes are not VST3 events (see `midi_event_to_mapping`).
fn midi_event_to_vst3_event(event: &MidiEvent, num_samples: usize) -> Option<Event> {
    let offset = clamped_event_offset(event, num_samples) as i32;
    let channel = |channel: u8| channel.min(15) as i16;
    let pitch = |key: u8| key.min(127) as i16;
    let velocity = |velocity: f32| {
        if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let pressure = |pressure: f32| {
        if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let note_id = |note_id: Option<i32>| note_id.unwrap_or(-1);
    match *event {
        MidiEvent::NoteOn {
            channel: ch,
            key,
            velocity: vel,
            note_id: id,
            ..
        } => {
            let mut vst = empty_vst3_event(Event_::EventTypes_::kNoteOnEvent as u16, offset);
            vst.__field0.noteOn = NoteOnEvent {
                channel: channel(ch),
                pitch: pitch(key),
                tuning: 0.0,
                velocity: velocity(vel),
                length: 0,
                noteId: note_id(id),
            };
            Some(vst)
        }
        MidiEvent::NoteOff {
            channel: ch,
            key,
            velocity: vel,
            note_id: id,
            ..
        } => {
            let mut vst = empty_vst3_event(Event_::EventTypes_::kNoteOffEvent as u16, offset);
            vst.__field0.noteOff = NoteOffEvent {
                channel: channel(ch),
                pitch: pitch(key),
                velocity: velocity(vel),
                noteId: note_id(id),
                tuning: 0.0,
            };
            Some(vst)
        }
        MidiEvent::PolyPressure {
            channel: ch,
            key,
            pressure: p,
            note_id: id,
            ..
        } => {
            let mut vst = empty_vst3_event(Event_::EventTypes_::kPolyPressureEvent as u16, offset);
            vst.__field0.polyPressure = PolyPressureEvent {
                channel: channel(ch),
                pitch: pitch(key),
                pressure: pressure(p),
                noteId: note_id(id),
            };
            Some(vst)
        }
        _ => None,
    }
}

/// Maps a MIDI controller event through the plugin's `IMidiMapping` extension (VST3 has no CC or
/// pitch bend events). Returns the parameter id and normalized value to send as a parameter change.
fn midi_event_to_mapping(
    event: &MidiEvent,
    mapping: &[[ParamId; VST3_MIDI_CONTROLLER_COUNT]; 16],
) -> Option<(ParamID, f64)> {
    let (channel, controller, value) = match *event {
        MidiEvent::ControlChange {
            channel,
            controller,
            value,
            ..
        } => (
            channel.min(15),
            controller.min(127) as i16,
            value.min(127) as f64 / 127.0,
        ),
        MidiEvent::PitchBend { channel, value, .. } => (
            channel.min(15),
            ControllerNumbers_::kPitchBend as i16,
            value.min(16383) as f64 / 16383.0,
        ),
        MidiEvent::ChannelPressure {
            channel, pressure, ..
        } => (
            channel.min(15),
            ControllerNumbers_::kAfterTouch as i16,
            if pressure.is_finite() {
                pressure.clamp(0.0, 1.0) as f64
            } else {
                0.0
            },
        ),
        MidiEvent::ProgramChange {
            channel, program, ..
        } => (
            channel.min(15),
            ControllerNumbers_::kCtrlProgramChange as i16,
            program.min(127) as f64 / 127.0,
        ),
        _ => return None,
    };
    let param_id = *mapping
        .get(channel as usize)
        .and_then(|row| row.get(controller as usize))?;
    if param_id == ParamId::MAX {
        return None;
    }
    Some((param_id, value.clamp(0.0, 1.0)))
}

/// Converts a VST3 output event emitted by the plugin back to the internal `MidiEvent` type.
fn vst3_event_to_midi(event: &Event, num_samples: usize) -> Option<MidiEvent> {
    let max_offset = num_samples.saturating_sub(1).min(u32::MAX as usize) as i32;
    let offset = event.sampleOffset.clamp(0, max_offset.max(0)) as u32;
    let type_ = event.r#type;
    if type_ == Event_::EventTypes_::kNoteOnEvent as u16 {
        // SAFETY: the event type tag selects the active union field.
        let note = unsafe { event.__field0.noteOn };
        return Some(MidiEvent::NoteOn {
            offset,
            channel: note.channel.clamp(0, 15) as u8,
            key: note.pitch.clamp(0, 127) as u8,
            velocity: if note.velocity.is_finite() {
                note.velocity.clamp(0.0, 1.0)
            } else {
                0.0
            },
            note_id: (note.noteId >= 0).then_some(note.noteId),
        });
    }
    if type_ == Event_::EventTypes_::kNoteOffEvent as u16 {
        // SAFETY: the event type tag selects the active union field.
        let note = unsafe { event.__field0.noteOff };
        return Some(MidiEvent::NoteOff {
            offset,
            channel: note.channel.clamp(0, 15) as u8,
            key: note.pitch.clamp(0, 127) as u8,
            velocity: if note.velocity.is_finite() {
                note.velocity.clamp(0.0, 1.0)
            } else {
                0.0
            },
            note_id: (note.noteId >= 0).then_some(note.noteId),
        });
    }
    if type_ == Event_::EventTypes_::kPolyPressureEvent as u16 {
        // SAFETY: the event type tag selects the active union field.
        let pressure = unsafe { event.__field0.polyPressure };
        return Some(MidiEvent::PolyPressure {
            offset,
            channel: pressure.channel.clamp(0, 15) as u8,
            key: pressure.pitch.clamp(0, 127) as u8,
            pressure: if pressure.pressure.is_finite() {
                pressure.pressure.clamp(0.0, 1.0)
            } else {
                0.0
            },
            note_id: (pressure.noteId >= 0).then_some(pressure.noteId),
        });
    }
    if type_ == Event_::EventTypes_::kLegacyMIDICCOutEvent as u16 {
        // SAFETY: the event type tag selects the active union field.
        let midi = unsafe { event.__field0.midiCCOut };
        let channel = (midi.channel as u8) & 0x0F;
        let value = (midi.value as u8) & 0x7F;
        let value2 = (midi.value2 as u8) & 0x7F;
        match midi.controlNumber {
            0..=127 => {
                return Some(MidiEvent::ControlChange {
                    offset,
                    channel,
                    controller: midi.controlNumber & 0x7F,
                    value,
                });
            }
            // kAfterTouch
            128 => {
                return Some(MidiEvent::ChannelPressure {
                    offset,
                    channel,
                    pressure: value as f32 / 127.0,
                });
            }
            // kPitchBend
            129 => {
                return Some(MidiEvent::PitchBend {
                    offset,
                    channel,
                    value: value as u16 | ((value2 as u16) << 7),
                });
            }
            // kCtrlProgramChange
            130 => {
                return Some(MidiEvent::ProgramChange {
                    offset,
                    channel,
                    program: value,
                });
            }
            _ => return None,
        }
    }
    None
}

fn query_parameters(controller: &ComPtr<IEditController>) -> Result<Vec<PluginParamInfo>> {
    // SAFETY: controller is an initialized valid COM pointer.
    let count = unsafe { controller.getParameterCount() };
    if count < 0 {
        return Err(HostError::Other(format!(
            "IEditController::getParameterCount returned {count}"
        )));
    }
    let mut params = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: `ParameterInfo` is a plain C struct valid when zero-initialized.
        let mut info: ParameterInfo = unsafe { zeroed() };
        // SAFETY: controller is valid and `info` is writable for one ParameterInfo.
        let res = unsafe { controller.getParameterInfo(index, &mut info) };
        if res != kResultOk {
            continue;
        }
        let flags = info.flags as u32;
        params.push(PluginParamInfo {
            id: info.id,
            title: wstr_to_string(&info.title),
            short_title: wstr_to_string(&info.shortTitle),
            units: wstr_to_string(&info.units),
            step_count: info.stepCount,
            default_normalized: info.defaultNormalizedValue,
            can_automate: flags & ParameterInfo_::ParameterFlags_::kCanAutomate as u32 != 0,
            read_only: flags & ParameterInfo_::ParameterFlags_::kIsReadOnly as u32 != 0,
            hidden: flags & ParameterInfo_::ParameterFlags_::kIsHidden as u32 != 0,
            is_bypass: flags & ParameterInfo_::ParameterFlags_::kIsBypass as u32 != 0,
        });
    }
    Ok(params)
}

fn arrangement_for_channels(channels: usize) -> SpeakerArrangement {
    match channels {
        1 => SpeakerArr::kMono,
        2 => SpeakerArr::kStereo,
        _ => 0,
    }
}

fn capture_stream<F>(call: &'static str, write: F) -> Result<Vec<u8>>
where
    F: FnOnce(*mut IBStream) -> tresult,
{
    let wrapper = ComWrapper::new(MemoryStream::new(Vec::new()));
    let stream = wrapper
        .to_com_ptr::<IBStream>()
        .ok_or_else(|| HostError::Other("failed to build IBStream".into()))?;
    let res = write(stream.as_ptr());
    if res != kResultOk {
        return Err(HostError::vst3(call, res));
    }
    drop(stream);
    Ok(wrapper.bytes())
}

fn restore_stream<F>(data: Vec<u8>, call: &'static str, apply: F) -> Result<()>
where
    F: FnOnce(*mut IBStream) -> tresult,
{
    let wrapper = ComWrapper::new(MemoryStream::new(data));
    let stream = wrapper
        .to_com_ptr::<IBStream>()
        .ok_or_else(|| HostError::Other("failed to build IBStream".into()))?;
    let res = apply(stream.as_ptr());
    if res != kResultOk {
        return Err(HostError::vst3(call, res));
    }
    Ok(())
}

/// Optional controller state callbacks (separated components) may legally return
/// `kNotImplemented` or `kResultFalse`; treat those as an empty/no-op state.
fn capture_optional_stream<F>(call: &'static str, write: F) -> Result<Vec<u8>>
where
    F: FnOnce(*mut IBStream) -> tresult,
{
    let wrapper = ComWrapper::new(MemoryStream::new(Vec::new()));
    let stream = wrapper
        .to_com_ptr::<IBStream>()
        .ok_or_else(|| HostError::Other("failed to build IBStream".into()))?;
    let res = write(stream.as_ptr());
    drop(stream);
    if res == kResultOk {
        Ok(wrapper.bytes())
    } else if res == kNotImplemented || res == kResultFalse {
        Ok(Vec::new())
    } else {
        Err(HostError::vst3(call, res))
    }
}

fn restore_optional_stream<F>(data: Vec<u8>, call: &'static str, apply: F) -> Result<()>
where
    F: FnOnce(*mut IBStream) -> tresult,
{
    let wrapper = ComWrapper::new(MemoryStream::new(data));
    let stream = wrapper
        .to_com_ptr::<IBStream>()
        .ok_or_else(|| HostError::Other("failed to build IBStream".into()))?;
    let res = apply(stream.as_ptr());
    if res == kResultOk || res == kNotImplemented || res == kResultFalse {
        Ok(())
    } else {
        Err(HostError::vst3(call, res))
    }
}

fn sanitize_outputs(buffers: &mut ProcessBuffers<'_>, num_samples: usize) {
    for bus in buffers.outputs.iter_mut() {
        for channel in bus.channels.iter_mut() {
            for sample in channel[..num_samples].iter_mut() {
                if !sample.is_finite() || (*sample != 0.0 && sample.abs() < f32::MIN_POSITIVE) {
                    *sample = 0.0;
                }
            }
        }
    }
}

impl PluginInstance for Vst3Instance {
    fn info(&self) -> &InstanceInfo {
        &self.info
    }

    fn audio_input_buses(&self) -> &[AudioBusInfo] {
        &self.host_input_buses
    }

    fn audio_output_buses(&self) -> &[AudioBusInfo] {
        &self.host_output_buses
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
        if max_block_size == 0 || max_block_size > i32::MAX as usize {
            return Err(HostError::Other(format!(
                "invalid maximum block size {max_block_size}"
            )));
        }

        self.sample_rate = sample_rate;
        // Re-configuration: deactivate first but keep the plugin objects alive.
        if self.processing {
            if let Some(processor) = &self.processor {
                // SAFETY: processor is a valid COM pointer owned by this instance.
                let res = unsafe { processor.setProcessing(0) };
                if !set_processing_tolerated(res) {
                    return Err(HostError::vst3("IAudioProcessor::setProcessing(false)", res));
                }
            }
            self.processing = false;
        }
        if self.active {
            if let Some(component) = &self.component {
                // SAFETY: component is a valid COM pointer owned by this instance.
                let res = unsafe { component.setActive(0) };
                if res != kResultOk {
                    return Err(HostError::vst3("IComponent::setActive(false)", res));
                }
            }
            self.active = false;
        }

        let processor = self
            .processor
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is not initialized"))?
            .clone();
        let component = self
            .component
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is not initialized"))?
            .clone();

        // SAFETY: processor is a valid COM pointer.
        let res = unsafe { processor.canProcessSampleSize(SymbolicSampleSizes_::kSample32 as i32) };
        if res != kResultOk {
            return Err(HostError::Unsupported(
                "plugin does not support 32-bit float sample processing".into(),
            ));
        }

        let mut input_arrangements = Vec::with_capacity(self.input_buses.len());
        for (index, bus) in self.input_buses.iter().enumerate() {
            let mut arrangement: SpeakerArrangement = 0;
            // SAFETY: processor is valid and `arrangement` is writable for one value.
            let res = unsafe {
                processor.getBusArrangement(
                    BusDirections_::kInput as i32,
                    index as i32,
                    &mut arrangement,
                )
            };
            if res != kResultOk || arrangement == 0 {
                arrangement = arrangement_for_channels(bus.channel_count);
            }
            input_arrangements.push(arrangement);
        }
        let mut output_arrangements = Vec::with_capacity(self.output_buses.len());
        for (index, bus) in self.output_buses.iter().enumerate() {
            let mut arrangement: SpeakerArrangement = 0;
            // SAFETY: processor is valid and `arrangement` is writable for one value.
            let res = unsafe {
                processor.getBusArrangement(
                    BusDirections_::kOutput as i32,
                    index as i32,
                    &mut arrangement,
                )
            };
            if res != kResultOk || arrangement == 0 {
                arrangement = arrangement_for_channels(bus.channel_count);
            }
            output_arrangements.push(arrangement);
        }

        // SAFETY: both vectors are valid for their lengths (an empty Vec yields a dangling but
        // non-null aligned pointer that is never dereferenced when the count is 0). Some hosts'
        // plugins (including nih-plug) reject null pointers even for zero buses, so never pass null.
        let res = unsafe {
            processor.setBusArrangements(
                input_arrangements.as_mut_ptr(),
                input_arrangements.len() as i32,
                output_arrangements.as_mut_ptr(),
                output_arrangements.len() as i32,
            )
        };
        // kResultFalse means "arrangements not supported, keep the current ones" (allowed by the
        // VST3 spec). Plugins without any audio layout (e.g. MIDI-only plugins) answer so.
        if res != kResultOk && res != kResultFalse {
            return Err(HostError::vst3("IAudioProcessor::setBusArrangements", res));
        }

        // Negotiation may have changed channel counts; refresh bus descriptions (full layout for
        // process(), exposed non-zero buses for the host graph).
        self.refresh_bus_layout(&component)?;

        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: max_block_size as i32,
            sampleRate: sample_rate,
        };
        // SAFETY: processor is valid and `setup` is a valid ProcessSetup for this call.
        let res = unsafe { processor.setupProcessing(&mut setup) };
        if res != kResultOk {
            return Err(HostError::vst3("IAudioProcessor::setupProcessing", res));
        }

        // VST3 buses are inactive by default (BusInfo docs): the host must explicitly activate
        // every audio and event bus it wants the plugin to use. Many third-party plugins
        // (instruments like Kontakt, Surge XT, AIR synths...) silently ignore inactive buses,
        // while nih-plug examples happen to process regardless. Activate all declared buses
        // while in the Setup Done state, before setActive(true).
        for (media, direction) in [
            (MediaTypes_::kAudio as i32, BusDirections_::kInput as i32),
            (MediaTypes_::kAudio as i32, BusDirections_::kOutput as i32),
            (MediaTypes_::kEvent as i32, BusDirections_::kInput as i32),
            (MediaTypes_::kEvent as i32, BusDirections_::kOutput as i32),
        ] {
            // SAFETY: component is a valid COM pointer and media/direction are valid enums.
            let count = unsafe { component.getBusCount(media, direction) };
            if count <= 0 {
                continue;
            }
            for index in 0..count {
                // SAFETY: component is valid and index is within the declared bus count. Some
                // quirky plugins reject activation of optional buses; keep loading and let the
                // processing step report any real problem.
                let _ = unsafe { component.activateBus(media, direction, index, 1) };
            }
        }

        let input_channels: Vec<usize> = self
            .input_buses
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        let output_channels: Vec<usize> = self
            .output_buses
            .iter()
            .map(|bus| bus.channel_count)
            .collect();
        self.scratch = ProcessScratch::with_buses(&input_channels, &output_channels)?;

        // SAFETY: component is valid and setupProcessing has been called on its processor.
        let res = unsafe { component.setActive(1) };
        if res != kResultOk {
            return Err(HostError::vst3("IComponent::setActive(true)", res));
        }
        self.active = true;
        self.max_block_size = Some(max_block_size);
        self.refresh_midi_mapping();
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        if self.stopped {
            return Err(HostError::InvalidState("start after stop"));
        }
        if self.processing {
            return Ok(());
        }
        if !self.active {
            return Err(HostError::InvalidState("start before configure"));
        }
        let processor = self
            .processor
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is not initialized"))?;
        // SAFETY: component is active and processor is a valid COM pointer.
        let res = unsafe { processor.setProcessing(1) };
        if !set_processing_tolerated(res) {
            return Err(HostError::vst3("IAudioProcessor::setProcessing(true)", res));
        }
        self.processing = true;
        Ok(())
    }

    fn process(&mut self, buffers: &mut ProcessBuffers<'_>) -> Result<()> {
        if self.stopped {
            return Err(HostError::InvalidState("process after stop"));
        }
        if !self.processing {
            return Err(HostError::InvalidState("process before start"));
        }
        let num_samples = buffers.num_samples;
        if num_samples == 0 {
            return Ok(());
        }
        let max_block = self
            .max_block_size
            .ok_or(HostError::InvalidState("process before configure"))?;
        if num_samples > max_block {
            return Err(HostError::BufferMismatch(
                "block size exceeds configured maximum",
            ));
        }
        if buffers.inputs.len() != self.host_input_buses.len()
            || buffers.outputs.len() != self.host_output_buses.len()
        {
            return Err(HostError::BufferMismatch(
                "input/output bus count does not match plugin layout",
            ));
        }
        if self.scratch.in_buses.len() != self.input_buses.len()
            || self.scratch.out_buses.len() != self.output_buses.len()
        {
            return Err(HostError::BufferMismatch(
                "audio bus layout does not match configured scratch buffers",
            ));
        }
        for (given, declared) in buffers.inputs.iter().zip(self.host_input_buses.iter()) {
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
        for (given, declared) in buffers.outputs.iter().zip(self.host_output_buses.iter()) {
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

        // Split borrows: `processor`, `param_cache` (immutable) and `scratch` (mutable) are
        // distinct fields.
        let Self {
            processor,
            scratch,
            param_cache: _,
            param_lookup,
            pending_param_changes,
            midi_controller_map,
            midi_output_ports,
            input_buses,
            output_buses,
            input_full_to_host,
            output_full_to_host,
            ..
        } = self;
        let processor = processor
            .as_ref()
            .ok_or(HostError::InvalidState("plugin is not initialized"))?;
        let inputs = buffers.inputs;
        let outputs = &mut *buffers.outputs;
        let param_changes = buffers.param_changes;
        let midi_in = buffers.midi_in;
        let midi_out = &mut *buffers.midi_out;
        // Report the plugin's complete declared bus count (including zero-channel placeholder
        // buses) while only real buses receive host buffers.
        let num_inputs = input_buses.len() as i32;
        let num_outputs = output_buses.len() as i32;

        // Fill the preallocated VST3 input parameter-change queues for this block. Unknown
        // parameter ids and non-finite values are dropped silently; no allocation happens here.
        if let Some(changes) = scratch.parameter_changes.as_ref() {
            changes.reset();
            // Deliver parameter values set through `set_parameter()` before the first block
            // (including restored host parameters on separated component/controller plugins).
            for change in pending_param_changes.drain(..) {
                if param_known(param_lookup, change.id) {
                    let _ = changes.push(change.id, change.normalized, 0, num_samples);
                }
            }
            for change in param_changes {
                if param_known(param_lookup, change.id) {
                    let _ = changes.push(
                        change.id,
                        change.normalized,
                        change.sample_offset,
                        num_samples,
                    );
                }
            }
        }

        // Convert MIDI input to VST3 events (notes/pressure) or mapped parameter changes
        // (CCs, pitch bend, channel pressure, program change via IMidiMapping).
        if let Some(events) = scratch.input_events.as_ref() {
            events.clear();
            for event in midi_in {
                if let Some(vst_event) = midi_event_to_vst3_event(event, num_samples) {
                    let _ = events.push(vst_event);
                } else if let Some((id, value)) =
                    midi_event_to_mapping(event, midi_controller_map)
                {
                    if param_known(param_lookup, id) {
                        if let Some(changes) = scratch.parameter_changes.as_ref() {
                            let _ = changes.push(
                                id,
                                value,
                                clamped_event_offset(event, num_samples),
                                num_samples,
                            );
                        }
                    }
                }
            }
        }
        let input_events_ptr = match scratch.input_events_ptr.as_ref() {
            Some(ptr) if !midi_in.is_empty() => ptr.as_ptr(),
            _ => null_mut(),
        };
        if let Some(events) = scratch.output_events.as_ref() {
            events.clear();
        }
        let output_events_ptr = match scratch.output_events_ptr.as_ref() {
            Some(ptr) if !midi_output_ports.is_empty() => ptr.as_ptr(),
            _ => null_mut(),
        };
        let has_parameter_changes = !param_changes.is_empty()
            || scratch
                .parameter_changes
                .as_ref()
                .is_some_and(|changes| !changes.is_empty());
        let input_changes_ptr = match scratch.parameter_changes_ptr.as_ref() {
            Some(ptr) if has_parameter_changes => ptr.as_ptr(),
            _ => null_mut(),
        };
        // Build the VST3 process context carrying the DAW transport (tempo, time signature,
        // position, play/record state). The struct is a plain C POD; all-zero is a valid base.
        // SAFETY: ProcessContext is a C struct of primitive fields for which zeroed is valid.
        let mut process_context: ProcessContext = unsafe { std::mem::zeroed() };
        let transport = buffers.transport.sanitized();
        process_context.sampleRate = self.sample_rate;
        process_context.projectTimeSamples = transport.pos_samples;
        process_context.continousTimeSamples = transport.pos_samples;
        process_context.projectTimeMusic = transport.pos_beats;
        process_context.barPositionMusic = {
            let beats_per_bar = (transport.time_sig_numerator as f64
                / transport.time_sig_denominator.max(1) as f64)
                * 4.0;
            if beats_per_bar > 0.0 {
                (transport.pos_beats / beats_per_bar).floor() * beats_per_bar
            } else {
                0.0
            }
        };
        process_context.tempo = transport.tempo;
        process_context.timeSigNumerator = transport.time_sig_numerator as i32;
        process_context.timeSigDenominator = transport.time_sig_denominator as i32;
        // On Windows the VST3 bindings type these constants as `c_int`, on Linux as `c_uint`.
        #[allow(clippy::unnecessary_cast)]
        let state_flags = (ProcessContext_::StatesAndFlags_::kTempoValid
            | ProcessContext_::StatesAndFlags_::kTimeSigValid
            | ProcessContext_::StatesAndFlags_::kProjectTimeMusicValid
            | ProcessContext_::StatesAndFlags_::kBarPositionValid
            | ProcessContext_::StatesAndFlags_::kContTimeValid
            | if transport.playing {
                ProcessContext_::StatesAndFlags_::kPlaying
            } else {
                0
            }
            | if transport.recording {
                ProcessContext_::StatesAndFlags_::kRecording
            } else {
                0
            }) as u32;
        process_context.state = state_flags;

        for (bus_index, vst_bus) in scratch.in_buses.iter_mut().enumerate() {
            vst_bus.numChannels = 0;
            vst_bus.silenceFlags = 0;
            vst_bus.__field0.channelBuffers32 = null_mut();
            let Some(host_index) = input_full_to_host[bus_index] else {
                continue; // zero-channel placeholder bus: keep an empty bus descriptor
            };
            let bus = &inputs[host_index];
            let ptrs = &mut scratch.in_ptrs[bus_index];
            for (channel_index, channel) in bus.channels.iter().enumerate() {
                ptrs[channel_index] = channel.as_ptr() as *mut Sample32;
            }
            vst_bus.numChannels = ptrs.len() as i32;
            vst_bus.__field0.channelBuffers32 = if ptrs.is_empty() {
                null_mut()
            } else {
                ptrs.as_mut_ptr()
            };
        }
        for (bus_index, vst_bus) in scratch.out_buses.iter_mut().enumerate() {
            vst_bus.numChannels = 0;
            vst_bus.silenceFlags = 0;
            vst_bus.__field0.channelBuffers32 = null_mut();
            let Some(host_index) = output_full_to_host[bus_index] else {
                continue; // zero-channel placeholder bus: keep an empty bus descriptor
            };
            let bus = &mut outputs[host_index];
            let ptrs = &mut scratch.out_ptrs[bus_index];
            for (channel_index, channel) in bus.channels.iter_mut().enumerate() {
                ptrs[channel_index] = channel.as_mut_ptr();
            }
            vst_bus.numChannels = ptrs.len() as i32;
            vst_bus.__field0.channelBuffers32 = if ptrs.is_empty() {
                null_mut()
            } else {
                ptrs.as_mut_ptr()
            };
        }

        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: num_samples as i32,
            numInputs: num_inputs,
            numOutputs: num_outputs,
            inputs: if num_inputs == 0 {
                null_mut()
            } else {
                scratch.in_buses.as_mut_ptr()
            },
            outputs: if num_outputs == 0 {
                null_mut()
            } else {
                scratch.out_buses.as_mut_ptr()
            },
            inputParameterChanges: input_changes_ptr,
            outputParameterChanges: null_mut(),
            inputEvents: input_events_ptr,
            outputEvents: output_events_ptr,
            processContext: &mut process_context,
        };

        // SAFETY: the plugin is active and processing, ProcessData describes valid bus arrays and
        // preallocated channel pointer tables that outlive this call, and numSamples does not
        // exceed the configured maximum block size. Event and parameter-change pointers are null
        // or point to preallocated COM objects owned by `scratch`, which outlive the call.
        let res = unsafe { processor.process(&mut data) };

        // Copy events produced by the plugin (notes, pressure, legacy MIDI CCs) back into the
        // internal MIDI format without allocating: stop when the caller's buffer is full.
        midi_out.clear();
        if let Some(events) = scratch.output_events.as_ref() {
            let mut index = 0usize;
            while let Some(vst_event) = events.get(index) {
                index += 1;
                if midi_out.len() >= midi_out.capacity() {
                    break;
                }
                if let Some(midi_event) = vst3_event_to_midi(&vst_event, num_samples) {
                    if midi_out.len() < midi_out.capacity() {
                        midi_out.push(midi_event);
                    }
                }
            }
        }

        // Keep the host output finite and free of denormals regardless of the plugin's output.
        sanitize_outputs(buffers, num_samples);

        if res != kResultOk {
            return Err(HostError::vst3("IAudioProcessor::process", res));
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.shutdown();
    }

    fn latency_samples(&self) -> u32 {
        match &self.processor {
            // SAFETY: processor is a valid COM pointer owned by this instance.
            Some(processor) if !self.stopped => unsafe { processor.getLatencySamples() },
            _ => 0,
        }
    }

    fn latency_change_flag(&self) -> Option<Arc<AtomicBool>> {
        self.latency_change_flag.clone()
    }

    fn restart_request_flag(&self) -> Option<Arc<AtomicBool>> {
        self.restart_flag.clone()
    }

    fn take_restart_request(&mut self) -> bool {
        self.restart_flag
            .as_ref()
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel))
    }

    fn parameter_refresh_flag(&self) -> Option<Arc<AtomicBool>> {
        self.parameter_refresh_flag.clone()
    }

    fn take_parameter_refresh(&mut self) -> bool {
        let pending = self
            .parameter_refresh_flag
            .as_ref()
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel));
        if pending && !self.stopped {
            if let Ok(controller) = self.require_controller() {
                if let Ok(params) = query_parameters(controller) {
                    self.param_lookup = build_param_lookup(&params);
                    self.param_cache = params;
                }
                self.refresh_midi_mapping();
            }
        }
        pending
    }

    fn parameter_count(&self) -> usize {
        self.param_cache.len()
    }

    fn parameter_info(&self, index: usize) -> Result<PluginParamInfo> {
        self.param_cache.get(index).cloned().ok_or_else(|| {
            HostError::Other(format!(
                "parameter index {index} out of range ({} parameters)",
                self.param_cache.len()
            ))
        })
    }

    fn parameter_value(&self, id: ParamId) -> Result<f64> {
        if !self.parameter_exists(id) {
            return Err(HostError::UnknownParameter(id));
        }
        let controller = self.require_controller()?;
        // SAFETY: controller is a valid COM pointer and the parameter id was validated.
        Ok(unsafe { controller.getParamNormalized(id) })
    }

    fn set_parameter(&mut self, id: ParamId, normalized: f64) -> Result<()> {
        if !self.parameter_exists(id) {
            return Err(HostError::UnknownParameter(id));
        }
        if !(0.0..=1.0).contains(&normalized) {
            return Err(HostError::InvalidParameterValue(normalized));
        }
        let controller = self.require_controller()?.clone();
        // SAFETY: controller is a valid COM pointer, id exists and value is in 0..=1.
        let res = unsafe { controller.setParamNormalized(id, normalized) };
        if res != kResultOk {
            return Err(HostError::vst3("IEditController::setParamNormalized", res));
        }
        if let Some(entry) = self
            .pending_param_changes
            .iter_mut()
            .find(|change| change.id == id)
        {
            entry.normalized = normalized;
        } else if self.pending_param_changes.len() < self.pending_param_changes.capacity() {
            self.pending_param_changes.push(ParamChange {
                id,
                normalized,
                sample_offset: 0,
            });
        }
        Ok(())
    }

    fn set_parameter_edit_callback(&mut self, callback: Option<ParameterEditCallback>) {
        if let Some(state) = &self.component_handler_state {
            state.set_callback(callback);
        }
    }

    fn parameter_display(&self, id: ParamId, normalized: f64) -> Result<String> {
        if !self.parameter_exists(id) {
            return Err(HostError::UnknownParameter(id));
        }
        let controller = self.require_controller()?;
        let mut buffer: String128 = [0; 128];
        // SAFETY: controller is a valid COM pointer and `buffer` is writable for one String128.
        let res = unsafe { controller.getParamStringByValue(id, normalized, &mut buffer) };
        if res != kResultOk {
            return Err(HostError::vst3("IEditController::getParamStringByValue", res));
        }
        Ok(wstr_to_string(&buffer))
    }

    fn parameter_normalized_to_plain(&self, id: ParamId, normalized: f64) -> Result<f64> {
        if !self.parameter_exists(id) {
            return Err(HostError::UnknownParameter(id));
        }
        let controller = self.require_controller()?;
        // SAFETY: controller is a valid COM pointer and the parameter id was validated.
        Ok(unsafe { controller.normalizedParamToPlain(id, normalized) })
    }

    fn parameter_plain_to_normalized(&self, id: ParamId, plain: f64) -> Result<f64> {
        if !self.parameter_exists(id) {
            return Err(HostError::UnknownParameter(id));
        }
        let controller = self.require_controller()?;
        // SAFETY: controller is a valid COM pointer and the parameter id was validated.
        Ok(unsafe { controller.plainParamToNormalized(id, plain) })
    }

    fn state(&self) -> Result<Vec<u8>> {
        let component = self.require_component()?;
        let component_state = capture_stream("IComponent::getState", |stream| {
            // SAFETY: stream is a valid IBStream pointer for the duration of this call.
            unsafe { component.getState(stream) }
        })?;
        if !self.controller_is_separate {
            return Ok(component_state);
        }
        let controller = self.require_controller()?;
        let controller_state = capture_optional_stream("IEditController::getState", |stream| {
            // SAFETY: stream is a valid IBStream pointer for the duration of this call.
            unsafe { controller.getState(stream) }
        })?;
        let mut out = Vec::with_capacity(4 + component_state.len() + controller_state.len());
        out.extend_from_slice(&(component_state.len() as u32).to_le_bytes());
        out.extend_from_slice(&component_state);
        out.extend_from_slice(&controller_state);
        Ok(out)
    }

    fn set_state(&mut self, data: &[u8]) -> Result<()> {
        self.pending_param_changes.clear();
        let component = self.require_component()?.clone();
        if !self.controller_is_separate {
            restore_stream(data.to_vec(), "IComponent::setState", |stream| {
                // SAFETY: stream is a valid IBStream pointer for the duration of this call.
                unsafe { component.setState(stream) }
            })?;
            self.refresh_midi_mapping();
            return Ok(());
        }

        let length_bytes: [u8; 4] = data
            .get(0..4)
            .and_then(|slice| slice.try_into().ok())
            .ok_or_else(|| HostError::Other("invalid state blob: missing length header".into()))?;
        let component_len = u32::from_le_bytes(length_bytes) as usize;
        let component_end = 4usize
            .checked_add(component_len)
            .ok_or_else(|| HostError::Other("invalid state blob: length overflow".into()))?;
        if component_end > data.len() {
            return Err(HostError::Other(
                "invalid state blob: truncated component state".into(),
            ));
        }
        let component_bytes = &data[4..component_end];
        let controller_bytes = &data[component_end..];

        restore_stream(
            component_bytes.to_vec(),
            "IComponent::setState",
            |stream| {
                // SAFETY: stream is a valid IBStream pointer for the duration of this call.
                unsafe { component.setState(stream) }
            },
        )?;
        let controller = self.require_controller()?.clone();
        restore_optional_stream(
            component_bytes.to_vec(),
            "IEditController::setComponentState",
            |stream| {
                // SAFETY: stream is a valid IBStream pointer for the duration of this call.
                unsafe { controller.setComponentState(stream) }
            },
        )?;
        if !controller_bytes.is_empty() {
            restore_optional_stream(
                controller_bytes.to_vec(),
                "IEditController::setState",
                |stream| {
                    // SAFETY: stream is a valid IBStream pointer for the duration of this call.
                    unsafe { controller.setState(stream) }
                },
            )?;
        }
        self.refresh_midi_mapping();
        Ok(())
    }

    fn has_editor(&self) -> bool {
        #[cfg(windows)]
        {
            *self.has_editor_probe.get_or_init(|| {
                let Ok(controller) = self.require_controller() else {
                    return false;
                };
                // VST3 only defines the "editor" view type (`ViewType::kEditor`); passing nullptr
                // is not portable and makes most plug-ins (including standard SDK EditController)
                // return null.
                // SAFETY: controller is a valid COM pointer; kEditor is a static NUL-terminated
                // string; createView returns a new owned IPlugView reference or null.
                let view = unsafe { controller.createView(ViewType::kEditor) };
                if view.is_null() {
                    return false;
                }
                // SAFETY: the returned pointer is an owned IPlugView reference; wrapping it in a
                // ComPtr<FUnknown> releases it immediately (IPlugView derives from FUnknown).
                if let Some(view) = unsafe { ComPtr::<FUnknown>::from_raw(view as *mut FUnknown) } {
                    drop(view);
                }
                true
            })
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

#[cfg(all(test, windows))]
impl Vst3Instance {
    /// Test-only access to the concrete editor handle (lets editor tests inspect the HWND).
    pub(crate) fn concrete_editor(&self) -> Option<Arc<Vst3Editor>> {
        self.editor.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn set_processing_accepts_not_implemented_and_false_from_quirky_plugins() {
        assert!(set_processing_tolerated(kResultOk));
        assert!(set_processing_tolerated(kResultFalse));
        assert!(set_processing_tolerated(kNotImplemented));
        assert!(!set_processing_tolerated(kInternalError));
        assert!(!set_processing_tolerated(kInvalidArgument));
    }

    fn test_class(name: &str, seed: u8, category: &str) -> Vst3ClassInfo {
        Vst3ClassInfo {
            cid: [seed; 16],
            cardinality: 1,
            category: category.to_string(),
            name: name.to_string(),
            class_flags: 0,
            sub_categories: String::new(),
            vendor: String::new(),
            version: String::new(),
            sdk_version: String::new(),
        }
    }

    #[test]
    fn selects_audio_module_class_by_id_among_shell_classes() {
        let path = PathBuf::from("shell.vst3");
        let first = test_class("First", 0x11, "Audio Module Class");
        let stereo = test_class("Stereo", 0x22, "Audio Module Class");
        let controller = test_class("Controller", 0x33, "Component Controller Class");
        let controller_cid = controller.cid_hex();
        let classes = vec![first.clone(), stereo.clone(), controller];

        // Empty id keeps the legacy behaviour: first audio module class.
        let chosen = select_audio_module_class(&path, classes.clone(), "").expect("first class");
        assert_eq!(chosen.name, "First");
        // Non-empty id selects the requested class regardless of order/formatting.
        let wanted = format!("{{{}}}", stereo.cid_hex().to_ascii_lowercase().replace('-', ""));
        let chosen = select_audio_module_class(&path, classes.clone(), &wanted).expect("stereo");
        assert_eq!(chosen.name, "Stereo");
        assert_eq!(chosen.cid, stereo.cid);
        // Unknown or non-audio class ids fail explicitly instead of loading another plugin.
        let err = select_audio_module_class(&path, classes.clone(), &controller_cid)
            .expect_err("controller class is not an audio module");
        assert!(err.to_string().contains("not found"), "{err}");
        let err = select_audio_module_class(&path, classes, "00000000-0000-0000-0000-000000000000")
            .expect_err("unknown class id");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn host_bus_view_skips_zero_channel_placeholder_buses() {
        let buses = vec![
            AudioBusInfo {
                name: "0 In".to_string(),
                channel_count: 0,
                is_main: true,
            },
            AudioBusInfo {
                name: "Stereo Out".to_string(),
                channel_count: 2,
                is_main: true,
            },
        ];
        let (host, map) = host_bus_view(&buses);
        assert_eq!(host.len(), 1);
        assert_eq!(host[0].name, "Stereo Out");
        assert_eq!(host[0].channel_count, 2);
        assert_eq!(map, vec![None, Some(0)]);
    }

    #[test]
    fn component_handler_forwards_edits_to_installed_callback() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("bundled")
            .join("gain.vst3");
        if !path.exists() {
            eprintln!("skipping edit callback test: '{}' not built", path.display());
            return;
        }
        let mut plugin = Vst3Instance::load(&path).expect("load gain");
        let seen: Arc<Mutex<Vec<(ParamId, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_by_callback = Arc::clone(&seen);
        plugin.set_parameter_edit_callback(Some(Arc::new(move |id, value| {
            seen_by_callback
                .lock()
                .expect("seen lock")
                .push((id, value));
        })));

        // Clone keeps the COM handler alive independently of the instance borrow.
        let handler = plugin
            .component_handler
            .as_ref()
            .expect("component handler installed")
            .clone();
        // SAFETY: handler is a valid IComponentHandler kept alive for this call.
        let res = unsafe { handler.performEdit(1234, 0.75) };
        assert_eq!(res, kResultOk);
        assert_eq!(*seen.lock().expect("seen lock"), vec![(1234, 0.75)]);

        plugin.set_parameter_edit_callback(None);
        // SAFETY: handler is still a valid IComponentHandler.
        let res = unsafe { handler.performEdit(1234, 0.25) };
        assert_eq!(res, kResultOk);
        assert_eq!(seen.lock().expect("seen lock").len(), 1);
        plugin.shutdown();
    }
}
