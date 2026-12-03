//! Compositor state, protocol delegates, GLES render loop, and DMA-BUF export.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant};

use calloop::channel::Channel;
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction};
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Format, Fourcc, Modifier};
use smithay::backend::egl::context::{ContextPriority, GlAttributes, PixelFormatRequirements};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::{Element, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::{draw_render_elements, on_commit_buffer_handler};
use smithay::backend::renderer::{Bind, Color32F, Frame, ImportDma, Renderer};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_output, delegate_seat,
    delegate_shm, delegate_viewporter, delegate_xdg_shell, delegate_xwayland_shell,
};
use smithay::utils::{Logical, Physical, Point, Rectangle, Serial, Size, Transform};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_surface_tree_downward, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceAttributes, TraversalAction,
};
use smithay::wayland::dmabuf::{
    DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState,
    ImportNotifier,
};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{ResizeEdge, WmWindowProperty, X11Surface, X11Wm, XwmHandler, XwmId};
use smithay::xwayland::{XWayland, XWaylandEvent};

use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::hid::HidEvent;
use cellwarp_telemetry::LatencyHistogram;

use crate::compositor::focus::FocusTarget;
use crate::compositor::output_mgmt::OutputManagementState;
use crate::compositor::{
    AppliedMode, CompositorCommand, CompositorError, HeadlessCompositorConfig, SessionStatus,
    SlotBusy, StartupInfo,
};
use crate::{FrameSink, OutputFrame, OutputPlane};

/// Output name advertised to Wayland and `wlr-output-management` clients.
pub const OUTPUT_NAME: &str = "CELLWARP-1";

/// `DRM_FORMAT_XRGB8888` as a little-endian fourcc.
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
/// `DRM_FORMAT_XRGB2101010` (HDR10 output: BT.2020 primaries, PQ-encoded).
const DRM_FORMAT_XRGB2101010: u32 = u32::from_le_bytes(*b"XR30");

/// Per-client data attached to every Wayland client of this compositor.
pub struct ClientState {
    compositor_state: CompositorClientState,
    live_clients: Arc<AtomicUsize>,
}

impl ClientState {
    fn new(live_clients: Arc<AtomicUsize>) -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            live_clients,
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}

    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.live_clients.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One exportable GBM render target kept alive for the swapchain's lifetime.
pub(crate) struct Slot {
    dmabuf: Dmabuf,
    #[allow(dead_code)]
    buffer: GbmBuffer,
    busy: SlotBusy,
    stride: u32,
    offset: u32,
    size: u32,
    modifier: u64,
}

/// Headless compositor application state.
pub struct HeadlessState {
    pub(crate) display_handle: smithay::reexports::wayland_server::DisplayHandle,
    pub(crate) compositor_state: CompositorState,
    pub(crate) xdg_shell_state: XdgShellState,
    pub(crate) shm_state: ShmState,
    pub(crate) seat_state: SeatState<Self>,
    pub(crate) data_device_state: DataDeviceState,
    pub(crate) xwayland_shell_state: XWaylandShellState,
    #[allow(dead_code)]
    pub(crate) viewporter_state: ViewporterState,
    pub(crate) dmabuf_state: DmabufState,
    pub(crate) color: crate::compositor::color::ColorState,
    pub(crate) output: Output,
    pub(crate) seat: Seat<Self>,
    pub(crate) renderer: GlesRenderer,
    pub(crate) allocator: GbmAllocator<File>,
    pub(crate) slots: Vec<Slot>,
    pub(crate) sink: Arc<dyn FrameSink>,
    pub(crate) status: SessionStatus,
    pub(crate) toplevels: Vec<ToplevelSurface>,
    pub(crate) popups: Vec<(PopupSurface, Point<i32, Physical>)>,
    pub(crate) x11_surfaces: Vec<X11Surface>,
    pub(crate) x11_wm: Option<X11Wm>,
    pub(crate) x11_display: Option<u32>,
    pub(crate) output_manager: OutputManagementState,
    pub(crate) mode: VirtualOutputMode,
    pub(crate) applied: AppliedMode,
    pub(crate) swapchain_depth: usize,
    pub(crate) start: Instant,
    pub(crate) serial: Serial,
    pub(crate) cursor: Point<f64, Logical>,
    pub(crate) signal: Option<LoopSignal>,
    pub(crate) running: bool,
    pub(crate) live_clients: Arc<AtomicUsize>,
    pub(crate) clients_connected: u64,
    pub(crate) mode_changes: u32,
    pub(crate) hid_events: u64,
    pub(crate) frames_rendered: u64,
    pub(crate) frames_dropped: u64,
    pub(crate) frames_published: u64,
    pub(crate) elements: usize,
    pub(crate) render_hist: LatencyHistogram,
    pub(crate) next_tick: Instant,
    /// Block on the GPU after every frame (test/debug only; adds latency).
    pub(crate) gpu_sync_readback: bool,
    /// Last periodic status log (debug observability for headless runs).
    pub(crate) last_status_log: Instant,
    /// Surface commits from session apps (about one per frame they draw).
    pub(crate) commits: u64,
    /// `commits` and time at the last app-rate log.
    pub(crate) rate_log: (u64, Instant),
}

impl HeadlessState {
    fn sync_status(&mut self) {
        let mut inner = self.status.0.lock().expect("status mutex");
        inner.toplevels = self.toplevels.len() + self.x11_surfaces.len();
        inner.output_width = self.applied.width;
        inner.output_height = self.applied.height;
        inner.refresh_mhz = self.applied.refresh_mhz;
        inner.mode_changes = self.mode_changes;
        inner.x11_display = self.x11_display;
        inner.hid_events = self.hid_events;
        inner.frames_rendered = self.frames_rendered;
        inner.frames_dropped = self.frames_dropped;
        inner.frames_published = self.frames_published;
        inner.elements = self.elements;
        inner.clients_connected = self.clients_connected;
        inner.clients = self.live_clients.load(Ordering::Acquire);
        if self.frames_rendered <= 16 || self.frames_rendered.is_multiple_of(8) {
            inner.render_p50_us = self.render_hist.p50();
            inner.render_p95_us = self.render_hist.p95();
            inner.render_p99_us = self.render_hist.p99();
            inner.render_max_us = self.render_hist.max();
        }
        inner.running = self.running;
    }

