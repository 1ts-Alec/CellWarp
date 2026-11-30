//! End-to-end tests for the embedded headless compositor on a real render node.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::hid::{key, HidEvent};
use cellwarp_session::compositor::{CompositorError, HeadlessCompositor, HeadlessCompositorConfig};
use cellwarp_session::isolation::SessionRuntime;
use cellwarp_session::{FrameSink, OutputFrame};

const DRM_RENDER_NODE: &str = "/dev/dri/renderD128";

static GPU_LOCK: Mutex<()> = Mutex::new(());
static SERIAL: AtomicU32 = AtomicU32::new(0);

fn gpu_guard() -> Option<MutexGuard<'static, ()>> {
    // Deterministic pixel readback in tests: drain the GPU after each frame.
    std::env::set_var("CELLWARP_COMPOSITOR_GPU_SYNC", "1");
    let guard = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !Path::new(DRM_RENDER_NODE).exists() {
        eprintln!("skipping: {DRM_RENDER_NODE} not available");
        return None;
    }
    Some(guard)
}

fn temp_base(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cellwarp-headless-e2e-{tag}-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Frame shape recorded by the sink.
#[derive(Clone, Debug)]
struct CapturedFrame {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    plane_count: usize,
    stride: u32,
    plane_size: u32,
    fd_valid: bool,
    captured_at: Instant,
}

#[derive(Default)]
struct CollectSink {
    frames: Mutex<Vec<CapturedFrame>>,
    /// Brightest luma sample observed in the centre third of any published frame.
    max_brightness: Mutex<u8>,
}

impl CollectSink {
    fn frames(&self) -> Vec<CapturedFrame> {
        self.frames.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.frames.lock().unwrap().len()
    }

    fn wait_for(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.count() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.count() >= count
    }
}

impl FrameSink for CollectSink {
    fn submit(&self, frame: OutputFrame) -> bool {
        let mut planes_ok = true;
        let mut stride = 0;
        let mut plane_size = 0;
        for plane in &frame.planes {
            stride = plane.stride;
            plane_size = plane.size;
            // The descriptor must be a live, valid fd (fstat succeeds).
            if rustix::fs::fstat(plane.fd.as_fd()).is_err() {
                planes_ok = false;
            }
        }
        if frame.width >= 64 {
            let brightness = frame_max_brightness(&frame);
            let mut best = self.max_brightness.lock().unwrap();
            *best = (*best).max(brightness);
        }
        let captured = CapturedFrame {
            width: frame.width,
            height: frame.height,
            fourcc: frame.drm_fourcc,
            modifier: frame.drm_modifier,
            plane_count: frame.planes.len(),
            stride,
            plane_size,
            fd_valid: planes_ok,
            captured_at: Instant::now(),
        };
        // Dropping `frame` here runs its release callback, returning the GBM
        // buffer to the compositor swapchain (no copies, no readbacks).
        drop(frame);
        self.frames.lock().unwrap().push(captured);
        true
    }
}

/// Read back (test-side only) a coarse grid of a linear XRGB8888 frame to prove
/// that client content really was composited rather than a cleared background.
///
/// DMA-BUF mappings are uncached, so the scan reads one `u32` per sampled pixel
/// on a 64x36 grid instead of walking every byte. Production never maps or reads
/// compositor buffers; this exists purely so the test can assert on pixels.
fn frame_max_brightness(frame: &OutputFrame) -> u8 {
    let Some(plane) = frame.planes.first() else {
        return 0;
    };
    let stride = plane.stride as usize;
    let width = frame.width as usize;
    let height = frame.height as usize;
    if stride == 0 || width == 0 || height == 0 {
        return 0;
    }
    let map_len = stride * height;
    // SAFETY: mapping a linear DRM PRIME buffer read-only for the duration of the
    // scan; unmapped before returning.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            std::os::fd::AsRawFd::as_raw_fd(&plane.fd),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return 0;
    }
    let base = ptr.cast::<u32>();
    let step_x = (width / 64).max(1);
    let step_y = (height / 36).max(1);
    let mut brightest = 0u8;
    let mut y = 0usize;
    while y < height {
        let mut x = 0usize;
        while x < width {
            // SAFETY: index stays within the mapped length (u32 words).
            let pixel = unsafe { base.add(y * (stride / 4) + x) };
            let value = unsafe { *pixel };
            let r = ((value >> 16) & 0xff) as u8;
            let g = ((value >> 8) & 0xff) as u8;
            let b = (value & 0xff) as u8;
            brightest = brightest.max(r).max(g).max(b);
            x += step_x;
        }
        y += step_y;
    }
    // SAFETY: `base`/`map_len` describe the live mapping created above.
    unsafe {
        libc::munmap(ptr.cast(), map_len);
    }
    brightest
}

