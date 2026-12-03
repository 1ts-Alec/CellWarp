//! Embedded headless Wayland compositor (Smithay) whose output is handed to the
//! Phase 2 encoder as exportable GBM DMA-BUFs.
//!
//! Design notes:
//!
//! * The compositor renders with a GLES renderer bound to a **render node**
//!   (`/dev/dri/renderD128`). It never opens a card node, never takes DRM master,
//!   and never creates a libseat/libinput session, so the host's `seat0` is
//!   untouched by construction.
//! * Every rendered frame is a `DRM_FORMAT_XRGB8888` / `DRM_FORMAT_MOD_LINEAR`
//!   GBM buffer object. Its DMA-BUF is duplicated into the host's single-slot
//!   mailbox, so the only copies between compositor and encoder are GPU
//!   operations inside VAAPI VPP (no CPU readback, ever).
//! * Three swapchain slots are recycled through `AtomicBool` busy flags; the
//!   release callback on [`crate::OutputFrame`] returns a slot to the pool.
//! * `zwlr_output_manager_v1` is served so `wlr-randr` (and future clients) can
//!   observe the virtual output and its mode changes.

pub mod color;
mod focus;
mod output_mgmt;
mod state;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::hid::HidEvent;
use thiserror::Error;

use crate::isolation::SessionRuntime;
use crate::FrameSink;

/// Errors raised while starting or driving the headless compositor.
#[derive(Debug, Error)]
pub enum CompositorError {
    #[error("session runtime I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to initialize the headless GPU renderer: {0}")]
    Renderer(String),

    #[error("failed to bind Wayland socket `{path}`: {message}")]
    Socket { path: String, message: String },

    #[error("compositor thread failed to start: {0}")]
    Startup(String),

    #[error("rejected virtual output mode: {0}")]
    InvalidMode(String),

    #[error("compositor is not running")]
    Stopped,
}

/// A mode the compositor actually applied to its virtual output.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AppliedMode {
    /// Encoded (overscan-expanded) output width.
    pub width: u16,
    /// Encoded (overscan-expanded) output height.
    pub height: u16,
    /// Output refresh rate in millihertz.
    pub refresh_mhz: u32,
}

/// Startup configuration for a headless compositor instance.
#[derive(Clone, Debug)]
pub struct HeadlessCompositorConfig {
    /// Initial virtual output mode (nominal size + overscan + refresh).
    pub mode: VirtualOutputMode,
    /// DRM render node used for GBM allocation and GLES rendering.
    pub drm_device: PathBuf,
    /// Enable the per-session Xwayland server (`DISPLAY`).
    pub enable_xwayland: bool,
    /// Preferred X11 display number (Xwayland may pick another if busy).
    pub x11_display: Option<u32>,
    /// Swapchain depth (2 keeps latency lowest, 3 tolerates slow encoders).
    pub swapchain_depth: usize,
}

impl Default for HeadlessCompositorConfig {
    fn default() -> Self {
        Self {
            mode: VirtualOutputMode::default(),
            drm_device: PathBuf::from("/dev/dri/renderD128"),
            enable_xwayland: true,
            x11_display: None,
            swapchain_depth: 3,
        }
    }
}

/// Commands accepted by a running compositor thread.
pub enum CompositorCommand {
    /// Resize (and optionally re-clock) the virtual output.
    SetMode {
        mode: VirtualOutputMode,
        reply: std_mpsc::SyncSender<Result<AppliedMode, String>>,
    },
    /// Inject raw keyboard/pointer events into the compositor's own seat.
    InjectHid(Vec<HidEvent>),
    /// Switch the virtual output between SDR (sRGB, `XRGB8888` frames) and
    /// HDR10 (BT.2020 + PQ, `XRGB2101010` frames). Replies with the HDR state
    /// actually applied.
    SetColorMode {
        hdr: bool,
        sdr_white_nits: f32,
        peak_nits: f32,
        reply: std_mpsc::SyncSender<Result<bool, String>>,
    },
    /// Shut the event loop down.
    Stop,
}