    fn tick_serial(&mut self) -> Serial {
        let next = u32::from(self.serial).wrapping_add(1);
        self.serial = Serial::from(next);
        self.serial
    }

    fn output_mode(&self) -> OutputMode {
        OutputMode {
            size: Size::from((self.applied.width as i32, self.applied.height as i32)),
            refresh: self.applied.refresh_mhz as i32,
        }
    }

    /// Re-allocate the swapchain for a new output size.
    fn reallocate_swapchain(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.slots.clear();
        let fourcc = if self.color.is_hdr() { Fourcc::Xrgb2101010 } else { Fourcc::Xrgb8888 };
        for _ in 0..self.swapchain_depth.max(2) {
            let buffer = self
                .allocator
                .create_buffer(width, height, fourcc, &[Modifier::Linear])
                .map_err(|e| format!("gbm_bo allocation failed: {e}"))?;
            let dmabuf = buffer
                .export()
                .map_err(|e| format!("dmabuf export failed: {e}"))?;
            let stride = dmabuf.strides().next().unwrap_or(width * 4);
            let offset = dmabuf.offsets().next().unwrap_or(0);
            self.slots.push(Slot {
                dmabuf,
                buffer,
                busy: SlotBusy::default(),
                stride,
                offset,
                size: stride.saturating_mul(height),
                modifier: u64::from(Modifier::Linear),
            });
        }
        Ok(())
    }

