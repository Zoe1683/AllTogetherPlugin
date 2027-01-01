//! VST3 plugin editor window: `IPlugView` attached to a floating Win32 window.
//!
//! When an editor host thread is installed (the loader thread in the host plugin), window
//! creation, `createView`, `attached`, `onSize`, `removed` and the view release all execute on
//! that single host thread (which also pumps Win32 messages). This matches how real VST3 hosts
//! run plugin UIs and is required by toolkits such as Qt (AIR Mini Grand). In host-core tests
//! and standalone tools without a host thread, the window falls back to its own dedicated UI
//! thread. Neither path ever runs on the audio thread.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use vst3::{ComPtr, Steinberg::Vst::*, Steinberg::*};

use crate::editor::{
    current_editor_host_queue, AttachView, EditorHostQueue, HostedWindow, WindowView,
};
use crate::error::{HostError, Result};
use crate::i18n::tr;
use crate::tr_fmt;
use crate::instance::PluginEditor;

use super::library::LoadedLibrary;

/// Initial window size used for the first `CreateWindowExW` (hidden until the view reports its
/// own size through `IPlugView::getSize`).
const DEFAULT_WIDTH: i32 = 480;
const DEFAULT_HEIGHT: i32 = 320;

struct Vst3EditorResources {
    controller: Option<ComPtr<IEditController>>,
    plug_frame: Option<ComPtr<IPlugFrame>>,
    library: Option<Arc<LoadedLibrary>>,
}

/// Shared handle to a VST3 plugin's editor window.
pub(crate) struct Vst3Editor {
    /// Controller, host frame and library reference kept alive while the editor exists. They
    /// are released in `shutdown()` after the window/view was detached so the DLL can unload.
    resources: Mutex<Vst3EditorResources>,
    /// Raw `HWND` of the open window (`0` when closed), shared with `PlugFrame`.
    hwnd: Arc<AtomicIsize>,
    name: String,
    state: Arc<Mutex<EditorState>>,
    /// Notified whenever `EditorState::attaching` becomes false so `shutdown()` can wait for
    /// an in-flight view creation/attachment before releasing the controller and library.
    attach_done: Arc<Condvar>,
    terminated: Arc<AtomicBool>,
    /// Host thread queue captured when the plugin instance was created on an editor host thread.
    gui_queue: Option<Arc<EditorHostQueue>>,
    /// The module was already mapped in the process before host-core loaded it; its GUI toolkit
    /// (e.g. JUCE's MessageManager) may be bound to the DAW UI thread instead of our loader thread.
    preloaded_externally: bool,
}

struct EditorState {
    window: Option<HostedWindow>,
    opening: bool,
    /// True while an open task is actually creating/attaching the view (or spawning the
    /// dedicated window thread). `shutdown()` waits until this is false before releasing the
    /// controller/library so an in-flight attach can never run after terminate/unload.
    attaching: bool,
    /// True when `opening` is a task queued on `gui_queue` (as opposed to a synchronous open on
    /// the calling thread). Lets `shutdown()` avoid waiting for a task that can only run on the
    /// very thread that is calling `shutdown()`.
    opening_queued: bool,
    /// Set by close()/wait_closed() so an open task queued on the editor host thread cancels
    /// instead of creating an orphan window after the editor was closed.
    close_requested: bool,
    pending_error: Option<String>,
}

struct Vst3WindowView {
    view: ComPtr<IPlugView>,
    /// Keeps the DLL loaded until the view has been released on the editor thread.
    _library: Arc<LoadedLibrary>,
}

impl WindowView for Vst3WindowView {
    fn on_resize(&mut self, width: i32, height: i32) {
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: width.max(1),
            bottom: height.max(1),
        };
        // SAFETY: `view` is a valid IPlugView attached on its owner thread and `rect` is
        // writable for the duration of the call.
        let _ = unsafe { self.view.onSize(&mut rect) };
    }

    fn detach(self: Box<Self>) {
        // SAFETY: `view` was attached on this same thread and has not been removed yet.
        let _ = unsafe { self.view.removed() };
        // `self.view` (a ComPtr) releases our reference when `self` drops here, after
        // `removed()` and on the view's owner thread.
    }
}

