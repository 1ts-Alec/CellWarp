//! Manual harness: start a headless compositor, print its socket, run for N seconds.
//!
//! Usage: cargo run -p cellwarp-session --example headless_serve -- [seconds]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_session::compositor::{HeadlessCompositor, HeadlessCompositorConfig};
use cellwarp_session::isolation::SessionRuntime;
use cellwarp_session::{FrameSink, OutputFrame};

#[derive(Default)]
struct CountingSink(AtomicU32);

impl FrameSink for CountingSink {
    fn submit(&self, frame: OutputFrame) -> bool {
        let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(30) {
            println!(
                "frame #{n} {}x{} fourcc=0x{:08x} planes={}",
                frame.width,
                frame.height,
                frame.drm_fourcc,
                frame.planes.len()
            );
        }
        true
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);

    let runtime = SessionRuntime::create()?;
    let sink = Arc::new(CountingSink::default());
    let mut compositor = HeadlessCompositor::start(
        HeadlessCompositorConfig {
            mode: VirtualOutputMode {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
                overscan_pct: 0,
            },
            drm_device: PathBuf::from("/dev/dri/renderD128"),
            enable_xwayland: true,
            x11_display: None,
            swapchain_depth: 3,
        },
        &runtime,
        sink,
    )?;

    println!("WAYLAND_DISPLAY={}", compositor.wayland_socket().display());
    println!("XDG_RUNTIME_DIR={}", runtime.root().display());
    println!("DISPLAY={}", runtime.x11_display());
    println!("frames={}", compositor.status().frames_published);
    std::thread::sleep(Duration::from_secs(seconds));
    println!("status: {:?}", compositor.status());
    compositor.stop();
    runtime.cleanup();
    Ok(())
}