    /// Apply a new virtual output mode (resize + re-clock) and notify clients.
    fn apply_mode(&mut self, mode: VirtualOutputMode) -> Result<AppliedMode, String> {
        mode.validate().map_err(|e| e.to_string())?;
        let (width, height) = mode.encoded_dimensions();
        self.reallocate_swapchain(u32::from(width), u32::from(height))?;

        self.mode = mode;
        self.applied = AppliedMode {
            width,
            height,
            refresh_mhz: mode.refresh_mhz,
        };
        self.mode_changes += 1;

        let output_mode = self.output_mode();
        self.output.set_preferred(output_mode);
        self.output.change_current_state(
            Some(output_mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some(Point::from((0, 0))),
        );
        self.output_manager.notify_mode(self.applied);
        self.notify_toplevels();
        self.cursor = Point::from((
            (self.applied.width as f64) / 2.0,
            (self.applied.height as f64) / 2.0,
        ));
        self.sync_status();
        tracing::info!(
            width,
            height,
            refresh_mhz = mode.refresh_mhz,
            nominal_width = mode.width,
            nominal_height = mode.height,
            overscan_pct = mode.overscan_pct,
            "virtual output mode applied"
        );
        Ok(self.applied)
    }

    /// Re-send fullscreen configure events matching the current output size.
    fn notify_toplevels(&self) {
        let size = Size::from((self.applied.width as i32, self.applied.height as i32));
        for toplevel in &self.toplevels {
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Activated);
                if state.states.contains(xdg_toplevel::State::Fullscreen) {
                    state.size = Some(size);
                }
            });
            toplevel.send_pending_configure();
        }
        for window in &self.x11_surfaces {
            if window.alive() && !window.is_override_redirect() {
                let _ = window.configure(Rectangle::new(Point::from((0, 0)), size));
            }
        }
    }

    /// Topmost input target: X11 windows win when present because Xwayland needs
    /// its `X11Surface` focus target to receive `SetInputFocus`, but a mapped
    /// Wayland popup takes precedence. Override-redirect X11 windows are skipped.
    fn topmost_focus(&self) -> Option<FocusTarget> {
        if let Some((popup, _)) = self.popups.last() {
            return Some(FocusTarget::Wayland(popup.wl_surface().clone()));
        }
        if let Some(window) = self
            .x11_surfaces
            .iter()
            .rev()
            .find(|window| window.alive() && !window.is_override_redirect())
        {
            return Some(FocusTarget::X11(window.clone()));
        }
        if let Some(toplevel) = self.toplevels.last() {
            return Some(FocusTarget::Wayland(toplevel.wl_surface().clone()));
        }
        None
    }

    /// The window under `point` in stacking order (what a click there hits).
    /// Popups win; X11 windows are hit-tested newest-first; a Wayland
    /// toplevel fills the output.
    fn window_under(&self, point: Point<f64, Logical>) -> Option<FocusTarget> {
        if let Some((popup, _)) = self.popups.last() {
            return Some(FocusTarget::Wayland(popup.wl_surface().clone()));
        }
        if let Some(window) = self.x11_surfaces.iter().rev().find(|window| {
            window.alive() && !window.is_override_redirect() && window.geometry().to_f64().contains(point)
        }) {
            return Some(FocusTarget::X11(window.clone()));
        }
        self.toplevels
            .last()
            .map(|toplevel| FocusTarget::Wayland(toplevel.wl_surface().clone()))
            .or_else(|| self.topmost_focus())
    }

    /// Whether a newly mapped X11 window is a dialog to show at its own size,
    /// centred, rather than a game window to fill the output: dialog-ish
    /// window types, transients, and anything well under the output's size
    /// (launchers' prompts, e.g. Nexus's cloud-save conflict box, are plain
    /// "normal" windows of a few hundred pixels).
    fn is_dialog(&self, window: &X11Surface) -> bool {
        use smithay::xwayland::xwm::WmWindowType as T;
        if window.is_transient_for().is_some() {
            return true;
        }
        if matches!(
            window.window_type(),
            Some(T::Dialog | T::Utility | T::Splash | T::Notification | T::Toolbar)
        ) {
            return true;
        }
        // Size only counts once a game window fills the output: the first
        // window of a session is the game even if it starts small.
        let game_present = self
            .x11_surfaces
            .iter()
            .any(|w| w != window && w.alive() && !w.is_override_redirect() && w.is_fullscreen());
        let size = window.geometry().size;
        let (out_w, out_h) = (i32::from(self.applied.width), i32::from(self.applied.height));
        game_present && size.w > 0 && size.h > 0 && size.w * 4 < out_w * 3 && size.h * 4 < out_h * 3
    }

    /// Centre `size` on the output (clamped to it).
    fn centred(&self, size: Size<i32, Logical>) -> Rectangle<i32, Logical> {
        let (out_w, out_h) = (i32::from(self.applied.width), i32::from(self.applied.height));
        let size = Size::from((size.w.clamp(1, out_w), size.h.clamp(1, out_h)));
        Rectangle::new(Point::from(((out_w - size.w) / 2, (out_h - size.h) / 2)), size)
    }

    /// Move an X11 window to the top of the stack (render order and focus).
    fn raise_x11(&mut self, window: &X11Surface) {
        if let Some(pos) = self.x11_surfaces.iter().position(|w| w == window) {
            let w = self.x11_surfaces.remove(pos);
            self.x11_surfaces.push(w);
        }
        if let Some(wm) = self.x11_wm.as_mut() {
            let _ = wm.raise_window(window);
        }
    }

    /// Synchronize keyboard focus to [`Self::topmost_focus`].
    fn refresh_keyboard_focus(&mut self) {
        let target = self.topmost_focus();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus() != target {
            let serial = self.tick_serial();
            keyboard.set_focus(self, target, serial);
        }
    }

    /// Render one frame into a free swapchain slot and publish it to the sink.
    fn render_frame(&mut self) {
        let Some(index) = self.slots.iter().position(|slot| !slot.busy.is_busy()) else {
            self.frames_dropped += 1;
            self.sync_status();
            return;
        };

        let size = Size::from((self.applied.width as i32, self.applied.height as i32));
        let damage = [Rectangle::from_size(size)];

        // `draw_render_elements` takes elements front-most first (it skips
        // anything hidden behind earlier opaque elements), so walk the
        // stacking order top-down: popups, then X11 windows newest-first, then
        // Wayland toplevels newest-first. Oldest-first put the game above a
        // dialog it spawned (a launcher's cloud-save prompt stayed invisible
        // while holding keyboard focus).
        let mut elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> = Vec::new();
        for (popup, location) in self.popups.iter().rev() {
            elements.extend(render_elements_from_surface_tree(
                &mut self.renderer,
                popup.wl_surface(),
                (location.x, location.y),
                1.0,
                1.0,
                Kind::Unspecified,
            ));
        }
        for window in self.x11_surfaces.iter().rev() {
            if let Some(surface) = window.wl_surface() {
                let location = window.geometry().loc;
                elements.extend(render_elements_from_surface_tree(
                    &mut self.renderer,
                    &surface,
                    (location.x, location.y),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                ));
            }
        }
        for toplevel in self.toplevels.iter().rev() {
            elements.extend(render_elements_from_surface_tree(
                &mut self.renderer,
                toplevel.wl_surface(),
                (0, 0),
                1.0,
                1.0,
                Kind::Unspecified,
            ));
        }

        self.elements = elements.len();
        let roots: Vec<WlSurface> = self
            .popups
            .iter()
            .map(|(p, _)| p.wl_surface().clone())
            .chain(self.x11_surfaces.iter().filter_map(|w| w.wl_surface()))
            .chain(self.toplevels.iter().map(|t| t.wl_surface().clone()))
            .collect();
        let by_id = self.color.selections_for(&roots);
        let default_sel = self.color.selection(&crate::compositor::color::ImageDesc::srgb());
        let selections: Vec<_> = elements
            .iter()
            .map(|e| by_id.get(e.id()).cloned().unwrap_or_else(|| default_sel.clone()))
            .collect();
        let frame_fourcc = if self.color.is_hdr() { DRM_FORMAT_XRGB2101010 } else { DRM_FORMAT_XRGB8888 };
        let slot = &mut self.slots[index];
        let render_start_mono_us = cellwarp_telemetry::monotonic_us();
        let render_start = Instant::now();
        {
            let mut target = match self.renderer.bind(&mut slot.dmabuf) {
                Ok(target) => target,
                Err(e) => {
                    tracing::warn!("failed to bind compositor render target: {e}");
                    return;
                }
            };
            let mut frame = match self.renderer.render(&mut target, size, Transform::Normal) {
                Ok(frame) => frame,
                Err(e) => {
                    tracing::warn!("failed to begin compositor frame: {e}");
                    return;
                }
            };
            if let Err(e) = frame.clear(Color32F::new(0.02, 0.02, 0.03, 1.0), &damage) {
                tracing::warn!("failed to clear compositor frame: {e}");
                return;
            }
            // Colour-convert each surface to the output (SDR sRGB or HDR10
            // PQ). The shader override is per frame, so draw consecutive runs
            // of elements sharing a conversion, back-most run first; each run
            // still gets smithay's front-to-back occlusion culling.
            let mut start = 0;
            let mut runs = Vec::new();
            for i in 1..=elements.len() {
                if i == elements.len() || selections[i] != selections[start] {
                    runs.push(start..i);
                    start = i;
                }
            }
            for run in runs.into_iter().rev() {
                match selections[run.start].as_ref().and_then(|sel| self.color.program_for(sel)) {
                    Some((program, uniforms)) => frame.override_default_tex_program(program, uniforms),
                    None => frame.clear_tex_program_override(),
                }
                if let Err(e) = draw_render_elements(&mut frame, 1.0, &elements[run], &damage) {
                    tracing::warn!("failed to draw compositor scene: {e}");
                    return;
                }
            }
            frame.clear_tex_program_override();
            match frame.finish() {
                Ok(sync) => {
                    // Production stays asynchronous (implicit dma-buf fencing
                    // orders VAAPI import). Only instrumentation drains the GPU so
                    // tests can read pixels back deterministically.
                    if self.gpu_sync_readback {
                        if let Err(e) = self.renderer.wait(&sync) {
                            tracing::debug!("compositor GPU sync failed: {e}");
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to finish compositor frame: {e}");
                    return;
                }
            }
        }
        let render_duration = render_start.elapsed();
        self.render_hist.record(render_duration.as_micros() as u64);

        if !slot.busy.take() {
            // Another frame is still in flight in this slot; drop this one.
            self.frames_dropped += 1;
            self.sync_status();
            return;
        }

        let mut planes = Vec::with_capacity(1);
        for fd in slot.dmabuf.handles() {
            match rustix::io::dup(fd) {
                Ok(owned) => planes.push(OutputPlane::new(owned, slot.offset, slot.stride, slot.size)),
                Err(e) => {
                    tracing::warn!("failed to duplicate compositor DMA-BUF: {e}");
                    slot.busy.release();
                    return;
                }
            }
        }

        let busy = slot.busy.clone();
        let output_frame = OutputFrame::new(
            u32::from(self.applied.width),
            u32::from(self.applied.height),
            frame_fourcc,
            slot.modifier,
            planes,
            Instant::now(),
            Some(Box::new(move || busy.release())),
        )
        .with_timing(render_start_mono_us, render_duration);

        self.frames_rendered += 1;
        if self.sink.submit(output_frame) {
            self.frames_published += 1;
        }
        self.send_frame_callbacks();
        self.sync_status();
    }

    /// Deliver `wl_surface.frame` callbacks now that a frame was presented.
    fn send_frame_callbacks(&mut self) {
        let time = self.start.elapsed().as_millis() as u32;
        let surfaces: Vec<WlSurface> = self
            .toplevels
            .iter()
            .map(|t| t.wl_surface().clone())
            .chain(self.popups.iter().map(|(p, _)| p.wl_surface().clone()))
            .chain(self.x11_surfaces.iter().filter_map(|w| w.wl_surface()))
            .collect();
        for surface in surfaces {
            with_surface_tree_downward(
                &surface,
                (),
                |_, _, &()| TraversalAction::DoChildren(()),
                |_surface, states, &()| {
                    for callback in states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .drain(..)
                    {
                        callback.done(time);
                    }
                },
                |_, _, &()| true,
            );
        }
    }

    /// Inject raw HID events into this compositor's private seat.
    /// Where `target`'s surface sits in output space (X11 windows report their
    /// own geometry; Wayland toplevels are placed at the origin).
    fn surface_origin(target: &FocusTarget) -> Point<f64, Logical> {
        match target {
            FocusTarget::X11(window) => window.geometry().loc.to_f64(),
            FocusTarget::Wayland(_) => Point::from((0.0, 0.0)),
        }
    }

    fn inject_hid(&mut self, events: &[HidEvent]) {
        let focus = self.topmost_focus();
        let time = self.start.elapsed().as_millis() as u32;
        let mut injected = 0u64;

        for event in events {
            match event.ev_type {
                cellwarp_protocol::hid::EV_KEY => {
                    if event.value == 2 {
                        continue;
                    }
                    let pressed = event.value != 0;
                    let is_pointer_button = event.code >= 0x110 && event.code <= 0x11f;
                    if is_pointer_button {
                        if pressed {
                            if let Some(target) = self.window_under(self.cursor) {
                                // Click-to-focus: give the clicked window the keyboard (and
                                // raise it) when it doesn't have it, so a game that lost
                                // focus to a dialog gets it back. A click on the already
                                // focused window leaves focus alone: bouncing it out and back
                                // in made Control open its pause menu on every tap.
                                if let Some(keyboard) = self.seat.get_keyboard() {
                                    if keyboard.current_focus().as_ref() != Some(&target) {
                                        if let FocusTarget::X11(window) = &target {
                                            self.raise_x11(&window.clone());
                                        }
                                        let serial = self.tick_serial();
                                        keyboard.set_focus(self, Some(target.clone()), serial);
                                    }
                                }
                                // Make sure the pointer is over the window before the press.
                                if let Some(pointer) = self.seat.get_pointer() {
                                    let serial = self.tick_serial();
                                    let location = self.cursor;
                                    let origin = Self::surface_origin(&target);
                                    pointer.motion(
                                        self,
                                        Some((target, origin)),
                                        &MotionEvent {
                                            location,
                                            serial,
                                            time,
                                        },
                                    );
                                }
                            }
                        }
                        if let Some(pointer) = self.seat.get_pointer() {
                            let serial = self.tick_serial();
                            pointer.button(
                                self,
                                &ButtonEvent {
                                    serial,
                                    time,
                                    button: u32::from(event.code),
                                    state: if pressed {
                                        ButtonState::Pressed
                                    } else {
                                        ButtonState::Released
                                    },
                                },
                            );
                            pointer.frame(self);
                            injected += 1;
                        }
                    } else if let Some(keyboard) = self.seat.get_keyboard() {
                        if let Some(target) = &focus {
                            if keyboard.current_focus().as_ref() != Some(target) {
                                let serial = self.tick_serial();
                                keyboard.set_focus(self, Some(target.clone()), serial);
                            }
                        }
                        let serial = self.tick_serial();
                        keyboard.input::<(), _>(
                            self,
                            Keycode::new(u32::from(event.code) + 8),
                            if pressed {
                                KeyState::Pressed
                            } else {
                                KeyState::Released
                            },
                            serial,
                            time,
                            |_, _, _| FilterResult::Forward,
                        );
                        injected += 1;
                    }
                }
                cellwarp_protocol::hid::EV_REL => {
                    let mut pointer_moved = false;
                    match event.code {
                        cellwarp_protocol::hid::rel::X => {
                            self.cursor.x += f64::from(event.value);
                            pointer_moved = true;
                            injected += 1;
                        }
                        cellwarp_protocol::hid::rel::Y => {
                            self.cursor.y += f64::from(event.value);
                            pointer_moved = true;
                            injected += 1;
                        }
                        cellwarp_protocol::hid::rel::WHEEL => {
                            if let Some(pointer) = self.seat.get_pointer() {
                                let step = f64::from(event.value) / 10.0;
                                let frame = AxisFrame::new(time)
                                    .source(AxisSource::Wheel)
                                    .value(Axis::Vertical, step)
                                    .v120(Axis::Vertical, event.value * 12);
                                pointer.axis(self, frame);
                                pointer.frame(self);
                                injected += 1;
                            }
                        }
                        cellwarp_protocol::hid::rel::HWHEEL => {
                            if let Some(pointer) = self.seat.get_pointer() {
                                let step = f64::from(event.value) / 10.0;
                                let frame = AxisFrame::new(time)
                                    .source(AxisSource::Wheel)
                                    .value(Axis::Horizontal, step);
                                pointer.axis(self, frame);
                                pointer.frame(self);
                                injected += 1;
                            }
                        }
                        _ => {}
                    }
                    if pointer_moved {
                        // Clamp the virtual cursor to the output.
                        self.cursor.x = self
                            .cursor
                            .x
                            .clamp(0.0, f64::from(self.applied.width.saturating_sub(1)));
                        self.cursor.y = self
                            .cursor
                            .y
                            .clamp(0.0, f64::from(self.applied.height.saturating_sub(1)));
                        if let Some(pointer) = self.seat.get_pointer() {
                            if let Some(target) = self.window_under(self.cursor) {
                                let serial = self.tick_serial();
                                let location = self.cursor;
                                // The focus tuple takes the *surface's* position; passing
                                // the cursor here put every click at the window's (0,0).
                                let origin = Self::surface_origin(&target);
                                pointer.motion(
                                    self,
                                    Some((target, origin)),
                                    &MotionEvent {
                                        location,
                                        serial,
                                        time,
                                    },
                                );
                                pointer.frame(self);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if injected > 0 {
            self.hid_events += injected;
            self.sync_status();
        }
    }

    fn on_command(&mut self, command: CompositorCommand) {
        match command {
            CompositorCommand::SetMode { mode, reply } => {
                let _ = reply.send(self.apply_mode(mode));
            }
            CompositorCommand::InjectHid(events) => self.inject_hid(&events),
            CompositorCommand::SetColorMode { hdr, sdr_white_nits, peak_nits, reply } => {
                let result = if hdr && !self.color.hdr_capable() {
                    Err("HDR is unavailable: the colour conversion shader did not compile".to_string())
                } else if self.color.set_output(hdr, sdr_white_nits, peak_nits) {
                    tracing::info!(hdr, sdr_white_nits, peak_nits, "virtual output colour mode changed");
                    self.reallocate_swapchain(u32::from(self.applied.width), u32::from(self.applied.height))
                        .map(|_| self.color.is_hdr())
                } else {
                    Ok(self.color.is_hdr())
                };
                let _ = reply.send(result);
            }
            CompositorCommand::Stop => {
                self.running = false;
                self.sync_status();
                if let Some(signal) = &self.signal {
                    signal.stop();
                }
            }
        }
    }

    /// Every 10 s, log how fast the session's apps are actually drawing (the
    /// compositor itself runs at a fixed rate, so its frame count says nothing
    /// about the game) next to GPU load: tells "game is slow" from "stream is".
    fn log_app_rate(&mut self) {
        let (last_commits, since) = self.rate_log;
        let elapsed = since.elapsed();
        if elapsed < Duration::from_secs(10) {
            return;
        }
        self.rate_log = (self.commits, Instant::now());
        if self.toplevels.is_empty() && self.x11_surfaces.is_empty() {
            return;
        }
        let rate = (self.commits - last_commits) as f64 / elapsed.as_secs_f64();
        let gpu_busy_pct = std::fs::read_to_string("/sys/class/drm/renderD128/device/gpu_busy_percent")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok());
        let focused = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .map(|f| match f {
                FocusTarget::X11(w) => format!("x11 {:?}", w.title()),
                FocusTarget::Wayland(_) => "wayland".to_string(),
            });
        tracing::info!(
            app_commits_per_s = format_args!("{rate:.1}"),
            gpu_busy_pct = ?gpu_busy_pct,
            windows = self.toplevels.len() + self.x11_surfaces.len(),
            focused = ?focused,
            "session app draw rate"
        );
    }

    fn on_tick(&mut self) -> TimeoutAction {
        self.render_frame();
        self.log_app_rate();
        if self.last_status_log.elapsed() >= Duration::from_secs(2) {
            self.last_status_log = Instant::now();
            tracing::debug!(
                toplevels = self.toplevels.len() + self.x11_surfaces.len(),
                x11_windows = self.x11_surfaces.len(),
                elements = self.elements,
                frames = self.frames_rendered,
                dropped = self.frames_dropped,
                clients = self.live_clients.load(Ordering::Acquire),
                hid_events = self.hid_events,
                x11_display = ?self.x11_display,
                "headless session status"
            );
        }
        let refresh = u64::from(self.applied.refresh_mhz.max(1_000));
        let period = Duration::from_nanos(1_000_000_000_000 / refresh);
        self.next_tick += period;
        let now = Instant::now();
        if self.next_tick <= now {
            self.next_tick = now + period;
        }
        TimeoutAction::ToInstant(self.next_tick)
    }
}

impl BufferHandler for HeadlessState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl CompositorHandler for HeadlessState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            &state.compositor_state
        } else if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            &state.compositor_state
        } else {
            panic!("unknown client data type")
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        self.commits += 1;
        on_commit_buffer_handler::<Self>(surface);
        crate::compositor::color::on_commit(surface);
    }
}

impl ShmHandler for HeadlessState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl OutputHandler for HeadlessState {
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

impl SeatHandler for HeadlessState {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = FocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, focused: Option<&FocusTarget>) {
        let target = match focused {
            Some(FocusTarget::X11(window)) => format!("x11 {:?} ({})", window.title(), window.class()),
            Some(FocusTarget::Wayland(_)) => "wayland".to_string(),
            None => "none".to_string(),
        };
        tracing::info!(%target, "session keyboard focus changed");
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
}

impl XdgShellHandler for HeadlessState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let size = Size::from((self.applied.width as i32, self.applied.height as i32));
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Activated);
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some(size);
        });
        surface.send_configure();
        let serial = self.serial;
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(
                self,
                Some(FocusTarget::Wayland(surface.wl_surface().clone())),
                serial,
            );
        }
        self.toplevels.push(surface);
        self.sync_status();
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geometry = positioner.get_geometry();
        surface.with_pending_state(|state| {
            state.geometry = geometry;
        });
        let _ = surface.send_configure();
        self.popups
            .push((surface, Point::from((geometry.loc.x, geometry.loc.y))));
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        let geometry = positioner.get_geometry();
        surface.with_pending_state(|state| {
            state.geometry = geometry;
        });
        surface.send_repositioned(token);
        let _ = surface.send_configure();
        if let Some(entry) = self.popups.iter_mut().find(|(popup, _)| *popup == surface) {
            entry.1 = Point::from((geometry.loc.x, geometry.loc.y));
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        let size = Size::from((self.applied.width as i32, self.applied.height as i32));
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some(size);
        });
        surface.send_configure();
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
        });
        surface.send_configure();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.toplevels.retain(|existing| *existing != surface);
        self.refresh_keyboard_focus();
        self.sync_status();
    }
}

