//! Local egui editor backend for nih-plug, based on `egui-baseview` with its `wgpu` renderer.
//!
//! Replaces `nih_plug_egui` so the host editor renders through `wgpu` (Direct3D 12 / Vulkan on
//! Windows, Vulkan on Linux) instead of a fixed OpenGL 3.2 context. Textures (font atlas, plugin
//! thumbnails) and per-frame vertex/index buffers live in GPU memory (VRAM), GPU vendor selection
//! is automatic and cross-vendor, and presentation is synchronized to the display (vsync).
//!
//! The editor also requests a repaint on every window tick so the UI refresh runs continuously
//! (60 fps on a 60 Hz display) rather than only when an animated module is visible.

use baseview::{PhySize, Size, WindowOpenOptions, WindowScalePolicy};
use crossbeam::atomic::AtomicCell;
use egui_baseview::{EguiWindow, GraphicsConfig};
use nih_plug::params::persist::PersistentField;
use nih_plug::prelude::{Editor, GuiContext, ParamSetter, ParentWindowHandle};
use parking_lot::RwLock;
use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use egui_baseview::egui;

mod resizable_window {
    //! Resizable window wrapper for the egui editor (corner drag through the plugin API).

    use egui_baseview::egui::emath::GuiRounding;
    use egui_baseview::egui::{InnerResponse, UiBuilder};

    use super::egui::{pos2, CentralPanel, Context, Id, Rect, Response, Sense, Ui, Vec2};
    use super::EguiState;

    /// Adds a corner to the plugin window that can be dragged in order to resize it.
    /// Resizing happens through the plugin API, hence a custom implementation is needed.
    pub struct ResizableWindow {
        id: Id,
        min_size: Vec2,
    }

    impl ResizableWindow {
        pub fn new(id_source: impl std::hash::Hash) -> Self {
            Self {
                id: Id::new(id_source),
                min_size: Vec2::splat(16.0),
            }
        }

        /// Won't shrink to smaller than this
        #[inline]
        pub fn min_size(mut self, min_size: impl Into<Vec2>) -> Self {
            self.min_size = min_size.into();
            self
        }

        pub fn show<R>(
            self,
            context: &Context,
            egui_state: &EguiState,
            add_contents: impl FnOnce(&mut Ui) -> R,
        ) -> InnerResponse<R> {
            CentralPanel::default().show(context, move |ui| {
                let ui_rect = ui.clip_rect();
                let mut content_ui =
                    ui.new_child(UiBuilder::new().max_rect(ui_rect).layout(*ui.layout()));

                let ret = add_contents(&mut content_ui);

                let corner_size = Vec2::splat(ui.visuals().resize_corner_size);
                let corner_rect = Rect::from_min_size(ui_rect.max - corner_size, corner_size);

                let corner_response =
                    ui.interact(corner_rect, self.id.with("corner"), Sense::drag());

                if let Some(pointer_pos) = corner_response.interact_pointer_pos() {
                    let desired_size = (pointer_pos - ui_rect.min
                        + 0.5 * corner_response.rect.size())
                    .max(self.min_size);

                    if corner_response.dragged() {
                        egui_state.set_requested_size((
                            desired_size.x.round() as u32,
                            desired_size.y.round() as u32,
                        ));
                    }
                }

                paint_resize_corner(&content_ui, &corner_response);

                ret
            })
        }
    }

    pub fn paint_resize_corner(ui: &Ui, response: &Response) {
        let stroke = ui.style().interact(response).fg_stroke;

        let painter = ui.painter();
        let rect = response.rect.translate(-Vec2::splat(2.0)); // move away from the corner
        let cp = rect.max.round_to_pixels(painter.pixels_per_point());

        let mut w = 2.0;

        while w <= rect.width() && w <= rect.height() {
            painter.line_segment([pos2(cp.x - w, cp.y), pos2(cp.x, cp.y - w)], stroke);
            w += 4.0;
        }
    }
}

pub use resizable_window::ResizableWindow;

/// State for the editor window (size persisted with the plugin state, like `nih_plug_egui`'s
/// `EguiState` so existing sessions keep their editor size).
#[derive(Debug, Serialize, Deserialize)]
pub struct EguiState {
    /// The window's size in logical pixels before applying `scale_factor`.
    #[serde(with = "nih_plug::params::persist::serialize_atomic_cell")]
    size: AtomicCell<(u32, u32)>,

