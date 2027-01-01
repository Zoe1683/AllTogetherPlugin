//! CLAP plugin editor window: `clap_plugin_gui` embedded in a floating Win32 window.
//!
//! When an editor host thread is installed (the loader thread in the host plugin), the window
//! and all CLAP GUI calls (`create`, `set_parent`, `show`, `set_size`, `hide`, `destroy`) run on
//! that single host thread (which also pumps Win32 messages). In tests/standalone tools without
//! a host thread, a dedicated UI thread is spawned instead. Never runs on the audio thread.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use clack_extensions::gui::{GuiApiType, GuiConfiguration, GuiSize, PluginGui, Window};
use clack_host::prelude::*;

use crate::editor::{
    current_editor_host_queue, AttachView, EditorHostQueue, HostedWindow, WindowView,
};
use crate::error::{HostError, Result};
use crate::i18n::tr;
use crate::tr_fmt;
use crate::instance::PluginEditor;

use super::host::ClapMain;

/// Initial window size used for the first `CreateWindowExW` (hidden until the view reports its
/// own size through `clap_plugin_gui.get_size`).
const DEFAULT_WIDTH: i32 = 480;
const DEFAULT_HEIGHT: i32 = 320;

/// Shared handle to a CLAP plugin's editor window.
pub(crate) struct ClapEditor {
    main: Arc<ClapMain>,
    /// Raw `HWND` slot shared with `ClapHostControl` and the GUI callbacks.
    hwnd: Arc<AtomicIsize>,
    name: String,
    state: Arc<Mutex<EditorState>>,
    /// Notified whenever `EditorState::attaching` becomes false so `shutdown()` can wait for
    /// an in-flight GUI creation/attachment before the plugin instance is destroyed.
    attach_done: Arc<Condvar>,
    terminated: Arc<AtomicBool>,
    gui_queue: Option<Arc<EditorHostQueue>>,
}

struct EditorState {
    window: Option<HostedWindow>,
    opening: bool,
    /// True while an open task is actually creating/attaching the plugin GUI (or spawning the
    /// dedicated window thread). `shutdown()` waits until this is false before the plugin is
    /// destroyed so no GUI call can run after teardown.
    attaching: bool,
    /// True when `opening` is a task queued on `gui_queue`.
    opening_queued: bool,
    /// Set by close()/wait_closed() so an open task queued on the editor host thread cancels
    /// instead of creating an orphan window after the editor was closed.
    close_requested: bool,
    pending_error: Option<String>,
}

/// View attached to the floating window while it is open. The plugin's own window is embedded
/// as a child of the floating window by `clap_plugin_gui.set_parent`.
struct ClapWindowView {
    main: Arc<ClapMain>,
}

impl ClapWindowView {
    /// Runs `f` on the plugin's GUI extension and main-thread handle while holding the instance
    /// mutex. Does nothing if the plugin instance has already been released.
    fn with_gui<R>(
        &self,
        f: impl FnOnce(&PluginGui, PluginMainThreadHandle<'_>) -> R,
    ) -> Option<R> {
        let mut guard = self.main.lock();
        let plugin = guard.as_mut()?;
        let gui: PluginGui = {
            let shared = plugin.plugin_shared_handle();
            shared.get_extension::<PluginGui>()
        }?;
        let handle = plugin.plugin_handle();
        Some(f(&gui, handle))
    }
}

impl WindowView for ClapWindowView {
    fn on_resize(&mut self, width: i32, height: i32) {
        let size = GuiSize {
            width: width.max(1) as u32,
            height: height.max(1) as u32,
        };
        self.with_gui(|gui, handle| {
            if gui.can_resize(&handle) {
                let _ = gui.set_size(&handle, size);
            }
        });
    }

