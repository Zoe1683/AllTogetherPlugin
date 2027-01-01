//! COM objects that the host provides to VST3 plugins: `IHostApplication`,
//! `IComponentHandler`, `IPlugFrame`, plus an in-memory `IBStream` used for state.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, RwLock};

use vst3::{Class, ComPtr, ComWrapper, Steinberg::Vst::*, Steinberg::*};

use crate::instance::ParameterEditCallback;

use super::util::write_utf16;

/// Host application context passed to `IPluginBase::initialize` and `IPluginFactory3::setHostContext`.
pub(crate) struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the VST3 caller passes a valid writable String128 (128 UTF-16 code units).
        let dst = &mut *name;
        write_utf16(dst, "AllTogetherPlugin Host");
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        _cid: *mut TUID,
        _iid: *mut TUID,
        _obj: *mut *mut c_void,
    ) -> tresult {
        // The host does not expose any additional VST3 objects through the context.
        kNoInterface
    }
}

/// Shared state behind [`ComponentHandler`], kept by the host instance so the edit callback can be
/// installed or cleared after the COM handler was given to the controller.
pub(crate) struct ComponentHandlerState {
    callback: RwLock<Option<ParameterEditCallback>>,
    /// Set when the plugin calls `restartComponent(kLatencyChanged)`; polled lock-free by the
    /// loader thread (never touched on the audio thread).
    latency_changed: Arc<AtomicBool>,
    /// Set when `restartComponent` reports a structural change (I/O, routing, parameter
    /// mapping, ...) that requires the host to re-query/recreate the plugin.
    restart_requested: Arc<AtomicBool>,
    /// Set when `restartComponent` reports parameter values or titles changed; the host
    /// refreshes its cached metadata/values without recreating the instance.
    parameter_refresh: Arc<AtomicBool>,
}

impl ComponentHandlerState {
    /// Shared flag signalling a latency change reported through `IComponentHandler`.
    pub(crate) fn latency_change_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.latency_changed)
    }

    /// Shared flag signalling a structural restart request reported through `IComponentHandler`.
    pub(crate) fn restart_request_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.restart_requested)
    }

    /// Shared flag signalling changed parameter values/titles reported through
    /// `IComponentHandler`.
    pub(crate) fn parameter_refresh_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.parameter_refresh)
    }

    pub(crate) fn set_callback(&self, callback: Option<ParameterEditCallback>) {
        // A poisoned lock only means an earlier callback install panicked; the slot is still usable
        // and this code never runs on the audio thread.
        let mut guard = self
            .callback
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = callback;
    }

    fn notify(&self, id: ParamID, value: ParamValue) {
        if !value.is_finite() {
            return;
        }
        let callback = {
            // Some plugins call `performEdit` from the audio thread: never block there. The
            // callback is only swapped by the loader when a plugin is (re)built, so a contended
            // read simply drops the edit instead of stalling audio.
            let guard = match self.callback.try_read() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            guard.clone()
        };
        if let Some(callback) = callback {
            callback(id, value.clamp(0.0, 1.0));
        }
    }
}

/// `IComponentHandler`: forwards parameter edits coming from the controller / plugin UI to the
/// host's callback (milestone 3).
pub(crate) struct ComponentHandler {
    state: Arc<ComponentHandlerState>,
}

