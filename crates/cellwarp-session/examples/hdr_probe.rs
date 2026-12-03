//! Manual harness for the compositor's colour pipeline: start a headless
//! compositor (HDR10 output with `CW_HDR=1`), print its socket, and report the
//! centre pixel of the composited frame once a second, decoded to cd/m² for
//! HDR output.
//!
//! Usage:
//!   CELLWARP_COMPOSITOR_GPU_SYNC=1 CW_HDR=1 \
//!     cargo run -p cellwarp-session --example hdr_probe -- [seconds]
//! then run clients with the printed WAYLAND_DISPLAY / XDG_RUNTIME_DIR.

use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_session::compositor::{HeadlessCompositor, HeadlessCompositorConfig};
use cellwarp_session::isolation::SessionRuntime;
use cellwarp_session::{FrameSink, OutputFrame};

const XR30: u32 = u32::from_le_bytes(*b"XR30");

#[derive(Default)]
struct ProbeSink(AtomicU32);

fn pq_to_nits(e: f64) -> f64 {
    let (m1, m2, c1, c2, c3) = (0.1593017578125, 78.84375, 0.8359375, 18.8515625, 18.6875);
    let p = e.clamp(0.0, 1.0).powf(1.0 / m2);
    ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1) * 10_000.0
}

fn read_pixel(frame: &OutputFrame, x: u32, y: u32) -> Option<u32> {
    let plane = frame.planes.first()?;
    let len = (plane.offset + plane.size) as usize;
    // SAFETY: read-only shared mapping of a linear dmabuf for the frame's lifetime.
    unsafe {
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            plane.fd.as_raw_fd(),
            0,
        );
        if ptr == libc::MAP_FAILED {
            return None;
        }
        let off = plane.offset as usize + (y * plane.stride + x * 4) as usize;
        let px = std::ptr::read_unaligned((ptr as *const u8).add(off) as *const u32);
        libc::munmap(ptr, len);
        Some(px)
    }
}

impl FrameSink for ProbeSink {
    fn submit(&self, frame: OutputFrame) -> bool {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(60) {
            let (x, y) = (frame.width / 2, frame.height / 2);
            match read_pixel(&frame, x, y) {
                Some(px) if frame.drm_fourcc == XR30 => {
                    let (r, g, b) = ((px >> 20) & 0x3ff, (px >> 10) & 0x3ff, px & 0x3ff);
                    let nits = |v: u32| pq_to_nits(f64::from(v) / 1023.0);
                    println!(
                        "frame #{n} XR30 centre rgb10=({r},{g},{b}) ≈ ({:.1}, {:.1}, {:.1}) cd/m²",
                        nits(r),
                        nits(g),
                        nits(b)
                    );
                }
                Some(px) => {
                    let (r, g, b) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
                    println!("frame #{n} XR24 centre rgb8=({r},{g},{b})");
                }
                None => println!("frame #{n}: mmap failed"),
            }
        }
        true
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let runtime = SessionRuntime::create()?;
    let mut compositor = HeadlessCompositor::start(
        HeadlessCompositorConfig {
            mode: VirtualOutputMode {
                width: 640,
                height: 360,
                refresh_mhz: 60_000,
                overscan_pct: 0,
            },
            drm_device: PathBuf::from("/dev/dri/renderD128"),
            enable_xwayland: true,
            x11_display: None,
            swapchain_depth: 3,
        },
        &runtime,
        Arc::new(ProbeSink::default()),
    )?;
    println!("hdr_capable={}", compositor.hdr_capable());
    if std::env::var_os("CW_HDR").is_some() {
        println!("hdr applied={}", compositor.set_color_mode(true, 203.0, 1000.0)?);
    }
    println!("WAYLAND_DISPLAY={}", compositor.wayland_socket().display());
    println!("XDG_RUNTIME_DIR={}", runtime.root().display());
    println!("DISPLAY={}", runtime.x11_display());
    for _ in 0..seconds {
        std::thread::sleep(Duration::from_secs(1));
        let st = compositor.status();
        println!("status: toplevels={} elements={} clients={}", st.toplevels, st.elements, st.clients);
    }
    compositor.stop();
    runtime.cleanup();
    Ok(())
}