    fn detach(self: Box<Self>) {
        self.with_gui(|gui, handle| {
            let _ = gui.hide(&handle);
            gui.destroy(&handle);
        });
    }
}

fn lock_editor_state(state: &Mutex<EditorState>) -> MutexGuard<'_, EditorState> {
    // A poisoned mutex only means a previous editor call panicked; the window handle is still
    // usable and this code never runs on the audio thread.
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn make_clap_attach(main: Arc<ClapMain>) -> AttachView {
    Box::new(move |hwnd| {
        // Runs on the window's owner thread. The whole GUI lifecycle stays on the thread that
        // owns the parent window and pumps its messages.
        let mut guard = main.lock();
        let plugin = guard
            .as_mut()
            .ok_or_else(|| tr("the hosted plugin is unloaded", "le plugin hébergé est déchargé").to_string())?;
        let gui: PluginGui = {
            let shared = plugin.plugin_shared_handle();
            shared.get_extension::<PluginGui>()
        }
        .ok_or_else(|| tr("this plugin has no editor", "ce plugin n'a pas d'interface").to_string())?;
        let handle = plugin.plugin_handle();
        let config = GuiConfiguration {
            api_type: GuiApiType::WIN32,
            is_floating: false,
        };
        if !gui.is_api_supported(&handle, config) {
            return Err(
                tr("the plugin editor does not support Windows HWND windows", "l'interface du plugin n'accepte pas les fenêtres HWND Windows").to_string(),
            );
        }
        gui.create(&handle, config)
            .map_err(|err| tr_fmt!("Could not create the CLAP editor: {err}", "Création de l'interface CLAP impossible : {err}"))?;
        if let Some(size) = gui.get_size(&handle) {
            let width = (size.width.clamp(1, 16384)) as i32;
            let height = (size.height.clamp(1, 16384)) as i32;
            // The window is still hidden; `create_hosted_window` reports the actual client size
            // to the view through `on_resize` right after this closure returns.
            let _ = crate::editor::resize_window_client(hwnd, width, height);
        }
        // SAFETY: `hwnd` is the live top-level window created on this thread and the plugin GUI
        // is destroyed before that window is destroyed (`detach`).
        let window = unsafe { Window::from_win32_hwnd(hwnd as *mut c_void) };
        // SAFETY: `window` stays valid for the lifetime of the plugin GUI (until `destroy`).
        if let Err(err) = unsafe { gui.set_parent(&handle, window) } {
            gui.destroy(&handle);
            return Err(tr_fmt!(
                "Could not embed the CLAP editor in the window: {err}",
                "Impossible d'imbriquer l'interface CLAP dans la fenêtre : {err}"
            ));
        }
        let _ = gui.show(&handle);
        Ok(Box::new(ClapWindowView {
            main: Arc::clone(&main),
        }) as Box<dyn WindowView>)
    })
}

impl ClapEditor {
    pub(crate) fn new(main: Arc<ClapMain>, hwnd: Arc<AtomicIsize>, name: String) -> Self {
        Self {
            main,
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
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, EditorState> {
        lock_editor_state(&self.state)
    }

    /// Marks the editor as unusable and waits for its window (and embedded plugin GUI) to be
    /// destroyed. Called before the plugin instance is released, on a non-audio thread.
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
    }
}

impl PluginEditor for ClapEditor {
    fn is_open(&self) -> bool {
        self.lock_state()
            .window
            .as_ref()
            .is_some_and(HostedWindow::is_open)
    }

    fn open(&self) -> Result<()> {
        if self.terminated.load(Ordering::Acquire) {
            return Err(HostError::InvalidState(tr("the hosted plugin is unloaded", "le plugin hébergé est déchargé")));
        }
        // A previous window may still be closing (after `close()`): wait for it so only one
        // window and one plugin GUI exist at a time. Never hold the state lock while joining.
        let previous = {
            let mut state = self.lock_state();
            if self.terminated.load(Ordering::Acquire) {
                return Err(HostError::InvalidState(tr("the hosted plugin is unloaded", "le plugin hébergé est déchargé")));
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
            return Err(HostError::InvalidState(tr("the hosted plugin is unloaded", "le plugin hébergé est déchargé")));
        }

        let title = format!("{} — AllTogetherPlugin", self.name);
        if let Some(queue) = &self.gui_queue {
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

            let main = Arc::clone(&self.main);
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
                    // for the GUI to be fully attached or destroyed before plugin teardown.
                    guard.attaching = true;
                }
                let attach = make_clap_attach(main);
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
                            // Hide/destroy the plugin GUI on this host thread before clearing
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
            return Ok(());
        }

        // Fallback for tools/tests without an installed editor host thread.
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

        let attach = make_clap_attach(Arc::clone(&self.main));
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

impl Drop for ClapEditor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clap::ClapInstance;
    use crate::instance::PluginInstance;
    use std::time::{Duration, Instant};

    #[test]
    fn clap_editor_opens_resizes_captures_and_closes_on_plugin_stop() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("bundled")
            .join("gain_gui_egui.clap");
        if !path.exists() {
            eprintln!("skipping CLAP editor test: '{}' not built", path.display());
            return;
        }
        let mut plugin = ClapInstance::load(&path).expect("load gain GUI CLAP");
        plugin.configure(48_000.0, 512).expect("configure");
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

        // Let the egui view paint its first frames before capturing.
        std::thread::sleep(Duration::from_millis(500));
        let capture = std::env::temp_dir().join(format!(
            "together-plugin-clap-editor-capture-{}.png",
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

        // Resizing the floating window (same helper as the GUI `request_resize` callback) must
        // resize the client area and reach the embedded view without crashing.
        let raw_hwnd = concrete.hwnd.load(Ordering::Acquire);
        assert_ne!(raw_hwnd, 0, "no HWND while the editor is open");
        assert!(crate::editor::resize_window_client(raw_hwnd, 420, 260));
        std::thread::sleep(Duration::from_millis(250));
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

        // Stopping the hosted plugin must destroy the plugin GUI and the floating window before
        // the CLAP instance is deactivated and released.
        plugin.stop();
        assert!(!editor.is_open(), "editor still open after plugin stop");
        assert!(editor.capture(&capture).is_err());
        drop(editor);
        let _ = std::fs::remove_file(&capture);
    }
}