impl ComponentHandler {
    pub(crate) fn new() -> (Self, Arc<ComponentHandlerState>) {
        let state = Arc::new(ComponentHandlerState {
            callback: RwLock::new(None),
            latency_changed: Arc::new(AtomicBool::new(false)),
            restart_requested: Arc::new(AtomicBool::new(false)),
            parameter_refresh: Arc::new(AtomicBool::new(false)),
        });
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl Class for ComponentHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, valueNormalized: ParamValue) -> tresult {
        self.state.notify(id, valueNormalized);
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        if flags & RestartFlags_::kLatencyChanged != 0 {
            self.state.latency_changed.store(true, Ordering::Release);
        }
        // Structural changes require the host to rebuild/recreate the instance so bus layouts,
        // routing and parameter mappings are queried again.
        const STRUCTURAL_FLAGS: int32 = RestartFlags_::kReloadComponent
            | RestartFlags_::kIoChanged
            | RestartFlags_::kRoutingInfoChanged
            | RestartFlags_::kParamIDMappingChanged
            | RestartFlags_::kMidiCCAssignmentChanged
            | RestartFlags_::kKeyswitchChanged
            | RestartFlags_::kNoteExpressionChanged
            | RestartFlags_::kPrefetchableSupportChanged
            | RestartFlags_::kIoTitlesChanged;
        if flags & STRUCTURAL_FLAGS != 0 {
            self.state.restart_requested.store(true, Ordering::Release);
        }
        // Parameter values/titles changes only require refreshing cached metadata/values, not a
        // full instance recreation (many plugins emit this on every preset load).
        const PARAMETER_FLAGS: int32 =
            RestartFlags_::kParamValuesChanged | RestartFlags_::kParamTitlesChanged;
        if flags & PARAMETER_FLAGS != 0 {
            self.state.parameter_refresh.store(true, Ordering::Release);
        }
        kResultOk
    }
}

/// Host `IPlugFrame`: lets the plugin view resize the floating Win32 editor window.
///
/// `hwnd` is the raw handle of the currently open editor window (`0` when closed), shared with
/// the editor thread. `resizeView` is called by the plugin from its UI thread, which is the
/// editor window's own thread.
pub(crate) struct PlugFrame {
    hwnd: Arc<AtomicIsize>,
}

impl PlugFrame {
    pub(crate) fn new(hwnd: Arc<AtomicIsize>) -> Self {
        Self { hwnd }
    }
}

impl Class for PlugFrame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for PlugFrame {
    unsafe fn resizeView(&self, view: *mut IPlugView, newSize: *mut ViewRect) -> tresult {
        if view.is_null() || newSize.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: both pointers were checked non-null; VST3 passes valid borrowed pointers.
        let size = unsafe { &*newSize };
        let width = size.right - size.left;
        let height = size.bottom - size.top;
        if width <= 0 || height <= 0 {
            return kResultOk;
        }
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd == 0 {
            return kResultOk;
        }
        // Post the resize to the window's owner thread: synchronous `WM_SIZE` inside the plugin's
        // `onSize`/`setFrame` call would re-enter `IPlugView::onSize` recursively.
        #[cfg(windows)]
        {
            if crate::editor::request_window_resize(hwnd, width, height) {
                kResultOk
            } else {
                kResultFalse
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (hwnd, width, height);
            kResultFalse
        }
    }
}

/// Maximum number of distinct parameter queues that can be sent in one audio block (one per
/// exposed host parameter).
pub(crate) const HOST_PARAM_QUEUE_CAPACITY: usize = 64;
/// Maximum number of points stored per parameter queue in one block.
const HOST_PARAM_QUEUE_POINT_CAPACITY: usize = 8;

#[derive(Clone, Copy)]
struct ParamPoint {
    sample_offset: i32,
    value: ParamValue,
}

impl Default for ParamPoint {
    fn default() -> Self {
        Self {
            sample_offset: 0,
            value: 0.0,
        }
    }
}

struct QueueState {
    id: ParamID,
    count: usize,
    points: [ParamPoint; HOST_PARAM_QUEUE_POINT_CAPACITY],
}

impl QueueState {
    fn empty() -> Self {
        Self {
            id: 0,
            count: 0,
            points: [ParamPoint::default(); HOST_PARAM_QUEUE_POINT_CAPACITY],
        }
    }
}

/// Host implementation of `IParamValueQueue`: one parameter id and up to
/// `HOST_PARAM_QUEUE_POINT_CAPACITY` `(sample offset, normalized value)` points.
///
/// Interior mutability is safe because the queue is filled by the host on the audio thread before
/// `IAudioProcessor::process` is called, then only read (or optionally written by the plugin)
/// during that synchronous call, and never shared between threads concurrently.
pub(crate) struct HostParamValueQueue {
    state: UnsafeCell<QueueState>,
}

// SAFETY: see the type-level invariant above; `Vst3Instance` is `Send` and owns the wrapper, so
// moving the instance to another thread moves the only access path to this queue.
unsafe impl Send for HostParamValueQueue {}
// SAFETY: no two threads access the queue at the same time (used synchronously by `process()`).
unsafe impl Sync for HostParamValueQueue {}

impl HostParamValueQueue {
    fn new() -> Self {
        Self {
            state: UnsafeCell::new(QueueState::empty()),
        }
    }

