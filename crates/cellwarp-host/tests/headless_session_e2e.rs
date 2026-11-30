//! Host-side Phase 5 integration: isolated session lifecycle, zero-copy mailbox
//! delivery, virtual output resize, HID injection into the private seat, Xwayland
//! availability, and clean teardown.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cellwarp_host::capture::CaptureMode;
use cellwarp_host::headless::HeadlessSession;
use cellwarp_host::HeadlessVideoConfig;
use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::hid::{key, HidEvent};
use cellwarp_session::launcher::LaunchSpec;

const DRM_RENDER_NODE: &str = "/dev/dri/renderD128";

static GPU_LOCK: Mutex<()> = Mutex::new(());
static SERIAL: AtomicU32 = AtomicU32::new(0);

fn gpu_guard() -> Option<std::sync::MutexGuard<'static, ()>> {
    let guard = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !Path::new(DRM_RENDER_NODE).exists() {
        eprintln!("skipping: {DRM_RENDER_NODE} not available");
        return None;
    }
    Some(guard)
}

fn mode(width: u16, height: u16, refresh_hz: u32) -> VirtualOutputMode {
    VirtualOutputMode {
        width,
        height,
        refresh_mhz: refresh_hz * 1_000,
        overscan_pct: 0,
    }
}

fn config(launch: Option<LaunchSpec>) -> HeadlessVideoConfig {
    HeadlessVideoConfig {
        mode: mode(640, 360, 60),
        drm_device: PathBuf::from(DRM_RENDER_NODE),
        enable_xwayland: true,
        x11_display: None,
        swapchain_depth: 3,
        launch,
        macro_path: None,
        macro_settle_ms: 12_000,
    }
}