    /// The new size of the window, if it was requested to resize by the GUI.
    #[serde(skip)]
    requested_size: AtomicCell<Option<(u32, u32)>>,

    /// Whether the editor's window is currently open.
    #[serde(skip)]
    open: AtomicBool,
}

impl<'a> PersistentField<'a, EguiState> for Arc<EguiState> {
    fn set(&self, new_value: EguiState) {
        self.size.store(new_value.size.load());
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&EguiState) -> R,
    {
        f(self)
    }
}

impl EguiState {
    /// Initialize the editor state. The window size is in logical pixels, before DPI scaling.
    pub fn from_size(width: u32, height: u32) -> Arc<EguiState> {
        Arc::new(EguiState {
            size: AtomicCell::new((width, height)),
            requested_size: Default::default(),
            open: AtomicBool::new(false),
        })
    }

    /// Returns a `(width, height)` pair for the current size of the GUI in logical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size.load()
    }

    /// Whether the GUI is currently visible.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Set the new size that will be used to resize the window if the host allows.
    pub(crate) fn set_requested_size(&self, new_size: (u32, u32)) {
        self.requested_size.store(Some(new_size));
    }
}

/// Adapts nih-plug's parent window handle to `raw-window-handle` 0.5 (used by baseview).
struct ParentWindowHandleAdapter(ParentWindowHandle);

unsafe impl HasRawWindowHandle for ParentWindowHandleAdapter {
    fn raw_window_handle(&self) -> RawWindowHandle {
        match self.0 {
            ParentWindowHandle::X11Window(window) => {
                let mut handle = raw_window_handle::XcbWindowHandle::empty();
                handle.window = window;
                RawWindowHandle::Xcb(handle)
            }
            ParentWindowHandle::AppKitNsView(ns_view) => {
                let mut handle = raw_window_handle::AppKitWindowHandle::empty();
                handle.ns_view = ns_view;
                RawWindowHandle::AppKit(handle)
            }
            ParentWindowHandle::Win32Hwnd(hwnd) => {
                let mut handle = raw_window_handle::Win32WindowHandle::empty();
                handle.hwnd = hwnd;
                RawWindowHandle::Win32(handle)
            }
        }
    }
}

type BuildCallback<T> = Arc<dyn Fn(&egui::Context, &mut T) + 'static + Send + Sync>;
type UpdateCallback<T> = Arc<dyn Fn(&egui::Context, &ParamSetter, &mut T) + 'static + Send + Sync>;

/// An [`Editor`] implementation backed by our local `egui-baseview` wgpu renderer.
pub struct EguiEditor<T> {
    egui_state: Arc<EguiState>,
    /// The plugin's UI state, kept alive across editor openings.
    user_state: Arc<RwLock<T>>,
    /// Called once when the editor is created.
    build: BuildCallback<T>,
    /// Called on every UI frame.
    update: UpdateCallback<T>,
    /// Scaling factor reported by the host, if any.
    scaling_factor: AtomicCell<Option<f32>>,
}