    fn reset(&self, id: ParamID) {
        // SAFETY: the host is the only accessor between audio blocks.
        let state = unsafe { &mut *self.state.get() };
        state.id = id;
        state.count = 0;
    }

    fn parameter_id_internal(&self) -> ParamID {
        // SAFETY: the host only reads this between audio blocks.
        unsafe { (*self.state.get()).id }
    }

    fn add_point_internal(&self, sample_offset: i32, value: ParamValue) -> Option<usize> {
        // SAFETY: the host is the only accessor while building the block's parameter changes.
        let state = unsafe { &mut *self.state.get() };
        if state.count >= HOST_PARAM_QUEUE_POINT_CAPACITY {
            return None;
        }
        // VST3 expects points in ascending sample-offset order. Host parameter changes and
        // mapped MIDI events can target the same parameter, so insert in order (stable for equal
        // offsets) instead of appending.
        let position = state.points[..state.count]
            .iter()
            .position(|point| point.sample_offset > sample_offset)
            .unwrap_or(state.count);
        if position < state.count {
            state.points.copy_within(position..state.count, position + 1);
        }
        state.points[position] = ParamPoint {
            sample_offset,
            value,
        };
        state.count += 1;
        Some(position)
    }
}

impl Class for HostParamValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for HostParamValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        // SAFETY: called by the plugin during the synchronous `process()` call.
        unsafe { (*self.state.get()).id }
    }

    unsafe fn getPointCount(&self) -> int32 {
        // SAFETY: called by the plugin during the synchronous `process()` call.
        unsafe { (*self.state.get()).count as int32 }
    }

    unsafe fn getPoint(
        &self,
        index: int32,
        sampleOffset: *mut int32,
        value: *mut ParamValue,
    ) -> tresult {
        if sampleOffset.is_null() || value.is_null() || index < 0 {
            return kInvalidArgument;
        }
        // SAFETY: called by the plugin during the synchronous `process()` call.
        let state = unsafe { &*self.state.get() };
        let Some(point) = state.points.get(index as usize).filter(|_| (index as usize) < state.count)
        else {
            return kInvalidArgument;
        };
        // SAFETY: both output pointers were checked non-null and are writable per the VST3 ABI.
        unsafe {
            *sampleOffset = point.sample_offset;
            *value = point.value;
        }
        kResultOk
    }

    unsafe fn addPoint(
        &self,
        sampleOffset: int32,
        value: ParamValue,
        index: *mut int32,
    ) -> tresult {
        if !value.is_finite() {
            return kInvalidArgument;
        }
        let Some(new_index) = self.add_point_internal(sampleOffset, value.clamp(0.0, 1.0)) else {
            return kResultFalse;
        };
        if !index.is_null() {
            // SAFETY: checked non-null above.
            unsafe {
                *index = new_index as int32;
            }
        }
        kResultOk
    }
}

struct QueueEntry {
    wrapper: ComWrapper<HostParamValueQueue>,
    ptr: ComPtr<IParamValueQueue>,
}

struct ParamChangesState {
    queues: Vec<QueueEntry>,
    count: usize,
}

/// Host implementation of `IParameterChanges`: a preallocated list of parameter value queues filled
/// for each audio block without allocating.
pub(crate) struct HostParameterChanges {
    state: UnsafeCell<ParamChangesState>,
}

// SAFETY: see `HostParamValueQueue`; the state is only touched by the audio thread between calls
// and synchronously during `process()`.
unsafe impl Send for HostParameterChanges {}
// SAFETY: the COM object is never accessed concurrently from two threads.
unsafe impl Sync for HostParameterChanges {}

