//! Isolated headless Wayland session management for the CellWarp host.
//!
//! This crate owns everything that must happen *outside* the host's interactive
//! KDE Plasma 6 session:
//!
//! * [`isolation`] — a private `XDG_RUNTIME_DIR`, Wayland socket, X11 display
//!   number, and the exact child environment handed to games.
//! * [`launcher`] — supervised game/launcher process spawning and teardown.
//! * [`compositor`] — the embedded Smithay headless compositor that renders the
//!   virtual desktop straight into exportable GBM DMA-BUFs (zero-copy into the
//!   Phase 2 encoder) and owns the only seat that synthetic input may touch.
//!
//! Nothing in this crate ever opens `/dev/input/*`, takes DRM master, or
//! registers a libseat session, so the host's `seat0` is structurally out of
//! reach rather than merely left alone by convention.

pub mod isolation;
pub mod launcher;
pub mod macro_rec;

#[cfg(target_os = "linux")]
pub mod compositor;

#[cfg(target_os = "linux")]
pub use macro_rec::{MacroEvent, RecordedMacro};

#[cfg(target_os = "linux")]
pub use compositor::{
    CompositorError, HeadlessCompositor, HeadlessCompositorConfig, SessionStatus,
    SessionStatusSnapshot,
};

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

/// One DMA-BUF plane of a compositor output frame.
#[derive(Debug)]
pub struct OutputPlane {
    /// Owned DRM PRIME file descriptor for this plane.
    pub fd: OwnedFd,
    /// Byte offset of the plane inside the buffer object.
    pub offset: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Total plane size in bytes (`stride * height`).
    pub size: u32,
}

impl OutputPlane {
    /// Construct a plane from its raw descriptor and layout.
    pub fn new(fd: OwnedFd, offset: u32, stride: u32, size: u32) -> Self {
        Self {
            fd,
            offset,
            stride,
            size,
        }
    }
}

/// A rendered compositor frame handed to the host's zero-copy capture path.
///
/// The frame owns duplicated DMA-BUF descriptors; dropping it runs `release`,
/// which returns the underlying GPU buffer to the compositor's swapchain. The
/// host pipeline relies on this to keep exactly one frame in flight per slot
/// without ever copying pixels.
pub struct OutputFrame {
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub drm_modifier: u64,
    pub planes: Vec<OutputPlane>,
    pub capture_time: Instant,
    pub capture_mono_us: u64,
    pub render_duration: Duration,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for OutputFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("drm_fourcc", &format_args!("0x{:08x}", self.drm_fourcc))
            .field("drm_modifier", &format_args!("0x{:016x}", self.drm_modifier))
            .field("planes", &self.planes.len())
            .field("render_us", &self.render_duration.as_micros())
            .finish()
    }
}

impl OutputFrame {
    /// Build an output frame with an optional buffer-release callback.
    pub fn new(
        width: u32,
        height: u32,
        drm_fourcc: u32,
        drm_modifier: u64,
        planes: Vec<OutputPlane>,
        capture_time: Instant,
        release: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            width,
            height,
            drm_fourcc,
            drm_modifier,
            planes,
            capture_time,
            capture_mono_us: cellwarp_telemetry::monotonic_us(),
            render_duration: Duration::ZERO,
            release,
        }
    }

    /// Attach compositor render-start monotonic timestamp and render duration.
    pub fn with_timing(mut self, capture_mono_us: u64, render_duration: Duration) -> Self {
        self.capture_mono_us = capture_mono_us;
        self.render_duration = render_duration;
        self
    }
}

impl OutputFrame {
    /// Split the frame into its raw parts, transferring ownership of the
    /// buffer-release callback to the caller.
    ///
    /// Used by the host's capture adapter to re-wrap the frame in its own
    /// [`DmaBufFrame`] without copying pixels and without dropping the release
    /// callback early.
    #[allow(clippy::type_complexity)]
    pub fn into_host_frame(
        self,
    ) -> (
        u32,
        u32,
        u32,
        u64,
        Vec<OutputPlane>,
        Instant,
        Option<Box<dyn FnOnce() + Send>>,
    ) {
        let (width, height, fourcc, modifier, planes, capture_time, _, _, release) =
            self.into_host_frame_with_timing();
        (width, height, fourcc, modifier, planes, capture_time, release)
    }

    /// Split the frame into its raw parts including monotonic timestamp and render duration.
    #[allow(clippy::type_complexity)]
    pub fn into_host_frame_with_timing(
        self,
    ) -> (
        u32,
        u32,
        u32,
        u64,
        Vec<OutputPlane>,
        Instant,
        u64,
        Duration,
        Option<Box<dyn FnOnce() + Send>>,
    ) {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: every field is moved out exactly once and `this` is never
        // dropped, so neither the planes nor the release callback run twice.
        unsafe {
            (
                this.width,
                this.height,
                this.drm_fourcc,
                this.drm_modifier,
                std::ptr::read(&this.planes),
                this.capture_time,
                this.capture_mono_us,
                this.render_duration,
                std::ptr::read(&this.release),
            )
        }
    }
}

impl Drop for OutputFrame {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Consumer of compositor output frames (implemented by the host capture mailbox).
pub trait FrameSink: Send + Sync {
    /// Hand a rendered frame to the encoder pipeline.
    ///
    /// Returns `false` when the sink is not accepting frames, in which case the
    /// caller must drop the frame immediately (its `release` callback fires).
    fn submit(&self, frame: OutputFrame) -> bool;
}
