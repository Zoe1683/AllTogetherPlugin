//! Floating native editor windows for hosted plugins (Win32) and window capture.
//!
//! In the host plugin, windows are created and serviced on the registered editor host thread
//! (the loader thread that owns the plugin instances) via [`install_editor_host_thread`] and
//! [`service_editor_host_thread`], so `createView`/`attached`/painting/message pumping all run
//! on that single thread. Without an installed host thread (host-core tests/tools), each window
//! falls back to its own dedicated UI thread with its own message loop. The host UI thread only
//! drives windows through [`HostedWindow`] (post `WM_CLOSE`, read the `HWND`, BitBlt capture),
//! and the native view is always attached, resized and detached on the window's owner thread.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::zeroed;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::i18n::tr;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGBQUAD,
    SRCCOPY,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetMessageW, GetParent, GetSystemMetrics, GetWindowLongPtrW, HWND_TOPMOST,
    IsIconic, IsWindow, IsWindowVisible, LoadCursorW, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, WindowFromPoint, CREATESTRUCTW, CS_HREDRAW, CS_OWNDC, CS_VREDRAW,
    GWLP_USERDATA, HMENU, IDC_ARROW, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_CREATE,
    WM_NCDESTROY, WM_QUIT, WM_SIZE, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_EX_TOPMOST,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

/// Window class and style shared by every hosted editor window (also used by `resizeView`).
const CLASS_NAME: PCWSTR = windows::core::w!("AllTogetherPluginHostedEditor");
const WINDOW_STYLE: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE = WS_OVERLAPPEDWINDOW;
/// Top-level frame class created on the DAW UI thread in front of the plugin view child window.
const FRAME_CLASS_NAME: PCWSTR = windows::core::w!("AllTogetherPluginHostedFrame");
/// Frame messages (private to this module; both windows run in the same process).
const WM_FRAME_CLIENT_SIZE: u32 = 0x8001;
const WM_FRAME_RESIZE_CLIENT: u32 = 0x8002;
const WM_FRAME_SHOW: u32 = 0x8003;
const WM_FRAME_USER_CLOSE: u32 = 0x8004;
const WM_FRAME_USER_DESTROY: u32 = 0x8005;
/// Asynchronous resize request for a hosted window, processed on its owner thread. Used by
/// plugin callbacks (`IPlugFrame::resizeView`, `clap_host_gui.request_resize`) so they never
/// synchronously dispatch `WM_SIZE`/`on_resize` while the plugin call stack holds its own locks.
const WM_HOST_RESIZE_CLIENT: u32 = 0x8006;

/// Top-level host window (the DAW's main window) that owns every hosted editor window.
///
/// Owned windows stay associated with the DAW: activating a hosted editor does not make the DAW
/// consider its application inactive. Without an owner, DAWs such as REAPER close the audio device
/// when the transport is stopped and a hosted editor has focus (with "Close audio device when
/// stopped and application is inactive" enabled), which also silences the hosted plugin's internal
/// virtual keyboard. The value is checked with `IsWindow` before use; a stale handle after the DAW
/// closes falls back to an unowned window.
static HOST_EDITOR_OWNER: AtomicIsize = AtomicIsize::new(0);

/// Registers the DAW window that should own subsequently created hosted editor windows.
///
/// Called from the host plugin's editor thread when the DAW provides the plugin's parent window
/// (never from the audio thread). Pass `0` to clear. Existing windows keep their current owner.
pub fn set_host_editor_owner_window(hwnd: isize) {
    HOST_EDITOR_OWNER.store(hwnd, Ordering::Release);
}

type EditorHostTask = Box<dyn FnOnce() + Send>;

/// Queue of tasks that must run on the thread that owns the plugin instances (the loader thread
/// in the host plugin). The same thread also pumps Win32 messages for hosted editor windows.
pub(crate) struct EditorHostQueue {
    tasks: Mutex<VecDeque<EditorHostTask>>,
    owner_thread: u32,
}

impl EditorHostQueue {
    pub(crate) fn new() -> Self {
        // SAFETY: GetCurrentThreadId only reads the calling thread id.
        let owner_thread = unsafe { GetCurrentThreadId() };
        Self {
            tasks: Mutex::new(VecDeque::new()),
            owner_thread,
        }
    }

    /// Whether the calling thread is the thread that services this queue.
    pub(crate) fn is_owner_thread(&self) -> bool {
        // SAFETY: GetCurrentThreadId only reads the calling thread id.
        unsafe { GetCurrentThreadId() == self.owner_thread }
    }

    pub(crate) fn push(&self, task: EditorHostTask) {
        // A poisoned mutex only means a previous UI task panicked; the queue is still usable and
        // this never runs on the audio thread.
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.push_back(task);
    }

    fn drain(&self) -> Vec<EditorHostTask> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.drain(..).collect()
    }
}