impl HostParameterChanges {
    pub(crate) fn new(queue_capacity: usize) -> Option<Self> {
        let mut queues = Vec::with_capacity(queue_capacity);
        for _ in 0..queue_capacity {
            let wrapper = ComWrapper::new(HostParamValueQueue::new());
            let ptr = wrapper.to_com_ptr::<IParamValueQueue>()?;
            queues.push(QueueEntry { wrapper, ptr });
        }
        Some(Self {
            state: UnsafeCell::new(ParamChangesState { queues, count: 0 }),
        })
    }

    /// Clears the list before filling a new block (audio thread, no allocation).
    pub(crate) fn reset(&self) {
        // SAFETY: only the audio thread accesses the state between `process()` calls.
        let state = unsafe { &mut *self.state.get() };
        state.count = 0;
    }

    /// Adds one normalized parameter change for the current block. Returns `false` if the change
    /// was invalid or if a preallocated capacity was exhausted.
    pub(crate) fn push(
        &self,
        id: ParamID,
        value: ParamValue,
        sample_offset: u32,
        num_samples: usize,
    ) -> bool {
        if !value.is_finite() {
            return false;
        }
        let value = value.clamp(0.0, 1.0);
        let max_offset = num_samples.saturating_sub(1).min(i32::MAX as usize) as i32;
        let offset = (sample_offset.min(i32::MAX as u32) as i32).clamp(0, max_offset);

        // SAFETY: only the audio thread accesses the state between `process()` calls.
        let state = unsafe { &mut *self.state.get() };
        let active = state.count;
        for entry in state.queues.iter().take(active) {
            if entry.wrapper.parameter_id_internal() == id {
                return entry.wrapper.add_point_internal(offset, value).is_some();
            }
        }
        if active >= state.queues.len() {
            return false;
        }
        let entry = &mut state.queues[active];
        entry.wrapper.reset(id);
        if entry.wrapper.add_point_internal(offset, value).is_none() {
            return false;
        }
        state.count = active + 1;
        true
    }
}

impl Class for HostParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for HostParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        // SAFETY: called by the plugin during the synchronous `process()` call.
        unsafe { (*self.state.get()).count as int32 }
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 {
            return std::ptr::null_mut();
        }
        // SAFETY: called by the plugin during the synchronous `process()` call.
        let state = unsafe { &*self.state.get() };
        let index = index as usize;
        if index >= state.count {
            return std::ptr::null_mut();
        }
        state.queues[index].ptr.as_ptr()
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: checked non-null above; the VST3 caller passes a readable ParamID.
        let id = unsafe { *id };
        // SAFETY: called during the synchronous `process()` call.
        let state = unsafe { &mut *self.state.get() };
        let active = state.count;
        for (queue_index, entry) in state.queues.iter().take(active).enumerate() {
            if entry.wrapper.parameter_id_internal() == id {
                if !index.is_null() {
                    // SAFETY: checked non-null above; the caller passes writable int32.
                    unsafe {
                        *index = queue_index as int32;
                    }
                }
                return entry.ptr.as_ptr();
            }
        }
        if active >= state.queues.len() {
            return std::ptr::null_mut();
        }
        let entry = &mut state.queues[active];
        entry.wrapper.reset(id);
        let ptr = entry.ptr.as_ptr();
        state.count = active + 1;
        if !index.is_null() {
            // SAFETY: checked non-null above; the caller passes writable int32.
            unsafe {
                *index = active as int32;
            }
        }
        ptr
    }
}

/// Maximum number of VST3 events exchanged with a plugin in one audio block.
pub(crate) const HOST_EVENT_CAPACITY: usize = 512;

struct EventListState {
    events: Vec<Event>,
}

/// Host implementation of `IEventList`: a preallocated list of VST3 events filled for each audio
/// block without allocating. Used both for `ProcessData::inputEvents` (notes coming from the
/// graph) and `ProcessData::outputEvents` (events produced by the plugin).
pub(crate) struct HostEventList {
    state: UnsafeCell<EventListState>,
}

// SAFETY: the event list is only accessed by the audio thread between calls and synchronously
// during `IAudioProcessor::process` (VST3 may write output events from the audio thread only).
unsafe impl Send for HostEventList {}
// SAFETY: the COM object is never accessed concurrently from two threads.
unsafe impl Sync for HostEventList {}

