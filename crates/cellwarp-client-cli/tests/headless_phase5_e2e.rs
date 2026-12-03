//! Real RX 6750 XT Phase 5 end-to-end test: embedded headless Smithay compositor,
//! isolated Xwayland + game launch, zero-copy GBM -> VAAPI encode, client VAAPI
//! decode, and a mid-session virtual output resize.
//!
//! The streamed pixels come from a real Wayland client (`es2gears_wayland`) running
//! inside the isolated session, so a non-blank decode proves the whole chain:
//! compositor render -> exportable DMA-BUF -> VPP -> HEVC -> network -> VAAPI decode.

#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cellwarp_client::video::{DecodedFrame, DecodedFrameData};
use cellwarp_client::{ClientSession, ClientSessionConfig, FrameReassembler, VideoDecoder};
use cellwarp_client_cli::decode::VaapiVideoDecoder;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_host::{serve_session_with_video, HeadlessVideoConfig, HostVideoOptions};
use cellwarp_protocol::control::{ControlMessage, VirtualOutputMode};
use cellwarp_protocol::input::AntiDeadzoneConfig;
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};
use cellwarp_protocol::hid::{key, HidEvent};
use cellwarp_protocol::wire::{DatagramType, DownlinkVideoSliceHeader, UplinkHidDatagram};
use cellwarp_session::launcher::LaunchSpec;
use cellwarp_transport::{CertFingerprint, ClientEndpoint, DeviceIdentity, HostEndpoint};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
    let mut s = HashSet::new();
    s.insert(fp);
    s
}

fn session_dirs() -> HashSet<PathBuf> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        return HashSet::new();
    };
    std::fs::read_dir(runtime)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("cellwarp-"))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn decode_sample_variant() -> &'static str {
    "rgba8/nv12"
}