/// Live counters exported for telemetry and end-to-end tests.
#[derive(Default)]
struct StatusInner {
    frames_rendered: u64,
    frames_dropped: u64,
    frames_published: u64,
    mode_changes: u32,
    clients_connected: u64,
    clients: usize,
    toplevels: usize,
    elements: usize,
    hid_events: u64,
    output_width: u16,
    output_height: u16,
    refresh_mhz: u32,
    x11_display: Option<u32>,
    render_p50_us: u64,
    render_p95_us: u64,
    render_p99_us: u64,
    render_max_us: u64,
    running: bool,
    last_error: Option<String>,
}

/// Shared, cheaply cloneable snapshot source for compositor state.
#[derive(Clone, Default)]
pub struct SessionStatus(Arc<Mutex<StatusInner>>);

/// Point-in-time view of a headless session's activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStatusSnapshot {
    /// Frames fully rendered and handed to the encoder sink.
    pub frames_rendered: u64,
    /// Render ticks skipped because every swapchain slot was still in flight.
    pub frames_dropped: u64,
    /// Frames accepted by the sink (equals `frames_rendered` when never busy).
    pub frames_published: u64,
    /// Number of applied virtual output mode changes.
    pub mode_changes: u32,
    /// Wayland clients accepted so far.
    pub clients_connected: u64,
    /// Wayland clients currently connected.
    pub clients: usize,
    /// Mapped toplevels currently in the scene.
    pub toplevels: usize,
    /// Surface render elements drawn in the most recent frame.
    pub elements: usize,
    /// Raw HID events injected into the headless seat.
    pub hid_events: u64,
    /// Current encoded output width.
    pub output_width: u16,
    /// Current encoded output height.
    pub output_height: u16,
    /// Current output refresh in millihertz.
    pub refresh_mhz: u32,
    /// Xwayland display number, when enabled.
    pub x11_display: Option<u32>,
    /// Compositor `bind -> finish` render duration percentiles in microseconds.
    pub render_p50_us: u64,
    pub render_p95_us: u64,
    pub render_p99_us: u64,
    pub render_max_us: u64,
    /// Whether the event loop is still alive.
    pub running: bool,
}

impl SessionStatus {
    fn snapshot(&self) -> SessionStatusSnapshot {
        let inner = self.0.lock().expect("status mutex");
        SessionStatusSnapshot {
            frames_rendered: inner.frames_rendered,
            frames_dropped: inner.frames_dropped,
            frames_published: inner.frames_published,
            mode_changes: inner.mode_changes,
            clients_connected: inner.clients_connected,
            clients: inner.clients,
            toplevels: inner.toplevels,
            elements: inner.elements,
            hid_events: inner.hid_events,
            output_width: inner.output_width,
            output_height: inner.output_height,
            refresh_mhz: inner.refresh_mhz,
            x11_display: inner.x11_display,
            render_p50_us: inner.render_p50_us,
            render_p95_us: inner.render_p95_us,
            render_p99_us: inner.render_p99_us,
            render_max_us: inner.render_max_us,
            running: inner.running,
        }
    }
}

/// Handle to a running headless compositor thread.
pub struct HeadlessCompositor {
    commands: calloop::channel::Sender<CompositorCommand>,
    status: SessionStatus,
    thread: Option<thread::JoinHandle<()>>,
    wayland_socket: PathBuf,
    x11_display: Option<u32>,
    initial_mode: AppliedMode,
    hdr_capable: bool,
}

impl HeadlessCompositor {
    /// Start a compositor for `runtime`, publishing frames into `sink`.
    ///
    /// Returns once the Wayland socket is bound and the renderer is live, so the
    /// caller may immediately launch a game against it.
    pub fn start(
        config: HeadlessCompositorConfig,
        runtime: &SessionRuntime,
        sink: Arc<dyn FrameSink>,
    ) -> Result<Self, CompositorError> {
        config
            .mode
            .validate()
            .map_err(|e| CompositorError::InvalidMode(e.to_string()))?;

        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        let (command_tx, command_rx) = calloop::channel::channel();
        let status = SessionStatus::default();
        let socket_path = runtime.wayland_socket_path();
        let thread_socket = socket_path.clone();
        let thread_status = status.clone();
        let thread_config = config.clone();

        let thread = thread::Builder::new()
            .name("cellwarp-headless-compositor".to_string())
            .spawn(move || {
                let result = state::run_compositor(
                    thread_config,
                    thread_socket,
                    sink,
                    thread_status.clone(),
                    command_rx,
                    ready_tx.clone(),
                );
                thread_status
                    .0
                    .lock()
                    .expect("status mutex")
                    .running = false;
                if let Err(e) = result {
                    tracing::error!("headless compositor stopped: {e}");
                    thread_status.0.lock().expect("status mutex").last_error = Some(e.to_string());
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            })
            .map_err(CompositorError::Io)?;

        let started = match ready_rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(info)) => info,
            Ok(Err(msg)) => {
                let _ = thread.join();
                return Err(CompositorError::Startup(msg));
            }
            Err(e) => {
                let _ = thread.join();
                return Err(CompositorError::Startup(format!(
                    "timed out waiting for the compositor to start: {e}"
                )));
            }
        };