impl<T> Editor for EguiEditor<T>
where
    T: 'static + Send + Sync,
{
    fn spawn(
        &self,
        parent: ParentWindowHandle,
        context: Arc<dyn GuiContext>,
    ) -> Box<dyn std::any::Any + Send> {
        let build = self.build.clone();
        let update = self.update.clone();
        let state = self.user_state.clone();
        let egui_state = self.egui_state.clone();

        let (unscaled_width, unscaled_height) = self.egui_state.size();
        let scaling_factor = self.scaling_factor.load();
        let window = EguiWindow::open_parented(
            &ParentWindowHandleAdapter(parent),
            WindowOpenOptions {
                title: String::from("egui window"),
                // Baseview applies the DPI scaling itself.
                size: Size::new(unscaled_width as f64, unscaled_height as f64),
                scale: scaling_factor
                    .map(|factor| WindowScalePolicy::ScaleFactor(factor as f64))
                    .unwrap_or(WindowScalePolicy::SystemScaleFactor),
            },
            GraphicsConfig {
                // egui already antialiases its shapes; dithering adds per-pixel work for a barely
                // visible effect on this flat dark palette.
                dithering: false,
                ..GraphicsConfig::default()
            },
            state,
            move |egui_ctx, _queue, state| {
                let state = &mut *state;
                // A panic inside the UI code must not unwind through baseview's Win32 window
                // procedure (`extern "system"`), which would abort the host DAW. Log and keep
                // the editor alive; the next tick retries with a fresh frame.
                let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    build(egui_ctx, &mut state.write());
                }));
                if built.is_err() {
                    nih_plug::log::error!("AllTogetherPlugin: UI build panicked");
                }
            },
            move |egui_ctx, queue, state| {
                let state = &mut *state;
                let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let setter = ParamSetter::new(context.as_ref());

                    // Resize the native window when the in-app resize corner requested a new size.
                    // Keep `requested_size` visible while asking the host: nih-plug calls
                    // `Editor::size()` synchronously inside `request_resize()` and must receive
                    // the new size, not the previous one.
                    if let Some(new_size) = egui_state.requested_size.load() {
                        let accepted = context.request_resize();
                        egui_state.requested_size.store(None);
                        if accepted {
                            // `requested_size` and `EguiState::size` are logical points, while
                            // baseview's `Queue::resize` takes physical pixels.
                            let scale = egui_ctx.pixels_per_point();
                            let physical_width =
                                (new_size.0 as f32 * scale).round().max(1.0) as u32;
                            let physical_height =
                                (new_size.1 as f32 * scale).round().max(1.0) as u32;
                            queue.resize(PhySize::new(physical_width, physical_height));
                            egui_ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                egui::Vec2::new(new_size.0 as f32, new_size.1 as f32),
                            ));
                            egui_state.size.store(new_size);
                        }
                    }

                    // Do not force a redraw on every tick: egui requests repaints on input events
                    // and the UI update requests continuous 60 fps frames only while something is
                    // moving (animated modules, meters, drags, loaders). When idle the GPU is not
                    // woken up, which keeps its usage near zero instead of redrawing a static
                    // window.
                    (update)(egui_ctx, &setter, &mut state.write());
                }));
                if rendered.is_err() {
                    nih_plug::log::error!("AllTogetherPlugin: UI update panicked; frame skipped");
                }
            },
        );

        self.egui_state.open.store(true, Ordering::Release);
        Box::new(EguiEditorHandle {
            egui_state: self.egui_state.clone(),
            window,
        })
    }

    /// Size of the editor window.
    fn size(&self) -> (u32, u32) {
        let new_size = self.egui_state.requested_size.load();
        if let Some(new_size) = new_size {
            new_size
        } else {
            self.egui_state.size()
        }
    }

    fn set_scale_factor(&self, factor: f32) -> bool {
        if self.egui_state.is_open() {
            return false;
        }
        self.scaling_factor.store(Some(factor));
        true
    }

    fn param_value_changed(&self, _id: &str, _normalized_value: f32) {
        // The editor already repaints continuously.
    }

    fn param_modulation_changed(&self, _id: &str, _modulation_offset: f32) {}

    fn param_values_changed(&self) {}
}

struct EguiEditorHandle {
    egui_state: Arc<EguiState>,
    window: baseview::WindowHandle,
}

// The window handle contains raw pointers but only talks to the parented baseview window.
unsafe impl Send for EguiEditorHandle {}

impl Drop for EguiEditorHandle {
    fn drop(&mut self) {
        self.egui_state.open.store(false, Ordering::Release);
        self.window.close();
    }
}

/// Create an [`Editor`] instance using egui. See `nih_plug_egui::create_egui_editor`.
pub fn create_egui_editor<T, B, U>(
    egui_state: Arc<EguiState>,
    user_state: T,
    build: B,
    update: U,
) -> Option<Box<dyn Editor>>
where
    T: 'static + Send + Sync,
    B: Fn(&egui::Context, &mut T) + 'static + Send + Sync,
    U: Fn(&egui::Context, &ParamSetter, &mut T) + 'static + Send + Sync,
{
    Some(Box::new(EguiEditor {
        egui_state,
        user_state: Arc::new(RwLock::new(user_state)),
        build: Arc::new(build),
        update: Arc::new(update),
        #[cfg(target_os = "macos")]
        scaling_factor: AtomicCell::new(None),
        #[cfg(not(target_os = "macos"))]
        scaling_factor: AtomicCell::new(Some(1.0)),
    }))
}