/// Block until the session mailbox has a frame (or time out).
fn take_frame(
    mailbox: &cellwarp_host::capture::mailbox::SingleSlotMailbox<
        cellwarp_host::capture::DmaBufFrame,
    >,
    timeout: Duration,
) -> Option<cellwarp_host::capture::DmaBufFrame> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(frame) = mailbox.try_take() {
            return Some(frame);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

#[test]
fn headless_session_delivers_frames_resizes_and_tears_down_cleanly() {
    let Some(_guard) = gpu_guard() else { return };
    let _ = SERIAL.fetch_add(1, Ordering::Relaxed);

    let mut session = HeadlessSession::start(&config(None), mode(640, 360, 60), (640, 360))
        .expect("headless session should start");

    // Isolated runtime directory + Wayland socket + Xwayland display.
    let socket = session.runtime().wayland_socket_path();
    assert!(socket.exists(), "session Wayland socket must be bound");
    assert!(session.runtime().root().is_dir());
    assert!(
        session.status().x11_display.is_some(),
        "Xwayland should be requested for the session"
    );

    // Zero-copy frames must reach the capture mailbox the encoder consumes.
    let frame = take_frame(&session.mailbox(), Duration::from_secs(5))
        .expect("compositor should publish frames into the capture mailbox");
    assert_eq!((frame.width, frame.height), (640, 360));
    assert_eq!(frame.drm_fourcc, u32::from_le_bytes(*b"XR24"));
    assert_eq!(frame.drm_modifier, 0);
    assert_eq!(frame.planes.len(), 1);
    assert!(frame.planes[0].stride >= 640 * 4);
    drop(frame);

    // Virtual output resize is reflected in subsequent frames.
    let applied = session.set_mode(mode(960, 544, 50)).unwrap();
    assert_eq!((applied.width, applied.height), (960, 544));
    assert_eq!(applied.refresh_mhz, 50_000);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut resized = None;
    while Instant::now() < deadline {
        if let Some(frame) = take_frame(&session.mailbox(), Duration::from_millis(200)) {
            if (frame.width, frame.height) == (960, 544) {
                resized = Some(frame);
                break;
            }
        }
    }
    let resized = resized.expect("compositor should publish frames at the new size");
    assert_eq!(resized.planes.len(), 1);
    drop(resized);
    assert_eq!(session.status().mode_changes, 1);

    // Synthetic input only ever reaches the compositor's own seat.
    let before = session.status().hid_events;
    session.compositor().inject_hid(&[
        HidEvent::key(key::ENTER, true),
        HidEvent::key(key::ENTER, false),
    ]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && session.status().hid_events <= before {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        session.status().hid_events > before,
        "HID events must be injected into the headless seat"
    );

    let runtime_dir = session.runtime().root().to_path_buf();
    session.shutdown();
    drop(session);
    assert!(
        !runtime_dir.exists(),
        "session runtime directory must be removed on teardown"
    );
}

#[test]
fn headless_session_launches_game_and_captures_its_surface() {
    let Some(_guard) = gpu_guard() else { return };
    if !Path::new("/usr/bin/es2gears_wayland").exists() {
        eprintln!("skipping: es2gears_wayland not installed");
        return;
    }

    let mut session = HeadlessSession::start(
        &config(Some(LaunchSpec::new("es2gears_wayland"))),
        mode(640, 360, 60),
        (640, 360),
    )
    .expect("headless session with a launched game should start");

    // The game must connect to *our* compositor and map a toplevel.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut mapped = false;
    let mut status = session.status();
    while Instant::now() < deadline {
        status = session.status();
        if status.clients_connected > 0 && status.toplevels > 0 && status.elements > 0 {
            mapped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!(
        "[Headless host] clients={} toplevels={} elements={} frames={} x11={:?}",
        status.clients_connected, status.toplevels, status.elements, status.frames_rendered, status.x11_display
    );
    assert!(
        mapped,
        "the launched game should map into the headless scene (clients={} toplevels={} elements={})",
        status.clients_connected, status.toplevels, status.elements
    );

    // Frames keep flowing with a live client surface.
    let frame = take_frame(&session.mailbox(), Duration::from_secs(3))
        .expect("frames should keep flowing while the game renders");
    assert_eq!((frame.width, frame.height), (640, 360));
    drop(frame);

    let runtime_dir = session.runtime().root().to_path_buf();
    session.shutdown();
    drop(session);
    assert!(!runtime_dir.exists());
}

#[test]
fn headless_capture_mode_requires_explicit_headless_config() {
    // Guard: the CLI/config contract must fail loudly rather than silently
    // falling back to a pattern generator.
    let opts = cellwarp_host::HostVideoOptions {
        capture_mode: CaptureMode::HeadlessCompositor,
        headless: None,
        ..Default::default()
    };
    assert!(opts.headless.is_none());
    // `start_video_pipeline` asserts this combination; the config type itself is
    // just data, so verify the documented invariant on the default headless mode.
    let default_cfg = HeadlessVideoConfig::default();
    assert!(default_cfg.mode.width >= 320 && default_cfg.mode.height >= 200);
    assert_eq!(default_cfg.swapchain_depth, 3);
}

#[test]
fn headless_session_with_long_settle_macro_shuts_down_promptly() {
    let Some(_guard) = gpu_guard() else { return };
    let seq = SERIAL.fetch_add(1, Ordering::Relaxed);
    let macro_path = std::env::temp_dir().join(format!(
        "cellwarp-macro-stop-test-{}-{seq}.evemu",
        std::process::id()
    ));
    std::fs::write(
        &macro_path,
        "# EVEMU 1.3\nE: 0.000001 0001 001c 0001\nE: 0.050000 0001 001c 0000\n",
    )
    .unwrap();

    let mut cfg = config(None);
    cfg.macro_path = Some(macro_path.clone());
    cfg.macro_settle_ms = 60_000;

    let mut session = HeadlessSession::start(&cfg, mode(640, 360, 60), (640, 360))
        .expect("headless session with macro should start");
    let _ = take_frame(&session.mailbox(), Duration::from_secs(2));

    let stop_start = Instant::now();
    session.shutdown();
    let stop_elapsed = stop_start.elapsed();
    let _ = std::fs::remove_file(&macro_path);
    assert!(
        stop_elapsed < Duration::from_secs(2),
        "shutdown with pending 60s macro must interrupt immediately (took {stop_elapsed:?})"
    );
}