impl HostEventList {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            state: UnsafeCell::new(EventListState {
                events: Vec::with_capacity(capacity),
            }),
        }
    }

    /// Clears the list before filling a new block (audio thread, no allocation).
    pub(crate) fn clear(&self) {
        // SAFETY: only the audio thread accesses the state between `process()` calls.
        let state = unsafe { &mut *self.state.get() };
        state.events.clear();
    }

    /// Appends one event; returns `false` when the preallocated capacity is exhausted.
    pub(crate) fn push(&self, event: Event) -> bool {
        // SAFETY: only the audio thread accesses the state between `process()` calls.
        let state = unsafe { &mut *self.state.get() };
        if state.events.len() >= state.events.capacity() {
            return false;
        }
        state.events.push(event);
        true
    }

    pub(crate) fn get(&self, index: usize) -> Option<Event> {
        // SAFETY: only the audio thread reads the state after `process()` returned.
        let state = unsafe { &*self.state.get() };
        state.events.get(index).copied()
    }
}

impl HostParameterChanges {
    /// Whether any parameter queue was added for the current block.
    pub(crate) fn is_empty(&self) -> bool {
        // SAFETY: only the audio thread reads the state between `process()` calls.
        let state = unsafe { &*self.state.get() };
        state.count == 0
    }
}

impl Class for HostEventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for HostEventList {
    unsafe fn getEventCount(&self) -> int32 {
        // SAFETY: called by the plugin during the synchronous `process()` call.
        let state = unsafe { &*self.state.get() };
        state.events.len() as int32
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        if e.is_null() || index < 0 {
            return kInvalidArgument;
        }
        // SAFETY: called by the plugin during the synchronous `process()` call.
        let state = unsafe { &*self.state.get() };
        let Some(event) = state.events.get(index as usize) else {
            return kInvalidArgument;
        };
        // SAFETY: checked non-null above; VST3 passes a writable Event.
        unsafe {
            *e = *event;
        }
        kResultOk
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: checked non-null above; VST3 passes a readable Event.
        let event = unsafe { *e };
        if self.push(event) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

/// In-memory `IBStream` used to capture/restore plugin state blobs.
pub(crate) struct MemoryStream {
    data: RefCell<Vec<u8>>,
    position: Cell<usize>,
}

impl MemoryStream {
    pub(crate) fn new(data: Vec<u8>) -> Self {
        Self {
            data: RefCell::new(data),
            position: Cell::new(0),
        }
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.data.borrow().clone()
    }
}

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

/// Hard upper bound for in-memory VST3 state streams: protects the host from a plugin seeking or
/// writing an absurd amount of memory.
const MAX_MEMORY_STREAM_BYTES: usize = 256 * 1024 * 1024;

impl IBStreamTrait for MemoryStream {
    unsafe fn read(
        &self,
        buffer: *mut c_void,
        numBytes: int32,
        numBytesRead: *mut int32,
    ) -> tresult {
        if buffer.is_null() || numBytes < 0 {
            return kInvalidArgument;
        }
        let data = self.data.borrow();
        let raw_pos = self.position.get();
        let pos = raw_pos.min(data.len());
        let count = (numBytes as usize).min(data.len() - pos);
        if count > 0 {
            // SAFETY: the caller guarantees `buffer` is writable for `numBytes` bytes and
            // `count <= numBytes`; the source slice is valid for `count` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data[pos..pos + count].as_ptr(),
                    buffer as *mut u8,
                    count,
                );
            }
        }
        // Preserve a position past EOF instead of rewinding it to the end of the data.
        self.position.set(raw_pos.saturating_add(count));
        if !numBytesRead.is_null() {
            // SAFETY: checked non-null above; VST3 contract passes a writable int32.
            unsafe {
                *numBytesRead = count as int32;
            }
        }
        kResultOk
    }