fn lock_editor_state(state: &Mutex<EditorState>) -> MutexGuard<'_, EditorState> {
    // A poisoned mutex only means a previous editor call panicked; the window handle is
    // still usable and this code never runs on the audio thread.
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn make_vst3_attach(
    controller: ComPtr<IEditController>,
    plug_frame: ComPtr<IPlugFrame>,
    library: Arc<LoadedLibrary>,
) -> AttachView {
    Box::new(move |hwnd| {
        // Runs on the window's owner thread: the whole IPlugView lifecycle stays on the thread
        // that owns the window and pumps its messages.
        // VST3 only defines the "editor" view type (`ViewType::kEditor`); passing nullptr is not
        // portable and makes most plug-ins return null. SAFETY: controller is a valid COM
        // pointer; kEditor is a static NUL-terminated string; createView returns a new owned
        // IPlugView reference (or null when the plugin offers no editor).
        let raw_view = unsafe { controller.createView(ViewType::kEditor) };
        // SAFETY: on success the pointer is an owned IPlugView reference; wrapping it in a
        // ComPtr takes ownership and releases it on drop.
        let view = unsafe { ComPtr::<IPlugView>::from_raw(raw_view) }
            .ok_or_else(|| tr("this plugin has no editor", "ce plugin n'a pas d'interface").to_string())?;

        // SAFETY: `view` is valid; kPlatformTypeHWND is a static NUL-terminated string provided
        // by the VST3 bindings.
        let supported = unsafe { view.isPlatformTypeSupported(kPlatformTypeHWND) };
        if supported != kResultTrue && supported != kResultOk {
            return Err(
                tr("the plugin editor does not support Windows HWND windows", "l'interface du plugin n'accepte pas les fenêtres HWND Windows").to_string(),
            );
        }
        // SAFETY: both `view` and `plug_frame` are valid COM pointers; `plug_frame` is kept
        // alive by the Vst3Editor until the view is released.
        let res = unsafe { view.setFrame(plug_frame.as_ptr()) };
        if res != kResultOk {
            return Err(tr_fmt!("IPlugView::setFrame failed (0x{:08X})", "IPlugView::setFrame a échoué (0x{:08X})", res as u32));
        }
        // SAFETY: `hwnd` is the live top-level window created on the view's owner thread and
        // `view` is attached exactly once to it.
        let res = unsafe { view.attached(hwnd as *mut c_void, kPlatformTypeHWND) };
        if res != kResultOk {
            return Err(tr_fmt!(
                "IPlugView::attached failed (0x{:08X})",
                "IPlugView::attached a échoué (0x{:08X})",
                res as u32
            ));
        }
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `view` is attached on this thread and `rect` is writable.
        if unsafe { view.getSize(&mut rect) } == kResultOk {
            let width = (rect.right - rect.left).clamp(1, 16384);
            let height = (rect.bottom - rect.top).clamp(1, 16384);
            // The window is still hidden; `create_hosted_window` reports the actual client size
            // to the view through `onSize` right after this closure returns.
            let _ = crate::editor::resize_window_client(hwnd, width, height);
        }
        Ok(Box::new(Vst3WindowView {
            view,
            _library: library,
        }) as Box<dyn WindowView>)
    })
}