/// Brightest luma sample in a decoded frame (0 for non-8-bit formats).
fn frame_max_luma(frame: &DecodedFrame) -> u8 {
    match &frame.data {
        DecodedFrameData::Nv12 { y, .. } => y.iter().copied().max().unwrap_or(0),
        // The VAAPI/libavcodec path converts to RGBA for CPU inspection.
        DecodedFrameData::Rgba8(rgba) => rgba.iter().copied().step_by(4).max().unwrap_or(0),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase5_headless_session_streams_game_over_resize_with_clean_isolation() {
    let drm = Path::new("/dev/dri/renderD128");
    if !drm.exists() {
        eprintln!("skipping: {drm:?} not available");
        return;
    }
    if !Path::new("/usr/bin/es2gears_wayland").exists() {
        eprintln!("skipping: es2gears_wayland not installed");
        return;
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_test_writer()
        .try_init();

    let dirs_before = session_dirs();
    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

    let host = HostEndpoint::bind(loopback(0), &host_id, set_of(client_id.fingerprint), false).unwrap();

    let opts = HostVideoOptions {
        capture_mode: CaptureMode::HeadlessCompositor,
        drm_device: drm.to_path_buf(),
        default_config: VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        },
        enable_pacing: true,
        enable_fec: false,
        audio_mode: cellwarp_host::audio::AudioCaptureMode::None,
        audio_bitrate_kbps: 48,
        silence_suppression: true,
        warp_config: Default::default(),
        headless: Some(HeadlessVideoConfig {
            mode: VirtualOutputMode {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
                overscan_pct: 0,
            },
            drm_device: drm.to_path_buf(),
            enable_xwayland: true,
            x11_display: None,
            swapchain_depth: 3,
            launch: Some(LaunchSpec::new("es2gears_wayland")),
            macro_path: None,
            macro_settle_ms: 12_000,
        }),
        ..Default::default()
    };

    let host_addr = host.local_addr();
    let host_task = tokio::spawn(async move {
        let conn = host.accept_connection().await.unwrap().unwrap();
        let res = serve_session_with_video(
            conn,
            AntiDeadzoneConfig::default(),
            MockVirtualGamepad::new(),
            Some(opts),
        )
        .await;
        host.close();
        res
    });

    let client =
        ClientEndpoint::bind(loopback(0), &client_id, set_of(host_id.fingerprint), false).unwrap();
    let conn = client.connect(host_addr, "host").await.unwrap();
    let (quic_conn, mut ctrl) = conn.split();

    let session = ClientSession::new(ClientSessionConfig::default());
    let _hello = session.handshake(&mut ctrl).await.unwrap();
    let accepted = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        },
    )
    .await
    .unwrap();
    assert_eq!((accepted.width, accepted.height), (1280, 720));

    let mut decoder = VaapiVideoDecoder::new(drm).unwrap();
    decoder.configure(&accepted).unwrap();
    let mut reassembler = FrameReassembler::new(8, 250_000);
    let start = Instant::now();

    let mut decoded_720 = 0u32;
    let mut max_luma_720 = 0u8;
    let mut first_geometry: Option<(u32, u32)> = None;

    // Phase A: decode the 1280x720 stream produced from the live game surface.
    let phase_a_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < phase_a_deadline {
        let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_millis(200), quic_conn.read_datagram()).await
        else {
            continue;
        };
        if bytes.first().copied() != Some(DatagramType::DownlinkVideoSlice as u8) {
            continue;
        }
        let Ok((hdr, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
            continue;
        };
        let now_us = start.elapsed().as_micros() as u32;
        let Some(encoded) = reassembler.push_slice(hdr, payload, now_us) else {
            continue;
        };
        match decoder.decode(&encoded, now_us) {
            Ok(Some(frame)) => {
                decoded_720 += 1;
                first_geometry.get_or_insert((frame.meta.width, frame.meta.height));
                max_luma_720 = max_luma_720.max(frame_max_luma(&frame));
                let fb = reassembler.build_feedback(&frame.meta, false);
                let _ = quic_conn
                    .send_datagram(bytes::Bytes::copy_from_slice(fb.as_wire_bytes()));
            }
            Ok(None) => {}
            Err(e) => panic!("decode failed at 720p: {e}"),
        }
        if decoded_720 >= 40 {
            break;
        }
    }

    println!(
        "[Phase5 PhaseA] decoded={decoded_720} geometry={first_geometry:?} max_luma={max_luma_720}"
    );
    assert!(decoded_720 >= 20, "expected >=20 decoded frames, got {decoded_720}");
    assert_eq!(first_geometry, Some((1280, 720)));
    let variant = decode_sample_variant();
    assert!(
        max_luma_720 > 48,
        "streamed pixels should contain the game's rendered content (max luma {max_luma_720}, data={variant})"
    );

    // Menu-navigation HID traffic is delivered to the compositor's private seat
    // (never to the host's seat0); the host must accept these datagrams cleanly.
    for (seq, events) in [
        (1u32, vec![HidEvent::key(key::ENTER, true)]),
        (2u32, vec![HidEvent::key(key::ENTER, false)]),
        (
            3u32,
            HidEvent::pointer_motion(12, -6).collect::<Vec<_>>(),
        ),
    ] {
        let dg = UplinkHidDatagram::new(seq, start.elapsed().as_micros() as u32, &events);
        quic_conn
            .send_datagram(bytes::Bytes::copy_from_slice(dg.as_wire_bytes()))
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Phase B: the client re-offers a smaller virtual output mid-session.
    let resized = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 960,
            height: 544,
            fps: 60,
            bitrate_kbps: 3_000,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (resized.width, resized.height),
        (960, 544),
        "host must resize the virtual output to the re-offered geometry"
    );

    // Hardware decoders need fresh VPS/SPS/PPS + an IDR on the resize transition.
    // The host's rebuilt encoder emits both, but the first one can race with this
    // reconfigure, so the client explicitly asks for a fresh recovery frame -
    // exactly what a production client does when VideoAccept geometry changes.
    decoder.configure(&resized).unwrap();
    ctrl.send(&ControlMessage::RequestIdr { reason_code: 4 }).await.unwrap();

    let mut decoded_540 = 0u32;
    let mut geometry_540: Option<(u32, u32)> = None;
    let mut dgrams_540 = 0u32;
    let mut completed_540 = 0u32;
    let phase_b_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < phase_b_deadline {
        let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_millis(200), quic_conn.read_datagram()).await
        else {
            continue;
        };
        if bytes.first().copied() != Some(DatagramType::DownlinkVideoSlice as u8) {
            continue;
        }
        dgrams_540 += 1;
        let Ok((hdr, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
            continue;
        };
        let now_us = start.elapsed().as_micros() as u32;
        let Some(encoded) = reassembler.push_slice(hdr, payload, now_us) else {
            continue;
        };
        completed_540 += 1;
        match decoder.decode(&encoded, now_us) {
            Ok(Some(frame)) => {
                decoded_540 += 1;
                geometry_540 = Some((frame.meta.width, frame.meta.height));
                let fb = reassembler.build_feedback(&frame.meta, false);
                let _ = quic_conn
                    .send_datagram(bytes::Bytes::copy_from_slice(fb.as_wire_bytes()));
            }
            Ok(None) => {}
            Err(e) => panic!("decode failed after resize: {e}"),
        }
        if decoded_540 >= 20 {
            break;
        }
    }

    println!(
        "[Phase5 PhaseB] decoded={decoded_540} geometry={geometry_540:?} datagrams={dgrams_540} completed_frames={completed_540}"
    );
    assert!(
        decoded_540 >= 10,
        "expected >=10 decoded frames at the new resolution, got {decoded_540}"
    );
    assert_eq!(
        geometry_540,
        Some((960, 544)),
        "decoded geometry must follow the resized virtual output"
    );

    // Phase C: switch the running stream to HDR10 mid-session. The host flips
    // the compositor's output to BT.2020/PQ and restarts the encoder as Main10.
    let hdr = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            pixel_format: PixelFormat::Hdr10,
            ..resized
        },
    )
    .await
    .unwrap();
    assert_eq!(hdr.pixel_format, PixelFormat::Hdr10, "host must accept HDR10 on a headless session");
    decoder.configure(&hdr).unwrap();
    ctrl.send(&ControlMessage::RequestIdr { reason_code: 4 }).await.unwrap();
    let mut decoded_hdr = 0u32;
    let mut hdr_fmt = None;
    let phase_c_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < phase_c_deadline && decoded_hdr < 15 {
        let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_millis(200), quic_conn.read_datagram()).await
        else {
            continue;
        };
        if bytes.first().copied() != Some(DatagramType::DownlinkVideoSlice as u8) {
            continue;
        }
        let Ok((hdr_slice, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
            continue;
        };
        let now_us = start.elapsed().as_micros() as u32;
        let Some(encoded) = reassembler.push_slice(hdr_slice, payload, now_us) else {
            continue;
        };
        match decoder.decode(&encoded, now_us) {
            Ok(Some(frame)) => {
                decoded_hdr += 1;
                hdr_fmt = Some(frame.meta.pixel_format);
                let fb = reassembler.build_feedback(&frame.meta, false);
                let _ = quic_conn.send_datagram(bytes::Bytes::copy_from_slice(fb.as_wire_bytes()));
            }
            Ok(None) => {}
            Err(e) => panic!("decode failed after HDR switch: {e}"),
        }
    }
    println!("[Phase5 PhaseC] decoded_hdr={decoded_hdr} format={hdr_fmt:?}");
    assert!(decoded_hdr >= 8, "expected >=8 decoded HDR10 frames, got {decoded_hdr}");
    assert_eq!(hdr_fmt, Some(PixelFormat::P010), "HDR10 stream must decode as 10-bit");

    // Phase D: an in-place frame-rate / bitrate change (no restart) is accepted as offered.
    let faster = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            fps: 120,
            bitrate_kbps: 8_000,
            ..hdr
        },
    )
    .await
    .unwrap();
    assert_eq!((faster.fps, faster.bitrate_kbps, faster.pixel_format), (120, 8_000, PixelFormat::Hdr10));

    quic_conn.close(0u32.into(), b"done");
    drop(ctrl);
    let _ = tokio::time::timeout(Duration::from_secs(10), host_task).await;
    client.close();

    // The isolated runtime directory must be gone once the session ends.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut leaked = session_dirs();
    while Instant::now() < deadline {
        leaked = session_dirs();
        leaked.retain(|p| !dirs_before.contains(p));
        if leaked.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        leaked.is_empty(),
        "headless session runtime dirs must be cleaned up: {leaked:?}"
    );
}