impl ClientDndGrabHandler for HeadlessState {}

impl ServerDndGrabHandler for HeadlessState {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

impl SelectionHandler for HeadlessState {
    type SelectionUserData = ();
}

impl DataDeviceHandler for HeadlessState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl DmabufHandler for HeadlessState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        match self.renderer.import_dmabuf(&dmabuf, None) {
            Ok(_texture) => {
                let _ = notifier.successful::<Self>();
            }
            Err(e) => {
                tracing::debug!("client dmabuf import rejected: {e}");
                notifier.failed();
            }
        }
    }

    fn new_surface_feedback(
        &mut self,
        _surface: &WlSurface,
        _global: &DmabufGlobal,
    ) -> Option<DmabufFeedback> {
        None
    }
}

impl XWaylandShellHandler for HeadlessState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        if surface.is_override_redirect() {
            return;
        }
        let Some(target) = self.topmost_focus() else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus().as_ref() == Some(&FocusTarget::X11(surface)) {
            // Surface was focused before its wl_surface existed; re-enter so
            // `X11Surface::enter` also delivers `wl_keyboard.enter` to Xwayland.
            let serial = self.tick_serial();
            keyboard.set_focus(self, None, serial);
            let serial = self.tick_serial();
            keyboard.set_focus(self, Some(target), serial);
        } else {
            self.refresh_keyboard_focus();
        }
    }
}