impl Vst3Editor {
    pub(crate) fn new(
        controller: ComPtr<IEditController>,
        plug_frame: ComPtr<IPlugFrame>,
        hwnd: Arc<AtomicIsize>,
        library: Arc<LoadedLibrary>,
        name: String,
        preloaded_externally: bool,
    ) -> Self {
        Self {
            resources: Mutex::new(Vst3EditorResources {
                controller: Some(controller),
                plug_frame: Some(plug_frame),
                library: Some(library),
            }),
            hwnd,
            name,
            state: Arc::new(Mutex::new(EditorState {
                window: None,
                opening: false,
                attaching: false,
                opening_queued: false,
                close_requested: false,
                pending_error: None,
            })),
            attach_done: Arc::new(Condvar::new()),
            terminated: Arc::new(AtomicBool::new(false)),
            gui_queue: current_editor_host_queue(),
            preloaded_externally,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, EditorState> {
        lock_editor_state(&self.state)
    }

    fn lock_resources(&self) -> MutexGuard<'_, Vst3EditorResources> {
        self.resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Clones the COM/library handles needed to create a view, or `None` after `shutdown()`.
    fn attach_resources(
        &self,
    ) -> Option<(ComPtr<IEditController>, ComPtr<IPlugFrame>, Arc<LoadedLibrary>)> {
        let resources = self.lock_resources();
        Some((
            resources.controller.as_ref()?.clone(),
            resources.plug_frame.as_ref()?.clone(),
            Arc::clone(resources.library.as_ref()?),
        ))
    }

    /// Marks the editor as unusable and waits for its window (and view) to be released.
    ///
    /// Called before the plugin instance is terminated, on a non-audio thread. Never call it
    /// from the window's own thread unless that thread can pump messages (handled internally).
    pub(crate) fn shutdown(&self) {
        self.terminated.store(true, Ordering::Release);
        let queue_owner = self
            .gui_queue
            .as_ref()
            .is_some_and(|queue| queue.is_owner_thread());
        let mut state = self.lock_state();
        if queue_owner && state.opening_queued {
            // The queued open task can only run on this very thread, so it cannot have started
            // an attach yet: request its cancellation and do not wait for it.
            state.close_requested = true;
        }
        while state.attaching {
            state = self
                .attach_done
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        let window = state.window.take();
        drop(state);
        if let Some(mut window) = window {
            window.close();
            window.join();
        }
        // Release the controller/frame references before the library so the DLL can unload once
        // the plugin instance also drops its own references.
        let (controller, plug_frame, library) = {
            let mut resources = self.lock_resources();
            (
                resources.controller.take(),
                resources.plug_frame.take(),
                resources.library.take(),
            )
        };
        drop(controller);
        drop(plug_frame);
        drop(library);
    }
}

impl PluginEditor for Vst3Editor {
    fn is_open(&self) -> bool {
        self.lock_state()
            .window
            .as_ref()
            .is_some_and(HostedWindow::is_open)
    }

    fn open(&self) -> Result<()> {
        if self.terminated.load(Ordering::Acquire) {
            return Err(HostError::InvalidState(tr(
                "the hosted plugin is unloaded",
                "le plugin hébergé est déchargé",
            )));
        }
        // A previous window may still be closing (after `close()`): wait for it so only one
        // window and one view exist at a time. Never hold the state lock while joining.
        let previous = {
            let mut state = self.lock_state();
            if self.terminated.load(Ordering::Acquire) {
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            }
            state.close_requested = false;
            if state.window.as_ref().is_some_and(HostedWindow::is_open) || state.opening {
                return Ok(());
            }
            state.pending_error = None;
            state.window.take()
        };
        if let Some(mut previous) = previous {
            previous.close();
            previous.join();
        }
        if self.terminated.load(Ordering::Acquire) {
            return Err(HostError::InvalidState(tr(
                "the hosted plugin is unloaded",
                "le plugin hébergé est déchargé",
            )));
        }

        let title = format!("{} - AllTogetherPlugin", self.name);
        // If the same module is already loaded by the DAW process (e.g. Ableton Live has a direct
        // instance of a JUCE plugin on another track), the toolkit's GUI message thread is the DAW
        // UI thread, not our loader thread. Creating the parent window on the loader thread while
        // the toolkit dispatches child-window creation to the DAW UI thread deadlocks (each thread
        // waits for the other through cross-thread window messages). `open()` is called from the
        // DAW UI thread, so create and attach the editor directly on this thread in that case.
        // This is only safe on a registered DAW UI thread that pumps messages for every window:
        // the standalone wrapper's baseview loop filters messages to its main window, so a hosted
        // editor created on that thread would stay blank and could never be closed.
        if self.preloaded_externally
            && self.gui_queue.is_some()
            && current_editor_host_queue().is_none()
            && crate::editor::is_editor_ui_thread()
        {
            let mut state = self.lock_state();
            if self.terminated.load(Ordering::Acquire) {
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            }
            state.close_requested = false;
            if state.window.as_ref().is_some_and(HostedWindow::is_open) || state.opening {
                return Ok(());
            }
            state.opening = true;
            state.attaching = true;
            state.opening_queued = false;
            state.pending_error = None;
            drop(state);

            let Some((controller, plug_frame, library)) = self.attach_resources() else {
                let mut state = self.lock_state();
                state.opening = false;
                state.attaching = false;
                state.close_requested = false;
                self.attach_done.notify_all();
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            };
            let attach = make_vst3_attach(controller, plug_frame, library);
            let result = HostedWindow::create_on_host_thread(
                title,
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                Arc::clone(&self.hwnd),
                attach,
            );
            match result {
                Ok(window) => {
                    let mut state = self.lock_state();
                    if self.terminated.load(Ordering::Acquire) {
                        state.opening = false;
                        state.attaching = false;
                        state.close_requested = false;
                        drop(state);
                        drop(window);
                        self.attach_done.notify_all();
                        return Err(HostError::InvalidState(tr(
                            "the hosted plugin is unloaded",
                            "le plugin hébergé est déchargé",
                        )));
                    }
                    if state.close_requested {
                        state.close_requested = false;
                        state.opening = false;
                        state.attaching = false;
                        drop(state);
                        drop(window);
                        self.attach_done.notify_all();
                        return Ok(());
                    }
                    state.window = Some(window);
                    state.opening = false;
                    state.attaching = false;
                    self.attach_done.notify_all();
                    Ok(())
                }
                Err(err) => {
                    let mut state = self.lock_state();
                    let close_requested = state.close_requested;
                    state.close_requested = false;
                    state.opening = false;
                    state.attaching = false;
                    self.attach_done.notify_all();
                    if close_requested {
                        return Ok(());
                    }
                    state.pending_error = Some(err.clone());
                    Err(HostError::Other(err))
                }
            }
        } else if let Some(queue) = &self.gui_queue {
            // Normal hosting: create/attach the view on the plugin/editor host thread (same
            // thread that owns the plugin instance), never on the DAW UI thread.
            let mut state = self.lock_state();
            if self.terminated.load(Ordering::Acquire) {
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            }
            state.close_requested = false;
            if state.window.as_ref().is_some_and(HostedWindow::is_open) || state.opening {
                return Ok(());
            }
            state.opening = true;
            state.opening_queued = true;
            state.pending_error = None;
            drop(state);

            let Some((controller, plug_frame, library)) = self.attach_resources() else {
                let mut state = self.lock_state();
                state.opening = false;
                state.opening_queued = false;
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            };
            let hwnd = Arc::clone(&self.hwnd);
            let state = Arc::clone(&self.state);
            let attach_done = Arc::clone(&self.attach_done);
            let terminated = Arc::clone(&self.terminated);
            queue.push(Box::new(move || {
                {
                    let mut guard = lock_editor_state(&state);
                    if terminated.load(Ordering::Acquire) || guard.close_requested {
                        guard.opening = false;
                        guard.opening_queued = false;
                        guard.close_requested = false;
                        attach_done.notify_all();
                        return;
                    }
                    // Mark the attach in flight before releasing the lock so `shutdown()` waits
                    // for the view to be fully attached or detached before releasing resources.
                    guard.attaching = true;
                }
                let attach = make_vst3_attach(controller, plug_frame, library);
                match HostedWindow::create_on_host_thread(
                    title,
                    DEFAULT_WIDTH,
                    DEFAULT_HEIGHT,
                    hwnd,
                    attach,
                ) {
                    Ok(window) => {
                        let mut guard = lock_editor_state(&state);
                        if terminated.load(Ordering::Acquire) || guard.close_requested {
                            guard.close_requested = false;
                            guard.opening = false;
                            guard.opening_queued = false;
                            drop(guard);
                            // Detach/release the view on this host thread before clearing
                            // `attaching` and waking `shutdown()`.
                            drop(window);
                            let mut guard = lock_editor_state(&state);
                            guard.attaching = false;
                            attach_done.notify_all();
                            return;
                        }
                        guard.window = Some(window);
                        guard.opening = false;
                        guard.opening_queued = false;
                        guard.attaching = false;
                        attach_done.notify_all();
                    }
                    Err(err) => {
                        let mut guard = lock_editor_state(&state);
                        let close_requested = guard.close_requested;
                        guard.close_requested = false;
                        guard.opening = false;
                        guard.opening_queued = false;
                        guard.attaching = false;
                        if !close_requested {
                            guard.pending_error = Some(err);
                        }
                        attach_done.notify_all();
                    }
                }
            }));
            Ok(())
        } else {
            // Fallback for host-core tests/standalone tools without an installed host thread: use
            // a dedicated editor thread.
            let mut state = self.lock_state();
            if self.terminated.load(Ordering::Acquire) {
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            }
            state.close_requested = false;
            if state.window.as_ref().is_some_and(HostedWindow::is_open) || state.opening {
                return Ok(());
            }
            state.opening = true;
            state.attaching = true;
            state.opening_queued = false;
            state.pending_error = None;
            drop(state);

            let Some((controller, plug_frame, library)) = self.attach_resources() else {
                let mut state = self.lock_state();
                state.opening = false;
                state.attaching = false;
                state.close_requested = false;
                self.attach_done.notify_all();
                return Err(HostError::InvalidState(tr(
                    "the hosted plugin is unloaded",
                    "le plugin hébergé est déchargé",
                )));
            };
            let attach = make_vst3_attach(controller, plug_frame, library);
            match HostedWindow::spawn(
                title,
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
                Arc::clone(&self.hwnd),
                attach,
            ) {
                Ok(window) => {
                    let mut state = self.lock_state();
                    if self.terminated.load(Ordering::Acquire) {
                        state.opening = false;
                        state.attaching = false;
                        state.close_requested = false;
                        drop(state);
                        drop(window);
                        self.attach_done.notify_all();
                        return Err(HostError::InvalidState(tr(
                            "the hosted plugin is unloaded",
                            "le plugin hébergé est déchargé",
                        )));
                    }
                    if state.close_requested {
                        state.close_requested = false;
                        state.opening = false;
                        state.attaching = false;
                        drop(state);
                        drop(window);
                        self.attach_done.notify_all();
                        return Ok(());
                    }
                    state.window = Some(window);
                    state.opening = false;
                    state.attaching = false;
                    self.attach_done.notify_all();
                    Ok(())
                }
                Err(err) => {
                    let mut state = self.lock_state();
                    let close_requested = state.close_requested;
                    state.close_requested = false;
                    state.opening = false;
                    state.attaching = false;
                    self.attach_done.notify_all();
                    if close_requested {
                        return Ok(());
                    }
                    state.pending_error = Some(err.clone());
                    Err(HostError::Other(err))
                }
            }
        }
    }

    fn close(&self) {
        let mut state = self.lock_state();
        state.close_requested = true;
        if let Some(window) = state.window.as_ref() {
            window.close();
        }
    }

    fn wait_closed(&self) {
        let window = {
            let mut state = self.lock_state();
            state.close_requested = true;
            state.window.take()
        };
        if let Some(mut window) = window {
            window.close();
            window.join();
        }
    }

    fn capture(&self, path: &Path) -> Result<()> {
        let state = self.lock_state();
        let window = state.window.as_ref().ok_or(HostError::InvalidState(
            tr("the hosted plugin editor is not open", "l'interface du plugin hébergé n'est pas ouverte"),
        ))?;
        window.capture(path).map_err(HostError::Other)
    }

    fn take_error(&self) -> Option<String> {
        let mut state = self.lock_state();
        if let Some(error) = state.pending_error.take() {
            return Some(error);
        }
        state
            .window
            .as_ref()
            .and_then(HostedWindow::take_error)
    }
}

impl Drop for Vst3Editor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::PluginInstance;
    use crate::vst3::Vst3Instance;
    use std::time::{Duration, Instant};

    /// Serializes the editor tests that load `gain_gui_egui.vst3`: the shared module registry and
    /// the external-preload detection are process-wide, so concurrent tests would race.
    static EDITOR_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_editor_tests() -> MutexGuard<'static, ()> {
        EDITOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn editor_opens_resizes_captures_and_closes_on_plugin_stop() {
        let _guard = lock_editor_tests();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("bundled")
            .join("gain_gui_egui.vst3");
        if !path.exists() {
            eprintln!("skipping editor test: '{}' not built", path.display());
            return;
        }
        let mut plugin = Vst3Instance::load(&path).expect("load gain");
        plugin.configure(48_000.0, 512).expect("configure gain");
        assert!(
            plugin.has_editor(),
            "gain_gui_egui.vst3 exposes an editor view (createView(ViewType::kEditor))"
        );
        let concrete = plugin.concrete_editor().expect("concrete editor");
        let editor = plugin.editor().expect("editor handle");
        assert!(!editor.is_open());

        let wait_open = || {
            let start = Instant::now();
            loop {
                if editor.is_open() {
                    break;
                }
                if let Some(error) = editor.take_error() {
                    panic!("editor failed to open: {error}");
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "editor window did not open"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(editor.take_error(), None);
        };

        editor.open().expect("spawn editor window");
        wait_open();

        // Let the plugin paint its first frames before capturing.
        std::thread::sleep(Duration::from_millis(400));
        let capture = std::env::temp_dir().join(format!(
            "together-plugin-editor-capture-{}.png",
            std::process::id()
        ));
        editor.capture(&capture).expect("capture editor window");
        let decoded = image::open(&capture).expect("decode captured PNG").to_rgba8();
        assert!(
            decoded.width() >= 32 && decoded.height() >= 32,
            "capture too small: {}x{}",
            decoded.width(),
            decoded.height()
        );
        let mut min = [255u8; 3];
        let mut max = [0u8; 3];
        for pixel in decoded.pixels() {
            for channel in 0..3 {
                min[channel] = min[channel].min(pixel[channel]);
                max[channel] = max[channel].max(pixel[channel]);
            }
        }
        assert!(
            (0..3).any(|channel| max[channel].saturating_sub(min[channel]) > 16),
            "capture looks blank/uniform: min={min:?} max={max:?}"
        );
        let _ = std::fs::remove_file(&capture);

        // Resizing the floating window (the same helper used by `IPlugFrame::resizeView`) must
        // resize the client area and reach the attached view without crashing.
        let raw_hwnd = concrete.hwnd.load(Ordering::Acquire);
        assert_ne!(raw_hwnd, 0, "no HWND while the editor is open");
        assert!(crate::editor::resize_window_client(raw_hwnd, 420, 260));
        std::thread::sleep(Duration::from_millis(200));
        editor.capture(&capture).expect("capture resized editor");
        let resized = image::open(&capture).expect("decode resized capture");
        assert_eq!(
            (resized.width(), resized.height()),
            (420, 260),
            "client area was not resized"
        );
        let _ = std::fs::remove_file(&capture);

        // Normal close and reopen (same path as the host UI buttons) must stay clean.
        editor.close();
        editor.wait_closed();
        assert!(!editor.is_open());
        editor.open().expect("reopen editor window");
        wait_open();

        // Stopping the hosted plugin must close and destroy its floating editor window before
        // the controller/view are terminated or the DLL unloads.
        plugin.stop();
        assert!(!editor.is_open(), "editor still open after plugin stop");
        assert!(editor.capture(&capture).is_err());
        drop(editor);
        let _ = std::fs::remove_file(&capture);
    }

    #[test]
    fn externally_preloaded_module_opens_editor_on_calling_ui_thread() {
        let _guard = lock_editor_tests();
        let bundle = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("bundled")
            .join("gain_gui_egui.vst3");
        let binary = bundle
            .join("Contents")
            .join("x86_64-win")
            .join("gain_gui_egui.vst3");
        if !binary.exists() {
            eprintln!("skipping preloaded editor test: '{}' not built", binary.display());
            return;
        }
        // Simulate a DAW that already mapped this module in-process (for example Ableton Live
        // having another direct instance of the same plugin on a track) and whose UI thread is
        // registered through the editor spawn callback.
        crate::editor::install_editor_ui_thread();
        // SAFETY: loading our own bundled test plugin is safe; the library stays alive until the
        // two instances and editors below have been released.
        let _external = unsafe { libloading::Library::new(&binary) }.expect("preload module");
        let mut first = Vst3Instance::load(&bundle).expect("load first instance on UI thread");
        first.configure(48_000.0, 512).expect("configure first");
        assert!(first.editor().is_some());

        let stop = Arc::new(AtomicBool::new(false));
        let loader_stop = Arc::clone(&stop);
        let loader_bundle = bundle.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let loader = std::thread::spawn(move || {
            crate::editor::install_editor_host_thread();
            let mut second = Vst3Instance::load(&loader_bundle).expect("load second instance");
            second.configure(48_000.0, 512).expect("configure second");
            let concrete = second.concrete_editor().expect("concrete editor");
            let editor = second.editor().expect("editor handle");
            tx.send((editor, concrete)).expect("send editor handle");
            while !loader_stop.load(Ordering::Acquire) {
                crate::editor::service_editor_host_thread();
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(second);
            crate::editor::uninstall_editor_host_thread();
        });
        let (editor, concrete) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("editor handle from loader thread");
        // Opening from the UI/calling thread must not deadlock even though the plugin instance
        // was created on the loader thread: the editor window is created on this thread because
        // the module was already loaded before our own LoadLibrary and this thread is the
        // registered DAW UI thread.
        editor.open().expect("open editor from UI thread");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !editor.is_open() && Instant::now() < deadline {
            // SAFETY: `msg` is writable; a null HWND pumps every message of the calling thread.
            unsafe {
                let mut msg: windows::Win32::UI::WindowsAndMessaging::MSG =
                    std::mem::zeroed();
                while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
                    &mut msg,
                    windows::Win32::Foundation::HWND(0),
                    0,
                    0,
                    windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                )
                .as_bool()
                {
                    let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
                }
            }
            if let Some(error) = editor.take_error() {
                panic!("preloaded editor failed to open: {error}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            editor.is_open(),
            "editor window should open on the calling UI thread"
        );
        let raw_hwnd = concrete.hwnd.load(Ordering::Acquire);
        assert_ne!(raw_hwnd, 0, "preloaded editor has no HWND");
        // SAFETY: `raw_hwnd` is the live top-level window opened above; GetCurrentThreadId has
        // no precondition.
        let window_thread = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                windows::Win32::Foundation::HWND(raw_hwnd),
                None,
            )
        };
        let calling_thread = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        assert_eq!(
            window_thread, calling_thread,
            "externally preloaded module editor must be created on the calling DAW UI thread"
        );
        editor.close();
        editor.wait_closed();
        assert!(!editor.is_open());
        drop(editor);
        stop.store(true, Ordering::Release);
        loader.join().expect("loader thread");
        drop(first);
        crate::editor::uninstall_editor_ui_thread();
    }

    #[test]
    fn externally_preloaded_module_without_daw_ui_thread_opens_editor_on_loader_thread() {
        let _guard = lock_editor_tests();
        let bundle = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("bundled")
            .join("gain_gui_egui.vst3");
        let binary = bundle
            .join("Contents")
            .join("x86_64-win")
            .join("gain_gui_egui.vst3");
        if !binary.exists() {
            eprintln!("skipping standalone preloaded editor test: '{}' not built", binary.display());
            return;
        }
        // Standalone case: the module is already mapped (for example reloaded after a buffer
        // size change with a shell that stays mapped) but no DAW UI thread is registered because
        // the standalone baseview loop only pumps messages for its main window. The editor must
        // stay on the loader host thread that pumps its messages, never on the calling thread.
        // SAFETY: loading our own bundled test plugin is safe.
        let _external = unsafe { libloading::Library::new(&binary) }.expect("preload module");
        let stop = Arc::new(AtomicBool::new(false));
        let loader_stop = Arc::clone(&stop);
        let loader_bundle = bundle.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let loader = std::thread::spawn(move || {
            crate::editor::install_editor_host_thread();
            let loader_tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
            let mut plugin =
                Vst3Instance::load(&loader_bundle).expect("load instance on loader thread");
            plugin.configure(48_000.0, 512).expect("configure instance");
            let concrete = plugin.concrete_editor().expect("concrete editor");
            let editor = plugin.editor().expect("editor handle");
            tx.send((editor, concrete, loader_tid))
                .expect("send editor handle");
            while !loader_stop.load(Ordering::Acquire) {
                crate::editor::service_editor_host_thread();
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(plugin);
            crate::editor::uninstall_editor_host_thread();
        });
        let (editor, concrete, loader_tid) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("editor handle from loader thread");
        editor.open().expect("open editor from standalone UI thread");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !editor.is_open() && Instant::now() < deadline {
            if let Some(error) = editor.take_error() {
                panic!("standalone preloaded editor failed to open: {error}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            editor.is_open(),
            "editor window should open through the loader host thread"
        );
        let raw_hwnd = concrete.hwnd.load(Ordering::Acquire);
        assert_ne!(raw_hwnd, 0, "standalone preloaded editor has no HWND");
        // SAFETY: `raw_hwnd` is the live top-level window opened above.
        let window_thread = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                windows::Win32::Foundation::HWND(raw_hwnd),
                None,
            )
        };
        assert_eq!(
            window_thread, loader_tid,
            "without a registered DAW UI thread the editor must be created on the loader thread"
        );
        editor.close();
        editor.wait_closed();
        assert!(!editor.is_open());
        drop(editor);
        stop.store(true, Ordering::Release);
        loader.join().expect("loader thread");
    }
}