    unsafe fn write(
        &self,
        buffer: *mut c_void,
        numBytes: int32,
        numBytesWritten: *mut int32,
    ) -> tresult {
        if numBytes < 0 || (buffer.is_null() && numBytes > 0) {
            return kInvalidArgument;
        }
        let mut data = self.data.borrow_mut();
        let pos = self.position.get();
        let src: &[u8] = if numBytes == 0 {
            &[]
        } else {
            // SAFETY: the caller guarantees `buffer` is readable for `numBytes` bytes.
            unsafe { std::slice::from_raw_parts(buffer as *const u8, numBytes as usize) }
        };
        let Some(end) = pos.checked_add(src.len()) else {
            return kInvalidArgument;
        };
        if pos > MAX_MEMORY_STREAM_BYTES || end > MAX_MEMORY_STREAM_BYTES {
            return kInvalidArgument;
        }
        if pos > data.len() {
            data.resize(pos, 0);
        }
        if end > data.len() {
            data.resize(end, 0);
        }
        data[pos..end].copy_from_slice(src);
        self.position.set(end);
        if !numBytesWritten.is_null() {
            // SAFETY: checked non-null above; VST3 contract passes a writable int32.
            unsafe {
                *numBytesWritten = numBytes;
            }
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let len = self.data.borrow().len() as i64;
        let current = self.position.get() as i64;
        let new_pos = match mode as IBStream_::IStreamSeekMode {
            IBStream_::IStreamSeekMode_::kIBSeekSet => Some(pos),
            IBStream_::IStreamSeekMode_::kIBSeekCur => current.checked_add(pos),
            IBStream_::IStreamSeekMode_::kIBSeekEnd => len.checked_add(pos),
            _ => return kInvalidArgument,
        };
        let Some(new_pos) = new_pos else {
            return kInvalidArgument;
        };
        if new_pos < 0 || new_pos as u64 > MAX_MEMORY_STREAM_BYTES as u64 {
            return kInvalidArgument;
        }
        self.position.set(new_pos as usize);
        if !result.is_null() {
            // SAFETY: checked non-null above; VST3 contract passes a writable int64.
            unsafe {
                *result = new_pos;
            }
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: checked non-null above; VST3 contract passes a writable int64.
        unsafe {
            *pos = self.position.get() as i64;
        }
        kResultOk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vst3::{ComPtr, ComRef, ComWrapper};

    fn stream_ptr(data: Vec<u8>) -> (ComWrapper<MemoryStream>, ComPtr<IBStream>) {
        let stream = ComWrapper::new(MemoryStream::new(data));
        let ptr = stream
            .to_com_ptr::<IBStream>()
            .expect("MemoryStream implements IBStream");
        (stream, ptr)
    }

    #[test]
    fn memory_stream_write_seek_read() {
        let (wrapper, stream) = stream_ptr(Vec::new());
        let payload = [1u8, 2, 3, 4, 5];
        let mut written = 0i32;
        // SAFETY: stream is a valid IBStream and payload is readable for 5 bytes.
        let res = unsafe {
            stream.write(
                payload.as_ptr() as *mut c_void,
                payload.len() as i32,
                &mut written,
            )
        };
        assert_eq!(res, kResultOk);
        assert_eq!(written, 5);
        assert_eq!(wrapper.bytes(), payload);

        let mut pos = 0i64;
        // SAFETY: stream is valid and pos is a writable i64.
        let res = unsafe { stream.seek(2, IBStream_::IStreamSeekMode_::kIBSeekSet as i32, &mut pos) };
        assert_eq!(res, kResultOk);
        assert_eq!(pos, 2);
        // SAFETY: stream is valid and pos is a writable i64.
        let res = unsafe { stream.tell(&mut pos) };
        assert_eq!(res, kResultOk);
        assert_eq!(pos, 2);

        let mut buf = [0u8; 2];
        let mut read = 0i32;
        // SAFETY: stream is valid and buf is writable for 2 bytes.
        let res = unsafe { stream.read(buf.as_mut_ptr() as *mut c_void, 2, &mut read) };
        assert_eq!(res, kResultOk);
        assert_eq!(read, 2);
        assert_eq!(buf, [3, 4]);
    }

    #[test]
    fn memory_stream_seek_end() {
        let (_wrapper, stream) = stream_ptr(vec![10, 20, 30]);
        let mut pos = 0i64;
        // SAFETY: stream is valid and pos is a writable i64.
        let res = unsafe {
            stream.seek(0, IBStream_::IStreamSeekMode_::kIBSeekEnd as i32, &mut pos)
        };
        assert_eq!(res, kResultOk);
        assert_eq!(pos, 3);
        // Reading past EOF reports zero bytes and must not rewind the stored position.
        // SAFETY: stream is valid and pos is a writable i64.
        let res = unsafe {
            stream.seek(10, IBStream_::IStreamSeekMode_::kIBSeekSet as i32, &mut pos)
        };
        assert_eq!(res, kResultOk);
        assert_eq!(pos, 10);
        let mut buf = [0u8; 2];
        let mut read = -1i32;
        // SAFETY: stream is valid and buf is writable for 2 bytes.
        let res = unsafe { stream.read(buf.as_mut_ptr() as *mut c_void, 2, &mut read) };
        assert_eq!(res, kResultOk);
        assert_eq!(read, 0);
        // SAFETY: stream is valid and pos is a writable i64.
        let res = unsafe { stream.tell(&mut pos) };
        assert_eq!(res, kResultOk);
        assert_eq!(pos, 10);
    }

    #[test]
    fn component_handler_forwards_perform_edit_to_callback() {
        let (handler, state) = ComponentHandler::new();
        let seen: Arc<std::sync::Mutex<Vec<(ParamID, ParamValue)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_by_callback = Arc::clone(&seen);
        let callback: ParameterEditCallback = Arc::new(move |id, value| {
            seen_by_callback
                .lock()
                .expect("seen lock")
                .push((id, value));
        });
        state.set_callback(Some(callback));

        let wrapper = ComWrapper::new(handler);
        let ptr = wrapper
            .to_com_ptr::<IComponentHandler>()
            .expect("IComponentHandler pointer");
        // SAFETY: ptr is a valid IComponentHandler for the duration of the test.
        unsafe {
            assert_eq!(ptr.beginEdit(17), kResultOk);
            assert_eq!(ptr.performEdit(17, 0.25), kResultOk);
            assert_eq!(ptr.performEdit(17, 0.75), kResultOk);
            assert_eq!(ptr.endEdit(17), kResultOk);
            // Invalid values are ignored, values outside 0..1 are clamped.
            assert_eq!(ptr.performEdit(17, f64::NAN), kResultOk);
            assert_eq!(ptr.performEdit(18, 1.5), kResultOk);
        }
        {
            let seen = seen.lock().expect("seen lock");
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[0], (17, 0.25));
            assert_eq!(seen[1], (17, 0.75));
            assert_eq!(seen[2], (18, 1.0));
        }

        state.set_callback(None);
        // SAFETY: ptr is still a valid IComponentHandler.
        assert_eq!(unsafe { ptr.performEdit(19, 0.5) }, kResultOk);
        assert_eq!(seen.lock().expect("seen lock").len(), 3);
    }

    #[test]
    fn restart_component_flags_are_classified() {
        let (handler, state) = ComponentHandler::new();
        let latency = state.latency_change_flag();
        let restart = state.restart_request_flag();
        let refresh = state.parameter_refresh_flag();
        let wrapper = ComWrapper::new(handler);
        let ptr = wrapper
            .to_com_ptr::<IComponentHandler>()
            .expect("IComponentHandler pointer");
        // SAFETY: ptr is a valid IComponentHandler for the duration of the test.
        unsafe {
            assert_eq!(ptr.restartComponent(RestartFlags_::kParamValuesChanged), kResultOk);
            assert!(!latency.load(Ordering::Acquire));
            assert!(!restart.load(Ordering::Acquire));
            assert!(refresh.load(Ordering::Acquire));
            assert!(refresh.swap(false, Ordering::AcqRel));

            assert_eq!(ptr.restartComponent(RestartFlags_::kIoChanged), kResultOk);
            assert!(restart.load(Ordering::Acquire));
            assert!(!latency.load(Ordering::Acquire));
            assert!(!refresh.load(Ordering::Acquire));
            assert!(restart.swap(false, Ordering::AcqRel));

            assert_eq!(ptr.restartComponent(RestartFlags_::kLatencyChanged), kResultOk);
            assert!(latency.load(Ordering::Acquire));
            assert!(!restart.load(Ordering::Acquire));
            assert!(latency.swap(false, Ordering::AcqRel));
            assert!(!latency.load(Ordering::Acquire));
        }
    }

    #[test]
    fn parameter_changes_expose_queues_and_points() {
        let wrapper = ComWrapper::new(HostParameterChanges::new(4).expect("changes"));
        let changes = wrapper
            .to_com_ptr::<IParameterChanges>()
            .expect("IParameterChanges pointer");
        wrapper.reset();
        assert!(wrapper.push(10, 0.25, 0, 256));
        assert!(wrapper.push(20, 0.75, 12, 256));
        // Second point for parameter 10, offset clamped to the block length.
        assert!(wrapper.push(10, 0.5, 1000, 256));
        assert!(!wrapper.push(30, f64::NAN, 0, 256));

        // SAFETY: changes is a valid COM pointer for the duration of the test.
        unsafe {
            assert_eq!(changes.getParameterCount(), 2);
            let first = changes.getParameterData(0);
            let second = changes.getParameterData(1);
            assert!(!first.is_null() && !second.is_null());
            assert!(changes.getParameterData(2).is_null());
            assert!(changes.getParameterData(-1).is_null());

            // SAFETY: pointers returned by getParameterData are valid borrowed interface
            // pointers owned by `wrapper`.
            let first = ComRef::<IParamValueQueue>::from_raw(first).expect("first queue");
            // SAFETY: same as above.
            let second = ComRef::<IParamValueQueue>::from_raw(second).expect("second queue");
            assert_eq!(first.getParameterId(), 10);
            assert_eq!(first.getPointCount(), 2);
            assert_eq!(second.getParameterId(), 20);
            assert_eq!(second.getPointCount(), 1);

            let mut offset = -1i32;
            let mut value = -1.0f64;
            assert_eq!(first.getPoint(0, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (0, 0.25));
            assert_eq!(first.getPoint(1, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (255, 0.5));
            assert_eq!(second.getPoint(0, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (12, 0.75));
            assert_ne!(first.getPoint(2, &mut offset, &mut value), kResultOk);
        }

        // Resetting starts a new block and reuses the preallocated queues.
        wrapper.reset();
        // SAFETY: changes is valid.
        assert_eq!(unsafe { changes.getParameterCount() }, 0);
        assert!(wrapper.push(20, 0.1, 0, 64));
        // SAFETY: changes is valid; queue 0 was reset and now holds parameter 20.
        unsafe {
            let queue = ComRef::<IParamValueQueue>::from_raw(changes.getParameterData(0))
                .expect("queue");
            assert_eq!(queue.getParameterId(), 20);
            assert_eq!(queue.getPointCount(), 1);
        }
    }

    #[test]
    fn parameter_changes_insert_points_in_ascending_offset_order() {
        let wrapper = ComWrapper::new(HostParameterChanges::new(2).expect("changes"));
        let changes = wrapper
            .to_com_ptr::<IParameterChanges>()
            .expect("IParameterChanges pointer");
        wrapper.reset();
        assert!(wrapper.push(10, 0.2, 100, 256));
        assert!(wrapper.push(10, 0.3, 5, 256));
        assert!(wrapper.push(10, 0.4, 100, 256));
        // SAFETY: changes is valid for the duration of the test.
        unsafe {
            assert_eq!(changes.getParameterCount(), 1);
            let queue = ComRef::<IParamValueQueue>::from_raw(changes.getParameterData(0))
                .expect("queue");
            assert_eq!(queue.getPointCount(), 3);
            let mut offset = -1i32;
            let mut value = -1.0f64;
            assert_eq!(queue.getPoint(0, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (5, 0.3));
            assert_eq!(queue.getPoint(1, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (100, 0.2));
            assert_eq!(queue.getPoint(2, &mut offset, &mut value), kResultOk);
            assert_eq!((offset, value), (100, 0.4));
        }
    }
}