impl XwmHandler for HeadlessState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.x11_wm
            .as_mut()
            .expect("xwm state requested without a window manager")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if self.is_dialog(&window) {
            let rect = self.centred(window.geometry().size);
            let _ = window.set_activated(true);
            let _ = window.configure(rect);
            tracing::info!(title = %window.title(), w = rect.size.w, h = rect.size.h, "mapped dialog window at its own size");
        } else {
            let size = Size::from((self.applied.width as i32, self.applied.height as i32));
            let _ = window.set_fullscreen(true);
            let _ = window.set_activated(true);
            let _ = window.configure(Rectangle::new(Point::from((0, 0)), size));
        }
        let _ = window.set_mapped(true);
        self.x11_surfaces.retain(|existing| *existing != window);
        self.x11_surfaces.push(window);
        self.refresh_keyboard_focus();
        self.sync_status();
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.x11_surfaces.retain(|existing| *existing != window);
        self.x11_surfaces.push(window);
        self.sync_status();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.x11_surfaces.retain(|existing| *existing != window);
        self.refresh_keyboard_focus();
        self.sync_status();
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.x11_surfaces.retain(|existing| *existing != window);
        self.refresh_keyboard_focus();
        self.sync_status();
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<smithay::xwayland::xwm::Reorder>,
    ) {
        if window.is_mapped() && !window.is_fullscreen() {
            // A dialog: honour its size, keep it centred.
            let current = window.geometry().size;
            let size = Size::from((
                w.map_or(current.w, |v| v as i32),
                h.map_or(current.h, |v| v as i32),
            ));
            let _ = window.configure(self.centred(size));
            return;
        }
        let size = Size::from((
            w.map_or(self.applied.width as i32, |v| v as i32),
            h.map_or(self.applied.height as i32, |v| v as i32),
        ));
        let _ = window.configure(Rectangle::new(Point::from((0, 0)), size));
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        _above: Option<smithay::xwayland::xwm::X11Window>,
    ) {
    }

    fn property_notify(&mut self, _xwm: XwmId, _window: X11Surface, _property: WmWindowProperty) {}

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let size = Size::from((self.applied.width as i32, self.applied.height as i32));
        let _ = window.set_fullscreen(true);
        let _ = window.configure(Rectangle::new(Point::from((0, 0)), size));
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        // Games are kept fullscreen; a dialog that asks stays at its size.
        if self.is_dialog(&window) {
            let _ = window.set_fullscreen(false);
            let _ = window.configure(self.centred(window.geometry().size));
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _resize_edge: ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}
}