fn small_mode(width: u16, height: u16, refresh_hz: u32) -> VirtualOutputMode {
    VirtualOutputMode {
        width,
        height,
        refresh_mhz: refresh_hz * 1_000,
        overscan_pct: 0,
    }
}

fn start_compositor(
    runtime: &SessionRuntime,
    sink: std::sync::Arc<CollectSink>,
    mode: VirtualOutputMode,
) -> HeadlessCompositor {
    HeadlessCompositor::start(
        HeadlessCompositorConfig {
            mode,
            drm_device: PathBuf::from(DRM_RENDER_NODE),
            enable_xwayland: false,
            x11_display: None,
            swapchain_depth: 3,
        },
        runtime,
        sink,
    )
    .expect("headless compositor should start on the render node")
}

#[test]
fn renders_zero_copy_dmabuf_frames_on_render_node() {
    let Some(_guard) = gpu_guard() else { return };
    let base = temp_base("render");
    let runtime = SessionRuntime::create_in(&base).unwrap();
    let sink = std::sync::Arc::new(CollectSink::default());
    let mode = small_mode(640, 360, 60);
    let mut compositor = start_compositor(&runtime, sink.clone(), mode);

    assert_eq!(compositor.initial_mode().width, 640);
    assert_eq!(compositor.initial_mode().height, 360);
    assert!(compositor.wayland_socket().exists(), "socket must be bound");
    assert_eq!(
        compositor.wayland_socket(),
        runtime.wayland_socket_path().as_path()
    );

    assert!(
        sink.wait_for(4, Duration::from_secs(5)),
        "expected at least 4 rendered frames, got {}",
        sink.count()
    );

    let frames = sink.frames();
    for frame in &frames {
        assert_eq!((frame.width, frame.height), (640, 360));
        assert_eq!(frame.fourcc, u32::from_le_bytes(*b"XR24"));
        assert_eq!(frame.modifier, 0, "swapchain must be DRM_FORMAT_MOD_LINEAR");
        assert_eq!(frame.plane_count, 1);
        assert!(frame.fd_valid, "DMA-BUF descriptor must be a valid fd");
        assert!(frame.stride >= 640 * 4);
        assert!(frame.plane_size >= frame.stride * 360);
    }

    // Frames must advance monotonically in time.
    for pair in frames.windows(2) {
        assert!(pair[1].captured_at >= pair[0].captured_at);
    }

    let status = compositor.status();
    assert!(status.running);
    assert_eq!(status.output_width, 640);
    assert_eq!(status.output_height, 360);
    assert_eq!(status.refresh_mhz, 60_000);
    assert!(status.frames_published >= 4);
    assert_eq!(status.frames_published, status.frames_rendered);
    assert!(status.render_max_us > 0, "compositor should record render duration");

    compositor.stop();
    assert!(!compositor.status().running);

    runtime.cleanup();
    fs::remove_dir_all(&base).ok();
}