        Ok(Self {
            commands: command_tx,
            status,
            thread: Some(thread),
            wayland_socket: socket_path,
            x11_display: started.x11_display,
            initial_mode: started.mode,
            hdr_capable: started.hdr_capable,
        })
    }

    /// Whether this compositor can produce HDR10 output.
    pub fn hdr_capable(&self) -> bool {
        self.hdr_capable
    }

    /// Switch the output between SDR and HDR10 (BT.2020 + PQ, 10-bit frames).
    /// Returns the HDR state actually applied.
    pub fn set_color_mode(&self, hdr: bool, sdr_white_nits: f32, peak_nits: f32) -> Result<bool, CompositorError> {
        let (reply, rx) = std_mpsc::sync_channel(1);
        self.commands
            .send(CompositorCommand::SetColorMode { hdr, sdr_white_nits, peak_nits, reply })
            .map_err(|_| CompositorError::Stopped)?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| CompositorError::Stopped)?
            .map_err(CompositorError::InvalidMode)
    }

    /// Wayland socket this compositor is listening on.
    pub fn wayland_socket(&self) -> &Path {
        &self.wayland_socket
    }

    /// Xwayland display number, when enabled and ready to be reported.
    pub fn x11_display(&self) -> Option<u32> {
        self.x11_display
    }

    /// Mode applied at startup.
    pub fn initial_mode(&self) -> AppliedMode {
        self.initial_mode
    }

    /// Current status counters.
    pub fn status(&self) -> SessionStatusSnapshot {
        self.status.snapshot()
    }

    /// Cheap cloneable status handle for telemetry threads.
    pub fn status_handle(&self) -> SessionStatus {
        self.status.clone()
    }

    /// Resize the virtual output; returns the applied encoded size.
    pub fn set_mode(&self, mode: VirtualOutputMode) -> Result<AppliedMode, CompositorError> {
        mode.validate()
            .map_err(|e| CompositorError::InvalidMode(e.to_string()))?;
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        self.commands
            .send(CompositorCommand::SetMode {
                mode,
                reply: reply_tx,
            })
            .map_err(|_| CompositorError::Stopped)?;
        match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(applied)) => Ok(applied),
            Ok(Err(msg)) => Err(CompositorError::InvalidMode(msg)),
            Err(_) => Err(CompositorError::Stopped),
        }
    }

    /// Inject keyboard/pointer events into the compositor's private seat.
    pub fn inject_hid(&self, events: &[HidEvent]) {
        if events.is_empty() {
            return;
        }
        let _ = self
            .commands
            .send(CompositorCommand::InjectHid(events.to_vec()));
    }

    /// Ask the compositor to stop without joining (safe from a shared handle).
    pub fn shutdown(&self) {
        let _ = self.commands.send(CompositorCommand::Stop);
    }

    /// Stop the compositor and join its thread.
    pub fn stop(&mut self) {
        let _ = self.commands.send(CompositorCommand::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HeadlessCompositor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Information reported back once the compositor is live.
pub struct StartupInfo {
    pub mode: AppliedMode,
    pub x11_display: Option<u32>,
    pub hdr_capable: bool,
}

/// Swapchain slot in-flight bookkeeping shared with the encoder pipeline.
#[derive(Clone, Default)]
struct SlotBusy(Arc<AtomicBool>);

impl SlotBusy {
    fn take(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn release(&self) {
        self.0.store(false, Ordering::Release);
    }

    fn is_busy(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