delegate_xdg_shell!(HeadlessState);
delegate_compositor!(HeadlessState);
delegate_shm!(HeadlessState);
delegate_seat!(HeadlessState);
delegate_data_device!(HeadlessState);
delegate_output!(HeadlessState);
delegate_dmabuf!(HeadlessState);
delegate_viewporter!(HeadlessState);
delegate_xwayland_shell!(HeadlessState);

/// Build the GLES renderer and GBM device for a DRM render node.
fn create_renderer(
    drm_device: &Path,
) -> Result<(GlesRenderer, GbmAllocator<File>), CompositorError> {
    let open = |purpose: &str| {
        File::options()
            .read(true)
            .write(true)
            .open(drm_device)
            .map_err(|e| {
                CompositorError::Renderer(format!(
                    "failed to open {} for {purpose}: {e}",
                    drm_device.display()
                ))
            })
    };
    // Two independent GBM devices on the same render node: one owns the EGL
    // display, the other allocates exportable scanout buffers. They share the
    // same DRM fd target, so buffers allocated by one are importable by the other.
    let egl_gbm = GbmDevice::new(open("EGL")?)
        .map_err(|e| CompositorError::Renderer(format!("gbm_create_device(EGL) failed: {e}")))?;
    let alloc_gbm = GbmDevice::new(open("allocation")?)
        .map_err(|e| CompositorError::Renderer(format!("gbm_create_device(alloc) failed: {e}")))?;
    let allocator =
        GbmAllocator::new(alloc_gbm, GbmBufferFlags::RENDERING | GbmBufferFlags::LINEAR);
    // SAFETY: the EGL display takes ownership of the GBM device handle.
    let egl_display = unsafe { EGLDisplay::new(egl_gbm) }
        .map_err(|e| CompositorError::Renderer(format!("EGL display creation failed: {e}")))?;
    let gl_attrs = GlAttributes {
        version: (3, 0),
        profile: None,
        debug: false,
        vsync: false,
    };
    // High GPU scheduling priority (EGL_IMG_context_priority) so the session
    // compositor is not stuck behind desktop/game GFX work (Phase 6 saw
    // ~10-15 ms stalls from desktop contention). amdgpu may refuse HIGH without
    // CAP_SYS_NICE, and the hint may be silently ignored; fall back to default.
    let context = match EGLContext::new_with_config_and_priority(
        &egl_display,
        gl_attrs,
        PixelFormatRequirements::_8_bit(),
        ContextPriority::High,
    ) {
        Ok(ctx) => {
            tracing::info!("headless compositor EGL context requested with HIGH priority");
            ctx
        }
        Err(e) => {
            tracing::warn!("high-priority EGL context unavailable ({e}); using default priority");
            EGLContext::new_with_config(&egl_display, gl_attrs, PixelFormatRequirements::_8_bit())
                .map_err(|e| CompositorError::Renderer(format!("EGL context creation failed: {e}")))?
        }
    };
    let renderer = unsafe { GlesRenderer::new(context) }
        .map_err(|e| CompositorError::Renderer(format!("GLES renderer creation failed: {e}")))?;
    Ok((renderer, allocator))
}

