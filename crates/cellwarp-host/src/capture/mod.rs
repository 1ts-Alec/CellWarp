//! Zero-copy DMA-BUF video capture descriptors, single-slot mailbox,
//! XDG ScreenCast portal integration, and PipeWire DMA-BUF consumer.

pub mod mailbox;
#[cfg(target_os = "linux")]
pub mod headless;
#[cfg(target_os = "linux")]
pub mod pipewire;
#[cfg(target_os = "linux")]
pub mod portal;

use std::fmt;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::OwnedFd;

/// Selected host frame capture source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    None,
    Portal,
    PipeWireNode(u32),
    TestPattern,
    InteractiveTestPattern,
    /// Embedded headless Wayland compositor (see `cellwarp-session`).
    HeadlessCompositor,
}

/// Single DMA-BUF memory plane belonging to a captured GPU frame.
#[derive(Debug)]
pub struct DmaBufPlane {
    #[cfg(unix)]
    pub fd: OwnedFd,
    #[cfg(not(unix))]
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
    pub size: u32,
}

/// Zero-copy GPU frame represented purely by DRM PRIME DMA-BUF descriptors.
///
/// Dropping this frame automatically invokes its optional release callback
/// (e.g., returning a PipeWire buffer back to the compositor).
pub struct DmaBufFrame {
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub drm_modifier: u64,
    pub planes: Vec<DmaBufPlane>,
    pub capture_time: Instant,
    pub capture_mono_us: u64,
    pub render_duration: Duration,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl fmt::Debug for DmaBufFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBufFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("drm_fourcc", &format_args!("0x{:08x}", self.drm_fourcc))
            .field("drm_modifier", &format_args!("0x{:016x}", self.drm_modifier))
            .field("planes", &self.planes.len())
            .field("render_us", &self.render_duration.as_micros())
            .finish()
    }
}

impl DmaBufFrame {
    pub fn new(
        width: u32,
        height: u32,
        drm_fourcc: u32,
        drm_modifier: u64,
        planes: Vec<DmaBufPlane>,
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

impl Drop for DmaBufFrame {
    fn drop(&mut self) {
        if let Some(cb) = self.release.take() {
            cb();
        }
    }
}