thread_local! {
    static EDITOR_HOST_QUEUE: RefCell<Option<Arc<EditorHostQueue>>> = const { RefCell::new(None) };
    static EDITOR_HOST_OLE_INITIALIZED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn current_editor_host_queue() -> Option<Arc<EditorHostQueue>> {
    EDITOR_HOST_QUEUE.with(|slot| slot.borrow().clone())
}

/// Registers the calling thread as the plugin/editor host thread: initializes OLE for native
/// plugin UIs and installs a task queue polled by [`service_editor_host_thread`]. Call this once
/// on the thread that loads the hosted plugins (never on the audio thread).
pub fn install_editor_host_thread() {
    let queue = Arc::new(EditorHostQueue::new());
    EDITOR_HOST_QUEUE.with(|slot| {
        *slot.borrow_mut() = Some(queue);
    });
    EDITOR_HOST_OLE_INITIALIZED.with(|initialized| {
        if !initialized.get() {
            // SAFETY: OleInitialize accepts a null reserved pointer and initializes OLE in STA
            // mode on the calling (host GUI) thread; balanced by uninstall_editor_host_thread.
            let ok = unsafe { OleInitialize(ptr::null()) }.is_ok();
            initialized.set(ok);
        }
    });
}

/// Services the host thread: runs queued editor open/close tasks and dispatches pending Win32
/// messages for hosted editor windows. Call regularly from the thread that called
/// [`install_editor_host_thread`] (never from the audio thread).
pub fn service_editor_host_thread() {
    let tasks = current_editor_host_queue()
        .map(|queue| queue.drain())
        .unwrap_or_default();
    for task in tasks {
        // A panicking plugin/editor task must not break the loader loop or drop the remaining
        // queued editor tasks.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    }
    pump_thread_messages();
}

/// Clears the host thread registration and uninitializes OLE. Call before the host thread exits.
pub fn uninstall_editor_host_thread() {
    EDITOR_HOST_QUEUE.with(|slot| {
        slot.borrow_mut().take();
    });
    EDITOR_HOST_OLE_INITIALIZED.with(|initialized| {
        if initialized.replace(false) {
            // SAFETY: balanced with the successful OleInitialize call in install.
            unsafe {
                OleUninitialize();
            }
        }
    });
}

/// Queue of tasks run on the DAW/host UI thread (creating top-level frame windows). It is
/// serviced by [`service_editor_ui_thread`], called from the host plugin's egui update callback.
static EDITOR_UI_QUEUE: OnceLock<EditorHostQueue> = OnceLock::new();
/// Registered DAW UI threads with their registration count (a host may create plugin editors
/// from more than one UI thread; keeping only one global id would lose the other threads when
/// the stored one closes).
static EDITOR_UI_THREADS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

fn editor_ui_threads() -> MutexGuard<'static, Vec<(u32, u32)>> {
    EDITOR_UI_THREADS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_registered_ui_thread(tid: u32) -> bool {
    editor_ui_threads().iter().any(|(id, _)| *id == tid)
}

fn any_editor_ui_thread() -> bool {
    !editor_ui_threads().is_empty()
}

/// Registers the calling thread as a DAW UI thread (from the host plugin's editor `spawn`
/// callback). Hosted editor frames are created on that thread so foreground activation keeps the
/// DAW's own UI thread active (REAPER closes its audio device when another thread owns the
/// foreground window while stopped and "application is inactive" is enabled).
pub fn install_editor_ui_thread() {
    // SAFETY: GetCurrentThreadId has no precondition.
    let tid = unsafe { GetCurrentThreadId() };
    let mut threads = editor_ui_threads();
    match threads.iter_mut().find(|(id, _)| *id == tid) {
        Some((_, count)) => *count += 1,
        None => threads.push((tid, 1)),
    }
}

/// Unregisters one DAW UI thread registration. When the last host editor is closed, queued frame
/// creation stops.
pub fn uninstall_editor_ui_thread() {
    // SAFETY: GetCurrentThreadId has no precondition.
    let tid = unsafe { GetCurrentThreadId() };
    let mut threads = editor_ui_threads();
    if let Some(position) = threads.iter().position(|(id, _)| *id == tid) {
        threads[position].1 -= 1;
        if threads[position].1 == 0 {
            threads.remove(position);
        }
    }
}

/// Whether the calling thread is a registered DAW UI thread. Used to decide when a hosted
/// plugin view may be created synchronously on the calling thread (only in a DAW, where this
/// thread pumps messages for every window); the standalone wrapper filters its message loop to
/// the main window, so its hosted editors must stay on the loader host thread.
pub(crate) fn is_editor_ui_thread() -> bool {
    // SAFETY: GetCurrentThreadId has no precondition.
    let tid = unsafe { GetCurrentThreadId() };
    is_registered_ui_thread(tid)
}

/// Runs queued frame creation/destruction tasks on the DAW UI thread. Call once per host UI frame
/// (never from the audio thread); returns immediately on other threads.
pub fn service_editor_ui_thread() {
    // SAFETY: GetCurrentThreadId has no precondition.
    let tid = unsafe { GetCurrentThreadId() };
    if !is_registered_ui_thread(tid) {
        return;
    }
    let tasks = EDITOR_UI_QUEUE
        .get_or_init(EditorHostQueue::new)
        .drain();
    for task in tasks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    }
}

fn enqueue_ui_task(task: EditorHostTask) -> bool {
    if !any_editor_ui_thread() {
        return false;
    }
    EDITOR_UI_QUEUE
        .get_or_init(EditorHostQueue::new)
        .push(task);
    true
}

/// Dispatches every currently pending Win32 message for the calling thread (non-blocking).
fn pump_thread_messages() {
    let mut msg: MSG = unsafe { zeroed() };
    loop {
        // SAFETY: `msg` is writable; a null HWND retrieves messages for every window of this
        // thread.
        let has_message = unsafe { PeekMessageW(&mut msg, HWND(0), 0, 0, PM_REMOVE) }.as_bool();
        if !has_message {
            break;
        }
        if msg.message == WM_QUIT {
            // A plugin must not terminate the host thread's loop; ignore stray WM_QUIT messages.
            continue;
        }
        // SAFETY: `msg` was filled by PeekMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Dispatches pending messages for a single window owned by the calling thread (used by the DAW
/// UI thread while it waits for the editor thread to destroy a hosted view child window).
fn pump_window_messages(window: HWND) {
    let mut msg: MSG = unsafe { zeroed() };
    loop {
        // SAFETY: `msg` is writable and `window` is a live window of this thread.
        let has_message = unsafe { PeekMessageW(&mut msg, window, 0, 0, PM_REMOVE) }.as_bool();
        if !has_message {
            break;
        }
        if msg.message == WM_QUIT {
            continue;
        }
        // SAFETY: `msg` was filled by PeekMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Callback run on the editor thread to create the native view attached to the window.
pub(crate) type AttachView = Box<
    dyn FnOnce(isize) -> std::result::Result<Box<dyn WindowView>, String> + Send,
>;

/// Native view attached to a [`HostedWindow`].
///
/// All methods are invoked on the window's own UI thread (inside its message loop), never on the
/// audio thread.
pub(crate) trait WindowView: Send {
    /// The client area changed to `width` x `height` pixels.
    fn on_resize(&mut self, width: i32, height: i32);
    /// Detaches the view from the window and releases it.
    fn detach(self: Box<Self>);
}

/// A floating Win32 window hosting a plugin view.
///
/// In normal plugin hosting the window lives on the plugin/editor host thread (the thread that
/// also owns the plugin instances and pumps messages via [`service_editor_host_thread`]). This
/// matches real VST3/CLAP hosts and is required by toolkits such as Qt (AIR Mini Grand). When no
/// host thread is installed (host-core tests and standalone tools), [`HostedWindow::spawn`]
/// falls back to a dedicated UI thread with its own message loop.
pub(crate) struct HostedWindow {
    /// Raw `HWND` (`0` when closed), shared with the backend's `IPlugFrame` so it can resize.
    hwnd: Arc<AtomicIsize>,
    open: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    closed: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    /// Owning thread id when the window lives on an external host GUI thread.
    host_thread: Option<u32>,
    /// Top-level frame HWND created on the DAW UI thread (`0` for legacy top-level windows).
    frame_hwnd: Arc<AtomicIsize>,
    /// Set by `close()` before the window HWND may be published (dedicated-thread spawn), so
    /// the thread destroys the window as soon as it exists instead of entering its message loop.
    close_requested: Arc<AtomicBool>,
}

/// Per-window state stored in `GWLP_USERDATA` and freed in `WM_NCDESTROY`.
struct WindowContext {
    view: Option<Box<dyn WindowView>>,
    hwnd_slot: Arc<AtomicIsize>,
    open_flag: Arc<AtomicBool>,
    closed: Arc<(Mutex<bool>, Condvar)>,
    post_quit_on_destroy: bool,
    /// Top-level DAW-thread frame wrapping this child window (`0` for legacy top-level windows).
    frame_hwnd: isize,
    /// Shared child HWND slot read by the frame's window procedure (frame thread).
    frame_child: Option<Arc<AtomicIsize>>,
}

/// State shared with a top-level frame window created on the DAW UI thread.
struct FrameContext {
    child: Arc<AtomicIsize>,
    /// Shared frame HWND slot cleared when the frame is destroyed, so a waiter never pumps or
    /// posts to a stale/reused HWND.
    frame_hwnd_slot: Arc<AtomicIsize>,
}

impl HostedWindow {
    /// Spawns a dedicated editor thread with its own message loop (fallback for tests and tools
    /// without an installed editor host thread).
    pub(crate) fn spawn(
        title: String,
        width: i32,
        height: i32,
        hwnd: Arc<AtomicIsize>,
        attach: AttachView,
    ) -> Result<Self, String> {
        let open = Arc::new(AtomicBool::new(false));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new((Mutex::new(false), Condvar::new()));
        let frame_hwnd = Arc::new(AtomicIsize::new(0));
        let close_requested = Arc::new(AtomicBool::new(false));
        let thread_hwnd = Arc::clone(&hwnd);
        let thread_open = Arc::clone(&open);
        let thread_error = Arc::clone(&error);
        let thread_closed = Arc::clone(&closed);
        let thread_frame = Arc::clone(&frame_hwnd);
        let thread_close_requested = Arc::clone(&close_requested);
        let thread = std::thread::Builder::new()
            .name("together-hosted-editor".to_string())
            .spawn(move || {
                run_dedicated_window(
                    title,
                    width,
                    height,
                    attach,
                    thread_hwnd,
                    thread_open,
                    thread_closed,
                    thread_error,
                    thread_frame,
                    thread_close_requested,
                );
            })
            .map_err(|err| {
                crate::tr_fmt!(
                    "Could not start the editor thread: {err}",
                    "Impossible de créer le thread de l'interface : {err}"
                )
            })?;
        Ok(Self {
            hwnd,
            open,
            error,
            closed,
            thread: Some(thread),
            host_thread: None,
            frame_hwnd,
            close_requested,
        })
    }

    /// Creates the window, attaches the view and shows it on the **calling thread**, which must
    /// be the registered editor host thread ([`install_editor_host_thread`]). Its messages are
    /// dispatched by [`service_editor_host_thread`] on that same thread.
    pub(crate) fn create_on_host_thread(
        title: String,
        width: i32,
        height: i32,
        hwnd: Arc<AtomicIsize>,
        attach: AttachView,
    ) -> Result<Self, String> {
        let open = Arc::new(AtomicBool::new(false));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new((Mutex::new(false), Condvar::new()));
        let frame_hwnd = Arc::new(AtomicIsize::new(0));
        create_hosted_window(
            title,
            width,
            height,
            attach,
            Arc::clone(&hwnd),
            Arc::clone(&open),
            Arc::clone(&closed),
            false,
            Arc::clone(&frame_hwnd),
        )?;
        // SAFETY: GetCurrentThreadId has no precondition.
        let thread_id = unsafe { GetCurrentThreadId() };
        Ok(Self {
            hwnd,
            open,
            error,
            closed,
            thread: None,
            host_thread: Some(thread_id),
            frame_hwnd,
            close_requested: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the window is created, shown and attached.
    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Asks the window to close without waiting for its owner thread.
    pub(crate) fn close(&self) {
        // Covers a close requested before a dedicated editor thread published its HWND.
        self.close_requested.store(true, Ordering::Release);
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `raw` was published by the window's owner thread for its live top-level
            // window. PostMessageW is safe even if the window was destroyed concurrently.
            unsafe {
                let _ = PostMessageW(HWND(raw), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Waits until the window is destroyed (view detached and released, `HWND` cleared).
    pub(crate) fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
            return;
        }
        let Some(owner_thread) = self.host_thread else {
            return;
        };
        // SAFETY: GetCurrentThreadId has no precondition.
        let current_thread = unsafe { GetCurrentThreadId() };
        loop {
            {
                let (lock, _) = &*self.closed;
                let done = lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *done {
                    break;
                }
            }
            if current_thread == owner_thread {
                // Called on the host GUI thread itself: keep dispatching messages so the posted
                // WM_CLOSE can be processed (detach view + DestroyWindow).
                pump_thread_messages();
                std::thread::sleep(Duration::from_millis(2));
            } else {
                // When called from the DAW UI thread (editor teardown), the editor thread may
                // send parent notifications to the frame window while destroying the child view:
                // dispatch that frame's pending messages so it cannot deadlock against this wait.
                let frame_raw = self.frame_hwnd.load(Ordering::Acquire);
                if frame_raw != 0 && is_registered_ui_thread(current_thread) {
                    pump_window_messages(HWND(frame_raw));
                }
                let (lock, cvar) = &*self.closed;
                let done = lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = cvar.wait_timeout(done, Duration::from_millis(10));
            }
        }
    }

    /// Returns and clears the last asynchronous window creation/attachment error.
    pub(crate) fn take_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Renders the window's client area to a PNG file at `path`.
    pub(crate) fn capture(&self, path: &Path) -> Result<(), String> {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw == 0 || !self.is_open() {
            return Err(tr(
                "the hosted plugin editor is not open",
                "l'interface du plugin hébergé n'est pas ouverte",
            )
            .into());
        }
        capture_window(raw, path)
    }
}

impl Drop for HostedWindow {
    fn drop(&mut self) {
        self.close();
        self.join();
    }
}

/// Requests an asynchronous resize of the hosted window client area to `width` x `height`.
///
/// Safe to call from a plugin callback on any thread (and from the window's own owner thread):
/// the resize runs later on the window's owner thread via [`WM_HOST_RESIZE_CLIENT`], so no
/// synchronous `WM_SIZE`/`on_resize` re-enters the plugin while its call stack holds locks.
pub(crate) fn request_window_resize(hwnd_raw: isize, width: i32, height: i32) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    let width = width.clamp(1, 16384);
    let height = height.clamp(1, 16384);
    // SAFETY: PostMessageW is thread-safe and only fails for a destroyed/invalid window.
    unsafe {
        PostMessageW(
            HWND(hwnd_raw),
            WM_HOST_RESIZE_CLIENT,
            WPARAM(width as usize),
            LPARAM(height as isize),
        )
    }
    .as_bool()
}

/// Applies a client-area resize on the window's owner thread. In frame mode the child view window
/// is resized and the DAW-thread frame is asked to wrap it; otherwise the top-level window's
/// outer rect is adjusted so its client area matches.
unsafe fn apply_window_client_resize(hwnd: HWND, frame_hwnd: isize, width: i32, height: i32) {
    let width = width.clamp(1, 16384);
    let height = height.clamp(1, 16384);
    let mut client = RECT::default();
    // SAFETY: `hwnd` is a live window on the calling (owner) thread.
    let same_size = unsafe { GetClientRect(hwnd, &mut client) }.as_bool()
        && client.right - client.left == width
        && client.bottom - client.top == height;
    if frame_hwnd != 0 {
        if !same_size {
            // SAFETY: `hwnd` is a live child window on this thread.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    HWND(0),
                    0,
                    0,
                    width,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        // SAFETY: `frame_hwnd` is the live owner frame window; PostMessageW is thread-safe.
        unsafe {
            let _ = PostMessageW(
                HWND(frame_hwnd),
                WM_FRAME_RESIZE_CLIENT,
                WPARAM(width as usize),
                LPARAM(height as isize),
            );
        }
    } else if !same_size {
        let mut outer = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        // SAFETY: `outer` is a valid RECT and the style matches the one used at creation.
        unsafe {
            let _ = AdjustWindowRectEx(&mut outer, WINDOW_STYLE, false, WS_EX_TOPMOST);
            let outer_width = (outer.right - outer.left).max(1);
            let outer_height = (outer.bottom - outer.top).max(1);
            let _ = SetWindowPos(
                hwnd,
                HWND(0),
                0,
                0,
                outer_width,
                outer_height,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// Resizes the floating window so that its client area is `width` x `height` pixels immediately
/// on the calling thread. Used while attaching a view (before the view is stored, so the
/// synchronous `WM_SIZE` cannot call back into the plugin) and by tests.
pub(crate) fn resize_window_client(hwnd_raw: isize, width: i32, height: i32) -> bool {
    let width = width.clamp(1, 16384);
    let height = height.clamp(1, 16384);
    // Avoid a redundant synchronous WM_SIZE (and potential onSize/resizeView recursion) when the
    // client area already has the requested size.
    let mut client = RECT::default();
    // SAFETY: `hwnd_raw` is a live window handle and `client` is writable.
    let same_size = unsafe { GetClientRect(HWND(hwnd_raw), &mut client) }.as_bool()
        && client.right - client.left == width
        && client.bottom - client.top == height;
    // SAFETY: GWLP_USERDATA is either 0 or the WindowContext pointer installed in WM_CREATE; we
    // only read the frame handle while the window is live on this thread.
    let context_ptr =
        unsafe { GetWindowLongPtrW(HWND(hwnd_raw), GWLP_USERDATA) } as *const WindowContext;
    if !context_ptr.is_null() {
        // SAFETY: the window belongs to the calling editor thread.
        let frame_hwnd = unsafe { (*context_ptr).frame_hwnd };
        if frame_hwnd != 0 {
            // Child view window: resize it directly on this thread (so the plugin sees the new
            // client size immediately) and ask the DAW-thread frame to wrap it with its title bar.
            if !same_size {
                // SAFETY: `hwnd_raw` is a live child window on this thread.
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd_raw),
                        HWND(0),
                        0,
                        0,
                        width,
                        height,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            // SAFETY: `frame_hwnd` is the live owner frame window; PostMessageW is thread-safe.
            unsafe {
                let _ = PostMessageW(
                    HWND(frame_hwnd),
                    WM_FRAME_RESIZE_CLIENT,
                    WPARAM(width as usize),
                    LPARAM(height as isize),
                );
            }
            return true;
        }
    }
    if same_size {
        return true;
    }
    let mut outer = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: `outer` is a valid RECT and the style matches the one used at creation.
    unsafe {
        let _ = AdjustWindowRectEx(&mut outer, WINDOW_STYLE, false, WS_EX_TOPMOST);
        let width = (outer.right - outer.left).max(1);
        let height = (outer.bottom - outer.top).max(1);
        SetWindowPos(
            HWND(hwnd_raw),
            HWND(0),
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .as_bool()
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        // SAFETY: WM_CREATE's lparam points to the CREATESTRUCTW built by CreateWindowExW and
        // its lpCreateParams field holds the Box<WindowContext> raw pointer passed below.
        unsafe {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            let context = create.lpCreateParams as isize;
            if context != 0 {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, context);
            }
        }
        return LRESULT(0);
    }

    // SAFETY: GWLP_USERDATA holds either 0 or the context pointer installed in WM_CREATE; the
    // box is owned by the window's thread and freed in WM_NCDESTROY.
    let context_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowContext;
    if !context_ptr.is_null() {
        // SAFETY: only the window's owner thread accesses the context, one message at a time.
        let context = unsafe { &mut *context_ptr };
        match msg {
            WM_SIZE => {
                let width = (lparam.0 & 0xffff) as i32;
                let height = ((lparam.0 >> 16) & 0xffff) as i32;
                // Minimized/hidden windows report 0x0; do not collapse the plugin view to 1x1,
                // keep its last valid size until the window is restored.
                if width > 0 && height > 0 {
                    if let Some(view) = context.view.as_mut() {
                        view.on_resize(width, height);
                    }
                }
                return LRESULT(0);
            }
            WM_FRAME_CLIENT_SIZE => {
                // Frame resized on the DAW UI thread: resize this child on the editor thread so
                // the synchronous WM_SIZE below reports the new size to the plugin view.
                let width = (lparam.0 & 0xffff) as i32;
                let height = ((lparam.0 >> 16) & 0xffff) as i32;
                if width <= 0 || height <= 0 {
                    // Minimized frame: keep the child's previous size.
                    return LRESULT(0);
                }
                let mut client = RECT::default();
                // SAFETY: `hwnd` is live and `client` is writable.
                let same = unsafe { GetClientRect(hwnd, &mut client) }.as_bool()
                    && client.right - client.left == width
                    && client.bottom - client.top == height;
                if !same {
                    // SAFETY: `hwnd` is a live child window on its owner thread.
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            HWND(0),
                            0,
                            0,
                            width.max(1),
                            height.max(1),
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                return LRESULT(0);
            }
            WM_HOST_RESIZE_CLIENT => {
                let width = wparam.0.clamp(1, 16384) as i32;
                let height = lparam.0.clamp(1, 16384) as i32;
                // SAFETY: `hwnd` is live and owned by this thread; `context` is valid here.
                unsafe {
                    apply_window_client_resize(hwnd, context.frame_hwnd, width, height);
                }
                return LRESULT(0);
            }
            WM_CLOSE | WM_FRAME_USER_CLOSE => {
                if let Some(view) = context.view.take() {
                    view.detach();
                }
                // SAFETY: `hwnd` is the live window receiving this message on its owner thread.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                if let Some(view) = context.view.take() {
                    view.detach();
                }
                let hwnd_slot = Arc::clone(&context.hwnd_slot);
                let open_flag = Arc::clone(&context.open_flag);
                let closed = Arc::clone(&context.closed);
                let post_quit = context.post_quit_on_destroy;
                let frame_hwnd = context.frame_hwnd;
                let frame_child = context.frame_child.clone();
                // SAFETY: clears the slot before the context allocation is freed just below.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                // SAFETY: context was allocated with Box::into_raw in create_hosted_window and
                // is freed exactly once here on the window's owner thread.
                let _ = unsafe { Box::from_raw(context_ptr) };
                hwnd_slot.store(0, Ordering::Release);
                open_flag.store(false, Ordering::Release);
                if let Some(slot) = frame_child {
                    slot.store(0, Ordering::Release);
                }
                if frame_hwnd != 0 {
                    // SAFETY: PostMessageW is thread-safe; the frame lives on the DAW UI thread
                    // and destroys itself when it receives this message.
                    unsafe {
                        let _ = PostMessageW(
                            HWND(frame_hwnd),
                            WM_FRAME_USER_DESTROY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                {
                    let (lock, cvar) = &*closed;
                    let mut done = lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *done = true;
                    cvar.notify_all();
                }
                if post_quit {
                    // SAFETY: PostQuitMessage only posts WM_QUIT to the calling thread's queue.
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: default handling of a valid window message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Window procedure for the top-level frame window created on the DAW UI thread.
unsafe extern "system" fn frame_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        // SAFETY: WM_CREATE's lparam points to the CREATESTRUCTW built by CreateWindowExW and
        // its lpCreateParams field holds the Box<FrameContext> raw pointer passed below.
        unsafe {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            let context = create.lpCreateParams as isize;
            if context != 0 {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, context);
            }
        }
        return LRESULT(0);
    }

    // SAFETY: GWLP_USERDATA holds either 0 or the context pointer installed in WM_CREATE; the
    // box is owned by the DAW UI thread and freed in WM_NCDESTROY.
    let context_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut FrameContext;
    if !context_ptr.is_null() {
        // SAFETY: only the DAW UI thread accesses the context, one message at a time; `child` is
        // atomic because the editor thread updates it.
        let context = unsafe { &*context_ptr };
        match msg {
            WM_SIZE => {
                let child = context.child.load(Ordering::Acquire);
                if child != 0 {
                    // SAFETY: PostMessageW is thread-safe; only forwards the new client size.
                    unsafe {
                        let _ = PostMessageW(
                            HWND(child),
                            WM_FRAME_CLIENT_SIZE,
                            wparam,
                            lparam,
                        );
                    }
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                let child = context.child.load(Ordering::Acquire);
                if child != 0 {
                    // Let the editor thread detach the native view and destroy the child first;
                    // the child posts WM_FRAME_USER_DESTROY back when it is gone.
                    // SAFETY: PostMessageW is thread-safe.
                    unsafe {
                        let _ = PostMessageW(
                            HWND(child),
                            WM_FRAME_USER_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(0);
                }
                // SAFETY: no child view is left; destroy the frame on its owner thread.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_FRAME_USER_DESTROY => {
                // SAFETY: the editor thread finished detaching/destroying the child view.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_FRAME_RESIZE_CLIENT => {
                let width = wparam.0.clamp(1, 16384) as i32;
                let height = lparam.0.clamp(1, 16384) as i32;
                let mut outer = RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                };
                // SAFETY: `outer` is a valid RECT and the frame uses WS_OVERLAPPEDWINDOW with
                // the topmost extended style.
                unsafe {
                    let _ = AdjustWindowRectEx(&mut outer, WINDOW_STYLE, false, WS_EX_TOPMOST);
                    let outer_width = (outer.right - outer.left).max(1);
                    let outer_height = (outer.bottom - outer.top).max(1);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND(0),
                        0,
                        0,
                        outer_width,
                        outer_height,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                return LRESULT(0);
            }
            WM_FRAME_SHOW => {
                // SAFETY: `hwnd` is the live frame window on the DAW UI thread.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                context.frame_hwnd_slot.store(0, Ordering::Release);
                // SAFETY: clears the slot before the context allocation is freed just below.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                // SAFETY: context was allocated with Box::into_raw in request_frame_window and
                // is freed exactly once here on the DAW UI thread.
                let _ = unsafe { Box::from_raw(context_ptr) };
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: default handling of a valid window message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Returns the `HINSTANCE` of the module containing this code (the host plugin DLL), not the
/// DAW executable. Using it for window classes lets the VST3 and CLAP copies of the plugin
/// coexist in the same process while each registers its own `WNDCLASSW`.
fn module_hinstance() -> Result<HINSTANCE, String> {
    let mut module = HINSTANCE(0);
    // SAFETY: `wnd_proc` is a function in this module; FROM_ADDRESS resolves its module with an
    // unchanged reference count and only writes the module handle into `module`.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(wnd_proc as *const () as *const u16),
            &mut module,
        )
    };
    if ok.as_bool() && module.0 != 0 {
        Ok(module)
    } else {
        Err(tr(
            "GetModuleHandleExW failed",
            "GetModuleHandleExW a échoué",
        )
        .to_string())
    }
}

fn register_class() -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let hinstance = module_hinstance()?;
            // SAFETY: loading a standard system cursor has no precondition.
            let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
            let class = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: Default::default(),
                hCursor: cursor,
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: CLASS_NAME,
            };
            // SAFETY: `class` is a valid WNDCLASSW for the duration of the call and references
            // static strings / function pointers that live for the whole process.
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                return Err(tr("RegisterClassW failed", "RegisterClassW a échoué").into());
            }
            Ok(())
        })
        .clone()
}

fn register_frame_class() -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let hinstance = module_hinstance()?;
            // SAFETY: loading a standard system cursor has no precondition.
            let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
            let class = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(frame_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: Default::default(),
                hCursor: cursor,
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: FRAME_CLASS_NAME,
            };
            // SAFETY: `class` is a valid WNDCLASSW for the duration of the call and references
            // static strings / function pointers that live for the whole process.
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                return Err(tr("RegisterClassW failed", "RegisterClassW failed").into());
            }
            Ok(())
        })
        .clone()
}

/// Creates the top-level frame window on the DAW UI thread (hidden until the child view is
/// attached). Returns the frame HWND; the caller then creates the child window with this frame
/// as parent on the editor thread.
fn create_frame_window(
    title: String,
    width: i32,
    height: i32,
    owner: isize,
    child: Arc<AtomicIsize>,
    frame_hwnd_slot: Arc<AtomicIsize>,
) -> Result<isize, String> {
    register_frame_class()?;
    let hinstance = module_hinstance()?;
    let width = width.clamp(1, 16384);
    let height = height.clamp(1, 16384);
    let mut outer = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: `outer` is a valid RECT.
    unsafe {
        let _ = AdjustWindowRectEx(&mut outer, WINDOW_STYLE, false, WS_EX_TOPMOST);
    }
    let outer_width = (outer.right - outer.left).max(1);
    let outer_height = (outer.bottom - outer.top).max(1);
    // SAFETY: GetSystemMetrics has no precondition.
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let x = ((screen_width - outer_width) / 2).max(0);
    let y = ((screen_height - outer_height) / 2).max(0);
    let context = Box::new(FrameContext {
        child,
        frame_hwnd_slot,
    });
    let context_ptr = Box::into_raw(context);
    let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the frame class is registered, `wide_title` is NUL-terminated, the context pointer
    // stays valid until WM_NCDESTROY frees it on this thread, and the window is created hidden
    // (no WS_VISIBLE) until the child view is attached.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            FRAME_CLASS_NAME,
            PCWSTR(wide_title.as_ptr()),
            WINDOW_STYLE,
            x,
            y,
            outer_width,
            outer_height,
            HWND(owner),
            HMENU(0),
            hinstance,
            Some(context_ptr as *const c_void),
        )
    };
    if hwnd.0 == 0 {
        // SAFETY: CreateWindowExW failed, so the window never took ownership of the context.
        let _ = unsafe { Box::from_raw(context_ptr) };
        return Err(tr("CreateWindowExW failed", "CreateWindowExW failed").into());
    }
    Ok(hwnd.0)
}

/// Creates a frame window on the registered DAW UI thread and waits briefly for it. Returns
/// `None` when no UI thread is registered (legacy top-level window fallback).
fn request_frame_window(
    title: String,
    width: i32,
    height: i32,
    owner: isize,
    child: Arc<AtomicIsize>,
    frame_hwnd_slot: Arc<AtomicIsize>,
) -> Option<Result<isize, String>> {
    if !any_editor_ui_thread() {
        return None;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task_cancel = Arc::clone(&cancel);
    let task_child = Arc::clone(&child);
    let queued = enqueue_ui_task(Box::new(move || {
        if task_cancel.load(Ordering::Acquire) {
            let _ = tx.send(Err(tr(
                "the host UI thread did not create the editor frame in time",
                "the host UI thread did not create the editor frame in time",
            )
            .to_string()));
            return;
        }
        let result = create_frame_window(
            title,
            width,
            height,
            owner,
            task_child,
            frame_hwnd_slot,
        );
        if task_cancel.load(Ordering::Acquire) {
            if let Ok(raw) = result {
                // SAFETY: `raw` is the frame just created on this thread; destroy it now.
                unsafe {
                    let _ = DestroyWindow(HWND(raw));
                }
            }
            let _ = tx.send(Err(tr(
                "the host UI thread did not create the editor frame in time",
                "the host UI thread did not create the editor frame in time",
            )
            .to_string()));
            return;
        }
        if let Err(error) = tx.send(result) {
            // The caller timed out and dropped its receiver: destroy the orphan frame.
            if let Ok(raw) = error.0 {
                // SAFETY: `raw` is the frame just created on this thread; destroy it now.
                unsafe {
                    let _ = DestroyWindow(HWND(raw));
                }
            }
        }
    }));
    if !queued {
        return None;
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => Some(result),
        Err(_) => {
            cancel.store(true, Ordering::Release);
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_hosted_window(
    title: String,
    width: i32,
    height: i32,
    attach: AttachView,
    hwnd_slot: Arc<AtomicIsize>,
    open: Arc<AtomicBool>,
    closed: Arc<(Mutex<bool>, Condvar)>,
    post_quit_on_destroy: bool,
    frame_hwnd_slot: Arc<AtomicIsize>,
) -> Result<HWND, String> {
    register_class()?;
    let hinstance = module_hinstance()?;
    let width = width.clamp(1, 16384);
    let height = height.clamp(1, 16384);
    // Owned by the DAW's main window when one was registered: the hosted window then stays
    // associated with the DAW (and does not make it consider itself inactive while focused).
    let owner_raw = HOST_EDITOR_OWNER.load(Ordering::Acquire);
    // SAFETY: IsWindow only queries whether the handle is a live window; a stale handle from a
    // closed DAW window is ignored below.
    let owner = if owner_raw != 0 && unsafe { IsWindow(HWND(owner_raw)) }.as_bool() {
        HWND(owner_raw)
    } else {
        HWND(0)
    };
    // When a DAW UI thread is registered and this editor thread is different (normal plugin
    // hosting), create the top-level frame on the DAW UI thread and a child view window here on
    // the editor thread. The frame owns the foreground activation, so the DAW remains active
    // (REAPER keeps its audio device open while stopped). Without a registered DAW UI thread
    // (host-core tests/tools), keep the legacy standalone top-level window.
    // SAFETY: GetCurrentThreadId has no precondition.
    let current_thread = unsafe { GetCurrentThreadId() };
    let use_frame =
        owner.0 != 0 && any_editor_ui_thread() && !is_registered_ui_thread(current_thread);
    let frame_child_slot = Arc::new(AtomicIsize::new(0));
    let mut frame_hwnd: isize = 0;
    if use_frame {
        if let Some(Ok(hwnd)) = request_frame_window(
            title.clone(),
            width,
            height,
            owner.0,
            Arc::clone(&frame_child_slot),
            Arc::clone(&frame_hwnd_slot),
        ) {
            frame_hwnd = hwnd;
            frame_hwnd_slot.store(frame_hwnd, Ordering::Release);
        }
    }
    let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let context = Box::new(WindowContext {
        view: None,
        hwnd_slot: Arc::clone(&hwnd_slot),
        open_flag: Arc::clone(&open),
        closed: Arc::clone(&closed),
        post_quit_on_destroy,
        frame_hwnd,
        frame_child: if frame_hwnd != 0 {
            Some(Arc::clone(&frame_child_slot))
        } else {
            None
        },
    });
    let context_ptr = Box::into_raw(context);

    let mut outer = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: `outer` is a valid RECT.
    unsafe {
        let _ = AdjustWindowRectEx(&mut outer, WINDOW_STYLE, false, WS_EX_TOPMOST);
    }
    let outer_width = (outer.right - outer.left).max(1);
    let outer_height = (outer.bottom - outer.top).max(1);
    // SAFETY: GetSystemMetrics has no precondition.
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let x = ((screen_width - outer_width) / 2).max(0);
    let y = ((screen_height - outer_height) / 2).max(0);

    // SAFETY: the class is registered, `wide_title` is NUL-terminated for the call, the
    // context pointer passed as lpCreateParams stays valid until WM_NCDESTROY frees it, and the
    // context is only dereferenced on this thread. In frame mode this is a WS_CHILD view window
    // parented to the DAW-thread frame; otherwise it is the top-level window owned by the DAW.
    let hwnd = unsafe {
        if frame_hwnd != 0 {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS_NAME,
                PCWSTR(wide_title.as_ptr()),
                WS_CHILD | WS_CLIPCHILDREN | WS_VISIBLE,
                0,
                0,
                width,
                height,
                HWND(frame_hwnd),
                HMENU(0),
                hinstance,
                Some(context_ptr as *const c_void),
            )
        } else {
            CreateWindowExW(
                WS_EX_TOPMOST,
                CLASS_NAME,
                PCWSTR(wide_title.as_ptr()),
                WINDOW_STYLE,
                x,
                y,
                outer_width,
                outer_height,
                owner,
                HMENU(0),
                hinstance,
                Some(context_ptr as *const c_void),
            )
        }
    };
    if hwnd.0 == 0 {
        // SAFETY: CreateWindowExW failed, so the window never took ownership of the context.
        let _ = unsafe { Box::from_raw(context_ptr) };
        if frame_hwnd != 0 {
            // SAFETY: the frame was created hidden and has no child; destroy it on its thread.
            unsafe {
                let _ = PostMessageW(
                    HWND(frame_hwnd),
                    WM_FRAME_USER_DESTROY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        return Err(tr("CreateWindowExW failed", "CreateWindowExW failed").into());
    }
    hwnd_slot.store(hwnd.0, Ordering::Release);
    if frame_hwnd != 0 {
        frame_child_slot.store(hwnd.0, Ordering::Release);
    }

    let view = match attach(hwnd.0) {
        Ok(view) => view,
        Err(err) => {
            // SAFETY: `hwnd` is a live window; DestroyWindow runs WM_NCDESTROY which frees the
            // context (and asks the frame to destroy itself in frame mode).
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(err);
        }
    };
    // SAFETY: context_ptr is still valid while the window exists on this thread.
    unsafe {
        (*context_ptr).view = Some(view);
    }

    // Report the actual client area to the freshly attached view.
    let mut client = RECT::default();
    // SAFETY: `hwnd` is live and `client` is writable.
    if unsafe { GetClientRect(hwnd, &mut client) }.as_bool() {
        // SAFETY: context_ptr is valid and the view is attached on this thread.
        if let Some(view) = unsafe { (*context_ptr).view.as_mut() } {
            view.on_resize(client.right - client.left, client.bottom - client.top);
        }
    }
    // Show the window but do NOT call UpdateWindow here: UpdateWindow would synchronously
    // dispatch WM_PAINT before the message loop runs, which hangs plugins whose paint handler
    // waits for messages/timers (e.g. AIR Mini Grand Qt UI). The paint message is dispatched
    // normally by the message loop / host message pump.
    // SAFETY: `hwnd`/`frame_hwnd` are live windows created by this process.
    unsafe {
        if frame_hwnd != 0 {
            let _ = PostMessageW(HWND(frame_hwnd), WM_FRAME_SHOW, WPARAM(0), LPARAM(0));
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
            // Re-assert the topmost z-order after showing (some plugins recreate or reparent
            // their native window while attaching, which can drop the extended style).
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = SetForegroundWindow(hwnd);
        }
    }
    open.store(true, Ordering::Release);
    Ok(hwnd)
}

#[allow(clippy::too_many_arguments)]
fn run_dedicated_window(
    title: String,
    width: i32,
    height: i32,
    attach: AttachView,
    hwnd_slot: Arc<AtomicIsize>,
    open: Arc<AtomicBool>,
    closed: Arc<(Mutex<bool>, Condvar)>,
    error: Arc<Mutex<Option<String>>>,
    frame_hwnd_slot: Arc<AtomicIsize>,
    close_requested: Arc<AtomicBool>,
) {
    // The editor thread hosts native plugin UIs (Win32 child windows, drag-and-drop, menus).
    // Initialize OLE/COM in STA mode like a regular GUI thread, as most plugins expect
    // OleInitialize to have been called on their UI thread.
    // SAFETY: OleInitialize accepts a null reserved pointer and initializes OLE on this thread;
    // balanced by OleUninitialize below when it succeeded.
    let ole_initialized = unsafe { OleInitialize(ptr::null()) }.is_ok();
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
        if close_requested.load(Ordering::Acquire) {
            return Ok(());
        }
        create_hosted_window(
            title,
            width,
            height,
            attach,
            Arc::clone(&hwnd_slot),
            Arc::clone(&open),
            Arc::clone(&closed),
            true,
            frame_hwnd_slot,
        )?;
        // A close may have been requested before the HWND was published: close it now instead
        // of entering the message loop and waiting forever for a WM_CLOSE that was already sent
        // (or could not be posted because the HWND was still 0).
        if close_requested.load(Ordering::Acquire) {
            let raw = hwnd_slot.load(Ordering::Acquire);
            if raw != 0 {
                // SAFETY: raw is the live window owned by this thread.
                unsafe {
                    let _ = PostMessageW(HWND(raw), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        let mut msg: MSG = unsafe { zeroed() };
        loop {
            // SAFETY: `msg` is writable; a null HWND retrieves messages for every window of
            // this thread.
            let status = unsafe { GetMessageW(&mut msg, HWND(0), 0, 0) };
            if status.0 <= 0 {
                break;
            }
            // SAFETY: `msg` was filled by GetMessageW.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // If WM_QUIT arrived without WM_CLOSE, destroy the window cleanly (detach + release).
        let raw = hwnd_slot.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: raw is the live window owned by this thread.
            unsafe {
                let _ = DestroyWindow(HWND(raw));
            }
        }
        Ok(())
    }));
    let result = match attempt {
        Ok(result) => result,
        Err(_) => Err(tr(
            "the plugin editor thread panicked",
            "le thread de l'interface du plugin a planté",
        )
        .to_string()),
    };
    if ole_initialized {
        // SAFETY: balanced with the successful OleInitialize call above.
        unsafe {
            OleUninitialize();
        }
    }
    if let Err(err) = result {
        *error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(err);
    }
    hwnd_slot.store(0, Ordering::Release);
    open.store(false, Ordering::Release);
    {
        let (lock, cvar) = &*closed;
        let mut done = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        cvar.notify_all();
    }
}

/// Whether a captured 32-bit DIB contains actual drawn content rather than a flat/blank parent
/// background (all black or a single uniform color, e.g. the white host window behind a child
/// plugin window when `WS_CLIPCHILDREN` excludes the child from the parent DC).
fn dib_has_content(bits: *const c_void, byte_len: usize) -> bool {
    // SAFETY: `bits` points to a DIB section of `byte_len` readable bytes owned by the caller.
    let source = unsafe { std::slice::from_raw_parts(bits as *const u8, byte_len) };
    let pixels = source.as_chunks::<4>().0;
    let Some(first) = pixels.first() else {
        return false;
    };
    let first_color = (first[0], first[1], first[2]);
    pixels
        .iter()
        .any(|pixel| (pixel[0], pixel[1], pixel[2]) != first_color)
}

/// Whether the screen point lies over `hwnd` or one of its descendant windows while `hwnd` is
/// visible and not minimized. Used before reading screen pixels as a capture fallback so an
/// occluded/unshown window never records whatever other window is on top of that screen area.
fn window_owns_screen_point(hwnd: HWND, point: POINT) -> bool {
    // SAFETY: IsWindowVisible and IsIconic only query the state of a window handle.
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return false;
    }
    // SAFETY: WindowFromPoint only queries which window is under the given screen point.
    let mut hit = unsafe { WindowFromPoint(point) };
    while hit.0 != 0 {
        if hit == hwnd {
            return true;
        }
        // SAFETY: GetParent only walks the window tree.
        hit = unsafe { GetParent(hit) };
    }
    false
}

/// Monotonic suffix for temporary capture files. `SystemTime` may have a coarse resolution on
/// Windows, so two captures in the same process could otherwise pick the same temporary path.
static CAPTURE_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn capture_window(hwnd_raw: isize, path: &Path) -> Result<(), String> {
    let hwnd = HWND(hwnd_raw);
    let mut client = RECT::default();
    // SAFETY: `hwnd` was published by `HostedWindow` for a live window and `client` is writable.
    if unsafe { GetClientRect(hwnd, &mut client) }.0 == 0 {
        return Err(tr("GetClientRect failed", "GetClientRect a échoué").into());
    }
    let width = client.right - client.left;
    let height = client.bottom - client.top;
    if width <= 0 || height <= 0 {
        return Err(tr("the plugin window is empty", "la fenêtre du plugin est vide").into());
    }

    // SAFETY: GetDC(NULL) returns a DC for the whole screen (ReleaseDC below).
    let screen_dc = unsafe { GetDC(HWND(0)) };
    if screen_dc.is_invalid() {
        return Err(tr("GetDC failed", "GetDC a échoué").into());
    }
    // SAFETY: `screen_dc` is valid.
    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.is_invalid() {
        // SAFETY: `screen_dc` came from GetDC.
        unsafe {
            ReleaseDC(HWND(0), screen_dc);
        }
        return Err(tr("CreateCompatibleDC failed", "CreateCompatibleDC a échoué").into());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down DIB: the first row is the top of the window
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };
    let mut bits: *mut c_void = ptr::null_mut();
    // SAFETY: `screen_dc` is valid, `bmi` describes a 32-bit top-down RGB DIB and `bits`
    // receives a pointer to its pixels.
    let dib = unsafe { CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE(0), 0) };
    let dib = match dib {
        Ok(dib) if !bits.is_null() && !dib.is_invalid() => dib,
        _ => {
            // SAFETY: `mem_dc` and `screen_dc` were created above.
            unsafe {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(HWND(0), screen_dc);
            }
            return Err(tr("CreateDIBSection failed", "CreateDIBSection a échoué").into());
        }
    };

    // SAFETY: `mem_dc` is a valid DC and `dib` a valid bitmap; the previous object is restored.
    let old = unsafe { SelectObject(mem_dc, dib) };
    let byte_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    // Capture by GDI BitBlt instead of PrintWindow: PrintWindow synchronously sends WM_PRINT to
    // the plugin's window and can deadlock/hang (reproduced with AIR Mini Grand). BitBlt reads
    // pixels from the window DC / screen DC without sending messages to the plugin UI thread.
    let mut captured = false;
    // SAFETY: `hwnd` is live; the returned DC is released below.
    let window_dc = unsafe { GetDC(hwnd) };
    if !window_dc.is_invalid() {
        // SAFETY: `mem_dc` and `window_dc` are valid DCs, `width`/`height` match the DIB.
        captured = unsafe { BitBlt(mem_dc, 0, 0, width, height, window_dc, 0, 0, SRCCOPY) }
            .as_bool();
        // SAFETY: `window_dc` came from GetDC(hwnd).
        unsafe {
            let _ = ReleaseDC(hwnd, window_dc);
        }
    }
    if captured && !dib_has_content(bits, byte_len) {
        // A window DC can stay black for GPU-composited plugin UIs; try screen pixels below.
        captured = false;
    }
    if !captured {
        let mut origin = POINT::default();
        // SAFETY: `hwnd` is live and `origin` is writable for one POINT.
        if unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
            // Only read screen pixels when our window is actually visible over its whole client
            // area; otherwise an occluded or hidden plugin would capture another window's content
            // (wrong thumbnail). Nine sample points catch full and partial occlusions while
            // staying cheap on the UI thread.
            let xs = [
                origin.x + width / 4,
                origin.x + width / 2,
                origin.x + (width * 3) / 4,
            ];
            let ys = [
                origin.y + height / 4,
                origin.y + height / 2,
                origin.y + (height * 3) / 4,
            ];
            let fully_visible = ys.iter().all(|&y| {
                xs.iter()
                    .all(|&x| window_owns_screen_point(hwnd, POINT { x, y }))
            });
            if fully_visible {
                // SAFETY: `screen_dc` is valid and `origin` is the client origin in screen
                // pixels.
                captured = unsafe {
                    BitBlt(
                        mem_dc,
                        0,
                        0,
                        width,
                        height,
                        screen_dc,
                        origin.x,
                        origin.y,
                        SRCCOPY,
                    )
                }
                .as_bool();
                if captured && !dib_has_content(bits, byte_len) {
                    captured = false;
                }
            }
        }
    }
    if !captured {
        // SAFETY: restores and releases every GDI object created above.
        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(dib);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(HWND(0), screen_dc);
        }
        return Err(tr(
            "could not capture the plugin window",
            "capture de la fenêtre du plugin impossible",
        )
        .into());
    }

    let mut rgba = vec![0u8; byte_len];
    // SAFETY: the DIB holds `width * height` 32-bit pixels starting at `bits`.
    let source = unsafe { std::slice::from_raw_parts(bits as *const u8, byte_len) };
    let (pixels, _) = source.as_chunks::<4>();
    let (rgba_chunks, _) = rgba.as_chunks_mut::<4>();
    for (dst, pixel) in rgba_chunks.iter_mut().zip(pixels.iter()) {
        dst[0] = pixel[2]; // R
        dst[1] = pixel[1]; // G
        dst[2] = pixel[0]; // B
        dst[3] = 255;
    }

    // SAFETY: restores and releases every GDI object created above.
    unsafe {
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(HWND(0), screen_dc);
    }

    let image = image::RgbaImage::from_raw(width as u32, height as u32, rgba)
        .ok_or_else(|| {
            tr(
                "captured image has inconsistent dimensions",
                "image capturée de taille incohérente",
            )
            .to_string()
        })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            crate::tr_fmt!(
                "Could not create '{}': {err}",
                "Impossible de créer '{}' : {err}",
                parent.display()
            )
        })?;
        // Write to a private temporary file then atomically rename it over the destination so
        // the editor UI thread (or another instance of the plugin) never reads a half-written
        // PNG, and concurrent captures cannot corrupt the cached thumbnail.
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("thumbnail.png");
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let sequence = CAPTURE_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{file_name}.{}.{timestamp}.{sequence}.tmp",
            std::process::id()
        ));
        if let Err(err) = image.save_with_format(&temp_path, image::ImageFormat::Png) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(crate::tr_fmt!(
                "Could not save the capture: {err}",
                "Enregistrement de la capture impossible : {err}"
            ));
        }
        if let Err(err) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(crate::tr_fmt!(
                "Could not save the capture: {err}",
                "Enregistrement de la capture impossible : {err}"
            ));
        }
    } else {
        return Err(tr(
            "the capture path has no parent folder",
            "le chemin de capture n'a pas de dossier parent",
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_parent_background_is_not_treated_as_captured_content() {
        let uniform_white = [255u8; 4 * 16];
        let uniform_black = [0u8; 4 * 16];
        let varied = {
            let mut pixels = [255u8; 4 * 16];
            pixels[4] = 0;
            pixels[5] = 0;
            pixels[6] = 0;
            pixels
        };
        assert!(!dib_has_content(
            uniform_white.as_ptr() as *const c_void,
            uniform_white.len()
        ));
        assert!(!dib_has_content(
            uniform_black.as_ptr() as *const c_void,
            uniform_black.len()
        ));
        assert!(dib_has_content(
            varied.as_ptr() as *const c_void,
            varied.len()
        ));
    }

    #[test]
    fn window_can_open_and_close_on_its_thread() {
        let hwnd = Arc::new(AtomicIsize::new(0));
        let view = Box::new(TestView { resized: 0 });
        let attach: AttachView = Box::new(move |raw| {
            assert_ne!(raw, 0);
            Ok(view as Box<dyn WindowView>)
        });
        let mut window = HostedWindow::spawn(
            "Test editor".to_string(),
            320,
            200,
            Arc::clone(&hwnd),
            attach,
        )
        .expect("spawn editor window");
        let start = std::time::Instant::now();
        while !window.is_open() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "editor window did not open"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let raw = hwnd.load(Ordering::Acquire);
        assert_ne!(raw, 0);
        // The hosted editor window must stay above all other windows.
        // SAFETY: `raw` is a live window handle published by the window's owner thread.
        let ex_style = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                HWND(raw),
                windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
            )
        } as u32;
        assert_ne!(
            ex_style & WS_EX_TOPMOST.0,
            0,
            "hosted editor window is not topmost (ex_style=0x{ex_style:08X})"
        );

        let capture_path = std::env::temp_dir().join(format!(
            "together-plugin-capture-test-{}.png",
            std::process::id()
        ));
        window.capture(&capture_path).expect("capture window");
        assert!(capture_path.exists(), "capture file was not written");
        let _ = std::fs::remove_file(&capture_path);

        window.close();
        window.join();
        assert!(!window.is_open());
        assert_eq!(hwnd.load(Ordering::Acquire), 0);
        assert_eq!(window.take_error(), None);
    }

    #[test]
    fn multiple_editor_ui_threads_are_tracked_independently() {
        use std::sync::mpsc;
        let (a_installed_tx, a_installed_rx) = mpsc::channel();
        let (b_installed_tx, b_installed_rx) = mpsc::channel();
        let (b_uninstalled_tx, b_uninstalled_rx) = mpsc::channel();
        let (check_tx, check_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let a = std::thread::spawn(move || {
            install_editor_ui_thread();
            a_installed_tx.send(()).expect("signal");
            // Wait until B has installed (two UI threads registered) and later uninstalled.
            b_uninstalled_rx.recv().expect("wait for b");
            let still_registered = is_editor_ui_thread();
            uninstall_editor_ui_thread();
            result_tx.send(still_registered).expect("send");
            check_rx.recv().ok();
        });
        a_installed_rx.recv().expect("a installed");
        let b = std::thread::spawn(move || {
            install_editor_ui_thread();
            b_installed_tx.send(()).expect("signal");
            // Uninstall on the same thread once the main test observed the registration.
            uninstall_editor_ui_thread();
            b_uninstalled_tx.send(()).expect("signal");
        });
        b_installed_rx.recv().expect("b installed");
        b.join().expect("b thread");
        let still_registered = result_rx.recv().expect("a result");
        assert!(
            still_registered,
            "thread A must stay registered after thread B's editor was closed"
        );
        check_tx.send(()).expect("unblock a");
        a.join().expect("a thread");
        assert!(!any_editor_ui_thread());
    }

    struct TestView {
        resized: i32,
    }

    impl WindowView for TestView {
        fn on_resize(&mut self, _width: i32, _height: i32) {
            self.resized += 1;
        }

        fn detach(self: Box<Self>) {}
    }
}