/// Entry point for the compositor thread.
pub fn run_compositor(
    config: HeadlessCompositorConfig,
    socket_path: PathBuf,
    sink: Arc<dyn FrameSink>,
    status: SessionStatus,
    command_rx: Channel<CompositorCommand>,
    ready_tx: std_mpsc::SyncSender<Result<StartupInfo, String>>,
) -> Result<(), CompositorError> {
    let mut display: Display<HeadlessState> = Display::new()
        .map_err(|e| CompositorError::Startup(format!("failed to create Wayland display: {e}")))?;
    let dh = display.handle();

    let (mut renderer, allocator) = create_renderer(&config.drm_device)?;
    let color = crate::compositor::color::ColorState::new(&dh, &mut renderer);

    let compositor_state = CompositorState::new::<HeadlessState>(&dh);
    let xdg_shell_state = XdgShellState::new::<HeadlessState>(&dh);
    let shm_state = ShmState::new::<HeadlessState>(
        &dh,
        vec![wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888],
    );
    let mut seat_state = SeatState::new();
    let data_device_state = DataDeviceState::new::<HeadlessState>(&dh);
    let xwayland_shell_state = XWaylandShellState::new::<HeadlessState>(&dh);
    let viewporter_state = ViewporterState::new::<HeadlessState>(&dh);
    let mut dmabuf_state = DmabufState::new();
    // Advertise every dmabuf format/modifier the GLES renderer can import, with
    // v4 default feedback. Xwayland only enables DRI3 (required for Vulkan/D3D12
    // presentation of Proton titles) when the compositor exposes dmabuf feedback,
    // so a hand-written linear-only list would leave GDK games unable to present.
    let dmabuf_formats: Vec<Format> = renderer.dmabuf_formats().iter().copied().collect();
    let main_device = std::fs::metadata(&config.drm_device)
        .map_err(|e| {
            CompositorError::Renderer(format!(
                "failed to stat render node {}: {e}",
                config.drm_device.display()
            ))
        })?
        .rdev() as libc::dev_t;
    let dmabuf_feedback = DmabufFeedbackBuilder::new(main_device, dmabuf_formats)
        .build()
        .map_err(|e| CompositorError::Renderer(format!("failed to build dmabuf feedback: {e}")))?;
    let dmabuf_global =
        dmabuf_state.create_global_with_default_feedback::<HeadlessState>(&dh, &dmabuf_feedback);

    let mut seat = seat_state.new_wl_seat(&dh, "cellwarp-seat");
    seat.add_keyboard(XkbConfig::default(), 200, 25)
        .map_err(|e| CompositorError::Startup(format!("failed to add keyboard: {e}")))?;
    seat.add_pointer();

    let applied_dimensions = config.mode.encoded_dimensions();
    let applied = AppliedMode {
        width: applied_dimensions.0,
        height: applied_dimensions.1,
        refresh_mhz: config.mode.refresh_mhz,
    };

    let output = Output::new(
        OUTPUT_NAME.to_string(),
        PhysicalProperties {
            size: Size::from((applied.width as i32 * 254 / 960, applied.height as i32 * 254 / 960)),
            subpixel: Subpixel::Unknown,
            make: "CellWarp".to_string(),
            model: "Headless Virtual Display".to_string(),
        },
    );
    let output_mode = OutputMode {
        size: Size::from((applied.width as i32, applied.height as i32)),
        refresh: applied.refresh_mhz as i32,
    };
    output.set_preferred(output_mode);
    output.change_current_state(
        Some(output_mode),
        Some(Transform::Normal),
        Some(Scale::Integer(1)),
        Some(Point::from((0, 0))),
    );
    output.create_global::<HeadlessState>(&dh);
    let output_manager = OutputManagementState::new(&dh);

    let listener = ListeningSocket::bind_absolute(socket_path.clone()).map_err(|e| {
        CompositorError::Socket {
            path: socket_path.display().to_string(),
            message: e.to_string(),
        }
    })?;

    let live_clients = Arc::new(AtomicUsize::new(0));
    let mut state = HeadlessState {
        display_handle: dh.clone(),
        compositor_state,
        xdg_shell_state,
        shm_state,
        seat_state,
        data_device_state,
        xwayland_shell_state,
        viewporter_state,
        dmabuf_state,
        color,
        output,
        seat,
        renderer,
        allocator,
        slots: Vec::new(),
        sink,
        status: status.clone(),
        toplevels: Vec::new(),
        popups: Vec::new(),
        x11_surfaces: Vec::new(),
        x11_wm: None,
        x11_display: None,
        output_manager,
        mode: config.mode,
        applied,
        swapchain_depth: config.swapchain_depth.max(2),
        start: Instant::now(),
        serial: Serial::from(0u32),
        cursor: Point::from((
            f64::from(applied.width) / 2.0,
            f64::from(applied.height) / 2.0,
        )),
        signal: None,
        running: true,
        live_clients: live_clients.clone(),
        clients_connected: 0,
        mode_changes: 0,
        hid_events: 0,
        frames_rendered: 0,
        frames_dropped: 0,
        frames_published: 0,
        elements: 0,
        render_hist: LatencyHistogram::new(),
        next_tick: Instant::now(),
        gpu_sync_readback: std::env::var_os("CELLWARP_COMPOSITOR_GPU_SYNC").is_some(),
        last_status_log: Instant::now(),
        commits: 0,
        rate_log: (0, Instant::now()),
    };
    state
        .reallocate_swapchain(u32::from(applied.width), u32::from(applied.height))
        .map_err(CompositorError::Renderer)?;

    let mut event_loop: EventLoop<'static, HeadlessState> = EventLoop::try_new()
        .map_err(|e| CompositorError::Startup(format!("failed to create event loop: {e}")))?;
    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    state.signal = Some(signal.clone());

    // Wayland socket accept loop.
    let socket_source = Generic::new(listener, Interest::READ, Mode::Level);
    handle
        .insert_source(socket_source, |_, metadata, state: &mut HeadlessState| {
            let listener = unsafe { metadata.get_mut() };
            loop {
                match listener.accept() {
                    Ok(Some(stream)) => {
                        match state.display_handle.insert_client(
                            stream,
                            Arc::new(ClientState::new(state.live_clients.clone())),
                        ) {
                            Ok(_client) => {
                                state.clients_connected += 1;
                                state.live_clients.fetch_add(1, Ordering::AcqRel);
                                state.sync_status();
                            }
                            Err(e) => tracing::warn!("failed to insert Wayland client: {e}"),
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("Wayland accept failed: {e}");
                        break;
                    }
                }
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| CompositorError::Startup(format!("failed to register socket source: {e}")))?;

    // Control channel (mode changes, HID injection, shutdown).
    handle
        .insert_source(command_rx, |event, _, state: &mut HeadlessState| {
            if let calloop::channel::Event::Msg(command) = event {
                state.on_command(command);
            }
        })
        .map_err(|e| CompositorError::Startup(format!("failed to register command source: {e}")))?;

    // Frame clock.
    handle
        .insert_source(Timer::from_deadline(Instant::now()), |_, _, state: &mut HeadlessState| {
            state.on_tick()
        })
        .map_err(|e| CompositorError::Startup(format!("failed to register frame timer: {e}")))?;

    // Optional Xwayland server for X11-only titles.
    if config.enable_xwayland {
        match XWayland::spawn(
            &dh,
            config.x11_display,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            false,
            Stdio::null(),
            Stdio::null(),
            |_| {},
        ) {
            Ok((xwayland, client)) => {
                state.x11_display = Some(xwayland.display_number());
                let wm_handle = handle.clone();
                handle
                    .insert_source(
                        xwayland,
                        move |event, _, state: &mut HeadlessState| match event {
                            XWaylandEvent::Ready {
                                x11_socket,
                                display_number,
                            } => {
                                state.x11_display = Some(display_number);
                                match X11Wm::start_wm(
                                    wm_handle.clone(),
                                    x11_socket,
                                    client.clone(),
                                ) {
                                    Ok(wm) => {
                                        state.x11_wm = Some(wm);
                                        tracing::info!(display_number, "Xwayland window manager ready");
                                    }
                                    Err(e) => tracing::error!("failed to start Xwayland WM: {e}"),
                                }
                                state.sync_status();
                            }
                            XWaylandEvent::Error => {
                                tracing::error!("Xwayland failed to start");
                            }
                        },
                    )
                    .map_err(|e| {
                        CompositorError::Startup(format!("failed to register Xwayland source: {e}"))
                    })?;
            }
            Err(e) => {
                tracing::warn!("Xwayland unavailable, continuing Wayland-only: {e}");
            }
        }
    }

    state.sync_status();
    let startup = StartupInfo {
        mode: applied,
        x11_display: state.x11_display,
        hdr_capable: state.color.hdr_capable(),
    };
    if ready_tx.send(Ok(startup)).is_err() {
        return Err(CompositorError::Startup(
            "compositor handle was dropped during startup".to_string(),
        ));
    }
    let _ = dmabuf_global;

    tracing::info!(
        socket = %socket_path.display(),
        width = applied.width,
        height = applied.height,
        refresh_mhz = applied.refresh_mhz,
        x11_display = ?state.x11_display,
        "headless compositor running"
    );

    let loop_result = event_loop.run(None, &mut state, |state: &mut HeadlessState| {
        if let Err(e) = display.dispatch_clients(state) {
            tracing::warn!("Wayland client dispatch failed: {e}");
        }
        state.color.flush_deferred();
        if let Err(e) = display.flush_clients() {
            tracing::warn!("Wayland client flush failed: {e}");
        }
    });
    if let Err(e) = loop_result {
        tracing::error!("compositor event loop error: {e}");
    }

    state.running = false;
    state.sync_status();
    // Dropping the state closes the listener and all client connections.
    drop(state);
    let _ = signal;
    Ok(())
}