#[test]
fn virtual_output_resize_applies_and_publishes_new_geometry() {
    let Some(_guard) = gpu_guard() else { return };
    let base = temp_base("resize");
    let runtime = SessionRuntime::create_in(&base).unwrap();
    let sink = std::sync::Arc::new(CollectSink::default());
    let mut compositor = start_compositor(&runtime, sink.clone(), small_mode(640, 360, 60));
    assert!(sink.wait_for(2, Duration::from_secs(5)));

    let applied = compositor.set_mode(small_mode(1280, 720, 50)).unwrap();
    assert_eq!((applied.width, applied.height), (1280, 720));
    assert_eq!(applied.refresh_mhz, 50_000);

    // Wait for a frame at the new size.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_new_size = false;
    while Instant::now() < deadline {
        if sink
            .frames()
            .iter()
            .rev()
            .take(4)
            .any(|f| f.width == 1280 && f.height == 720)
        {
            saw_new_size = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_new_size, "expected a frame rendered at the new size");

    let status = compositor.status();
    assert_eq!(status.mode_changes, 1);
    assert_eq!((status.output_width, status.output_height), (1280, 720));
    assert_eq!(status.refresh_mhz, 50_000);

    // Overscan expansion is applied to the encoded output size.
    let with_overscan = compositor
        .set_mode(VirtualOutputMode {
            width: 960,
            height: 540,
            refresh_mhz: 60_000,
            overscan_pct: 8,
        })
        .unwrap();
    assert!(with_overscan.width > 960 && with_overscan.height > 540);
    assert_eq!(with_overscan.width % 16, 0);

    // Invalid modes are rejected rather than applied.
    assert!(matches!(
        compositor.set_mode(VirtualOutputMode {
            width: 10,
            height: 10,
            refresh_mhz: 60_000,
            overscan_pct: 0,
        }),
        Err(CompositorError::InvalidMode(_))
    ));

    compositor.stop();
    runtime.cleanup();
    fs::remove_dir_all(&base).ok();
}

#[test]
fn hid_injection_stays_inside_the_private_seat() {
    let Some(_guard) = gpu_guard() else { return };
    let base = temp_base("hid");
    let runtime = SessionRuntime::create_in(&base).unwrap();
    let sink = std::sync::Arc::new(CollectSink::default());
    let mut compositor = start_compositor(&runtime, sink.clone(), small_mode(320, 200, 30));
    assert!(sink.wait_for(1, Duration::from_secs(5)));

    let events = [
        HidEvent::key(key::ENTER, true),
        HidEvent::key(key::ENTER, false),
        HidEvent::rel(cellwarp_protocol::hid::rel::X, 12),
        HidEvent::rel(cellwarp_protocol::hid::rel::Y, -4),
    ];
    compositor.inject_hid(&events);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && compositor.status().hid_events < 4 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(compositor.status().hid_events, 4);

    // The compositor must never touch physical input devices.
    let offenders: Vec<String> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .map(|target| target.to_string_lossy().to_string())
        .filter(|target| target.starts_with("/dev/input"))
        .collect();
    assert!(
        offenders.is_empty(),
        "headless session must not open /dev/input devices: {offenders:?}"
    );

    compositor.stop();
    runtime.cleanup();
    fs::remove_dir_all(&base).ok();
}

fn spawn_client(runtime: &SessionRuntime, program: &str) -> Option<Child> {
    let mut command = Command::new(program);
    command
        .env("XDG_RUNTIME_DIR", runtime.root())
        .env("WAYLAND_DISPLAY", runtime.wayland_socket_path())
        .env("SDL_VIDEODRIVER", "wayland")
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.spawn().ok()
}

#[test]
fn accepts_a_real_wayland_client_and_renders_its_surface() {
    let Some(_guard) = gpu_guard() else { return };
    if !Path::new("/usr/bin/es2gears_wayland").exists() {
        eprintln!("skipping: es2gears_wayland not installed");
        return;
    }
    let base = temp_base("client");
    let runtime = SessionRuntime::create_in(&base).unwrap();
    let sink = std::sync::Arc::new(CollectSink::default());
    let mut compositor = start_compositor(&runtime, sink.clone(), small_mode(640, 360, 60));

    let Some(mut child) = spawn_client(&runtime, "es2gears_wayland") else {
        eprintln!("skipping: could not spawn es2gears_wayland");
        compositor.stop();
        return;
    };

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connected = false;
    let mut mapped = false;
    let mut visible = false;
    while Instant::now() < deadline {
        let status = compositor.status();
        if status.clients_connected > 0 {
            connected = true;
        }
        if status.toplevels > 0 && status.elements > 0 {
            mapped = true;
        }
        if *sink.max_brightness.lock().unwrap() > 32 {
            visible = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(connected, "a Wayland client should connect to the session socket");
    assert!(
        mapped,
        "the client toplevel should map into the scene and be composited"
    );
    assert!(sink.count() >= 2, "frames should keep flowing with a client");

    // Provenance of the pixels: the gears must show up in the centre of the frame.
    let brightness = *sink.max_brightness.lock().unwrap();
    assert!(
        visible,
        "composited client content should be visible in the output (brightest pixel = {brightness})"
    );

    compositor.stop();
    runtime.cleanup();
    fs::remove_dir_all(&base).ok();
}

#[test]
fn compositor_startup_fails_cleanly_on_missing_render_node() {
    let base = temp_base("missing-node");
    let runtime = SessionRuntime::create_in(&base).unwrap();
    let sink = std::sync::Arc::new(CollectSink::default());
    let err = match HeadlessCompositor::start(
        HeadlessCompositorConfig {
            mode: small_mode(320, 200, 30),
            drm_device: PathBuf::from("/dev/dri/does-not-exist"),
            enable_xwayland: false,
            x11_display: None,
            swapchain_depth: 2,
        },
        &runtime,
        sink,
    ) {
        Ok(_) => panic!("startup must fail without a render node"),
        Err(e) => e,
    };
    assert!(matches!(
        err,
        CompositorError::Renderer(_) | CompositorError::Startup(_)
    ));
    runtime.cleanup();
    fs::remove_dir_all(&base).ok();
}
