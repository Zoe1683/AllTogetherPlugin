//! CLAP host callbacks (`HostHandlers`) for the CLAP backend.
//!
//! The host side of the extensions the plugin may call is implemented here: `params`, `state`,
//! `latency`, `audio-ports` and `gui`. Callbacks that CLAP marks `[thread-safe]` only touch
//! atomics; main-thread callbacks only record flags. Nothing here allocates, locks or logs on the
//! audio thread, and the GUI callback only resizes the floating host window.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use clack_extensions::audio_ports::{AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl};
use clack_extensions::gui::{GuiSize, HostGui, HostGuiImpl};
use clack_extensions::latency::{HostLatency, HostLatencyImpl};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags,
};
use clack_extensions::state::{HostState, HostStateImpl};
use clack_host::host::HostError as ClackHostError;
use clack_host::prelude::*;

/// Shared state between the CLAP plugin instance, its host callbacks and its editor window.
pub(crate) struct ClapHostControl {
    /// Raw `HWND` of the floating editor window (`0` when closed), shared with the editor handle.
    pub(crate) hwnd: Arc<AtomicIsize>,
    callback_requested: Arc<AtomicBool>,
    pub(crate) latency_changed: Arc<AtomicBool>,
    params_rescanned: Arc<AtomicBool>,
    /// Lock-free flag set when the plugin requests a host restart (request_restart, parameter
    /// or audio port rescan). Polled by the loader thread without pausing audio first; the actual
    /// reconfiguration happens while the audio thread is parked.
    restart_flag: Arc<AtomicBool>,
}

impl ClapHostControl {
    pub(crate) fn new() -> Self {
        Self {
            hwnd: Arc::new(AtomicIsize::new(0)),
            callback_requested: Arc::new(AtomicBool::new(false)),
            latency_changed: Arc::new(AtomicBool::new(false)),
            params_rescanned: Arc::new(AtomicBool::new(false)),
            restart_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shared flag set by the plugin when it requests `on_main_thread` (serviced by the loader
    /// thread while audio is paused).
    pub(crate) fn callback_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.callback_requested)
    }

    /// Shared flag set when the plugin asks the host to rescan its parameter list.
    pub(crate) fn params_rescanned_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.params_rescanned)
    }

    /// Shared flag telling the loader that the plugin wants a restart / reconfiguration.
    pub(crate) fn restart_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.restart_flag)
    }
}

/// `[thread-safe]` host side of the CLAP callbacks.
#[derive(Clone)]
pub(crate) struct ClapHostShared {
    pub(crate) control: Arc<ClapHostControl>,
}

/// `[main-thread]` host side of the CLAP callbacks.
pub(crate) struct ClapHostMain {
    pub(crate) control: Arc<ClapHostControl>,
}

/// The CLAP plugin's `[main-thread]` instance, shared between the `ClapInstance` and its editor
/// handle.
///
/// `clack-host` marks `PluginInstance` as `!Send` because the generic main-thread handler is not
/// required to be `Send`. Here the handlers (`ClapHostShared`, `ClapHostMain`) only contain
/// atomics and an `Arc`, and every access goes through the mutex, from non-audio threads only:
/// the audio thread calls `process()` on the separate `StartedPluginAudioProcessor` stored in
/// `ClapInstance` and never locks this mutex.
pub(crate) struct ClapMain {
    plugin: Mutex<Option<PluginInstance<ClapHost>>>,
}

// SAFETY: see the type documentation: the instance is only accessed under the mutex on non-audio
// threads, and the handlers hold no thread-affine data.
unsafe impl Send for ClapMain {}
// SAFETY: same reasoning as `Send`; the mutex serializes all accesses.
unsafe impl Sync for ClapMain {}

impl ClapMain {
    pub(crate) fn new(plugin: PluginInstance<ClapHost>) -> Self {
        Self {
            plugin: Mutex::new(Some(plugin)),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Option<PluginInstance<ClapHost>>> {
        // A poisoned mutex only means a plugin callback panicked; the option is still usable.
        self.plugin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn take(&self) -> Option<PluginInstance<ClapHost>> {
        self.lock().take()
    }
}

/// Marker type tying the host handler types together for `clack-host`.
pub(crate) struct ClapHost;

impl HostHandlers for ClapHost {
    type Shared<'a> = ClapHostShared;
    type MainThread<'a> = ClapHostMain;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostParams>()
            .register::<HostState>()
            .register::<HostLatency>()
            .register::<HostAudioPorts>()
            .register::<HostGui>();
    }
}

impl<'a> SharedHandler<'a> for ClapHostShared {
    fn request_restart(&self) {
        self.control.restart_flag.store(true, Ordering::Release);
    }

    fn request_process(&self) {
        // The host processes whenever the DAW calls `process()`; there is no idle process
        // callback to schedule.
    }

    fn request_callback(&self) {
        self.control
            .callback_requested
            .store(true, Ordering::Release);
    }
}

impl<'a> MainThreadHandler<'a> for ClapHostMain {}

impl HostParamsImplShared for ClapHostShared {
    fn request_flush(&self) {
        // Parameter changes are already delivered as input events on the next block.
    }
}

impl HostParamsImplMainThread for ClapHostMain {
    fn rescan(&self, _flags: ParamRescanFlags) {
        self.control
            .params_rescanned
            .store(true, Ordering::Release);
        self.control.restart_flag.store(true, Ordering::Release);
    }

    fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl HostStateImpl for ClapHostMain {
    fn mark_dirty(&self) {}
}

impl HostLatencyImpl for ClapHostMain {
    fn changed(&self) {
        self.control.latency_changed.store(true, Ordering::Release);
    }
}

impl HostAudioPortsImpl for ClapHostMain {
    fn is_rescan_flag_supported(&self, _flag: AudioPortRescanFlags) -> bool {
        // Audio port layout stays fixed for the lifetime of a configured instance.
        false
    }

    fn rescan(&self, _flags: AudioPortRescanFlags) {
        self.control.restart_flag.store(true, Ordering::Release);
    }
}

impl HostGuiImpl for ClapHostShared {
    fn resize_hints_changed(&self) {}

    fn request_resize(&self, new_size: GuiSize) -> Result<(), ClackHostError> {
        let hwnd = self.control.hwnd.load(Ordering::Acquire);
        if hwnd == 0 {
            return Ok(());
        }
        let width = new_size.width.clamp(1, 16384) as i32;
        let height = new_size.height.clamp(1, 16384) as i32;
        // Called from the plugin's GUI thread (never the audio thread). The resize is posted to
        // the window's owner thread instead of running synchronously: `clap_plugin_gui.set_size`
        // may call this callback while the host holds the plugin instance mutex, and a synchronous
        // WM_SIZE would re-enter `on_resize` -> mutex deadlock.
        #[cfg(windows)]
        {
            if crate::editor::request_window_resize(hwnd, width, height) {
                Ok(())
            } else {
                Err(ClackHostError::Message(
                    "could not resize the hosted editor window",
                ))
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (hwnd, width, height);
            Err(ClackHostError::Message(
                "could not resize the hosted editor window",
            ))
        }
    }

    fn request_show(&self) -> Result<(), ClackHostError> {
        // The host window is shown as soon as the view is attached.
        Ok(())
    }

    fn request_hide(&self) -> Result<(), ClackHostError> {
        Ok(())
    }

    fn closed(&self, _was_destroyed: bool) {}
}
