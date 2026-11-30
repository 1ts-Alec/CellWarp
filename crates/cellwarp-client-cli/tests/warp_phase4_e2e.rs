//! Phase 4 real-GPU + 150 ms cellular RTT end-to-end verification:
//! 1. Negotiates +8% overscan (1280x720 nominal -> 1488x848 encoded on AMD RX 6750 XT).
//! 2. Runs interactive panning scene + stationary corner HUDs + bottom subtitles.
//! 3. Verifies zero-copy Vulkan Compute optical-flow calibrates `gain_x`, RLE HUD mask pins
//!    static HUD & subtitle regions while leaving background free to warp, client integrates
//!    1000 Hz stick history at 120 Hz over 150 ms RTT, and static menu freeze auto-unlocks.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_client::{
    run_local_poller, ClientSession, ClientSessionConfig, ClientWarpController, FrameReassembler,
    InputSource, VideoDecoder,
};
use cellwarp_client_cli::decode::VaapiVideoDecoder;
use cellwarp_host::audio::AudioCaptureMode;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_host::{serve_session_with_video, HostVideoOptions};
use cellwarp_protocol::input::{AntiDeadzoneConfig, InputState};
use cellwarp_protocol::video::{
    PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig,
};
use cellwarp_protocol::wire::{
    DatagramType, DownlinkHudMaskHeader, DownlinkVideoSliceHeader, DownlinkWarpTelemetryDatagram,
};
use cellwarp_transport::{CertFingerprint, ClientEndpoint, DeviceIdentity, HostEndpoint};
use tokio::net::UdpSocket;
use tokio::sync::{watch, Mutex};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
    let mut s = HashSet::new();
    s.insert(fp);
    s
}

async fn spawn_150ms_rtt_proxy(host_addr: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
    let client_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let host_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let proxy_addr = client_facing.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let client_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    // Uplink: 75 ms one-way
    let cf_u = client_facing.clone();
    let hf_u = host_facing.clone();
    let ca_u = client_addr.clone();
    let stop_u = stop.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while !stop_u.load(Ordering::Relaxed) {
            let Ok(Ok((n, src))) =
                tokio::time::timeout(Duration::from_millis(50), cf_u.recv_from(&mut buf)).await
            else {
                continue;
            };
            *ca_u.lock().await = Some(src);
            let pkt = buf[..n].to_vec();
            let hf = hf_u.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(75)).await;
                let _ = hf.send_to(&pkt, host_addr).await;
            });
        }
    });

    // Downlink: 75 ms one-way (150 ms total RTT)
    let cf_d = client_facing;
    let hf_d = host_facing;
    let ca_d = client_addr;
    let stop_d = stop.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while !stop_d.load(Ordering::Relaxed) {
            let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(50), hf_d.recv_from(&mut buf)).await
            else {
                continue;
            };
            let Some(dst) = *ca_d.lock().await else {
                continue;
            };
            let pkt = buf[..n].to_vec();
            let cf = cf_d.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(75)).await;
                let _ = cf.send_to(&pkt, dst).await;
            });
        }
    });

    (proxy_addr, stop)
}

struct PanningStickSweep {
    start: Instant,
}

impl InputSource for PanningStickSweep {
    fn poll(&mut self) -> InputState {
        let t = self.start.elapsed().as_secs_f32();
        // Strong sweeping camera pan across +-70% right stick so optical flow locks fast.
        let phase = t * 2.2;
        let rx = (phase.sin() * 23_000.0).round() as i16;
        let ry = ((phase * 0.5).cos() * 7_500.0).round() as i16;
        InputState {
            rx,
            ry,
            ..Default::default()
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase4_host_vision_calibrates_gain_masks_hud_and_unlocks_menu_over_150ms_rtt() {
    let drm = Path::new("/dev/dri/renderD128");
    if !drm.exists() {
        return;
    }

    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("client").unwrap();
    let host = HostEndpoint::bind(loopback(0), &host_id, set_of(client_id.fingerprint), false).unwrap();
    let (proxy_addr, stop_proxy) = spawn_150ms_rtt_proxy(host.local_addr()).await;

    let menu_freeze = Arc::new(AtomicBool::new(false));
    let opts = HostVideoOptions {
        capture_mode: CaptureMode::InteractiveTestPattern,
        drm_device: drm.to_path_buf(),
        restore_token_path: std::env::temp_dir().join("cellwarp_phase4_rt.txt"),
        default_config: VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::Off,
        },
        enable_pacing: false,
        enable_fec: false,
        audio_mode: AudioCaptureMode::None,
        warp_config: WarpStreamConfig {
            enabled: true,
            overscan_pct: 8,
            fov_deg: 90,
            hud_mask_enabled: true,
            ..Default::default()
        },
        interactive_scene_freeze: Some(menu_freeze.clone()),
        ..Default::default()
    };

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

    let client = ClientEndpoint::bind(loopback(0), &client_id, set_of(host_id.fingerprint), false).unwrap();
    let conn = client.connect(proxy_addr, "host").await.unwrap();
    let (quic_conn, mut ctrl) = conn.split();

    let mut session = ClientSession::new(ClientSessionConfig {
        poll_rate_hz: 1000,
        uplink_rate_hz: 250,
        client_name: "phase4-e2e".to_string(),
        ring_capacity: 2048,
    });
    let _hello = session.handshake(&mut ctrl).await.unwrap();

    let accepted_warp = ClientSession::negotiate_warp(
        &mut ctrl,
        WarpStreamConfig {
            enabled: true,
            overscan_pct: 8,
            fov_deg: 90,
            hud_mask_enabled: true,
            nominal_width: 1280,
            nominal_height: 720,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(accepted_warp.overscan_pct, 8);

    let accepted_video = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::Off,
        },
    )
    .await
    .unwrap();
    assert_eq!((accepted_video.width, accepted_video.height), (1488, 848));

    let (_ctrl_tx, _ctrl_rx) = ctrl.into_split().await.unwrap();
    let mut v_dec = VaapiVideoDecoder::new(drm).unwrap();
    v_dec.configure(&accepted_video).unwrap();
    let mut reassembler = FrameReassembler::default();

    let mut warp_ctrl = ClientWarpController::new();
    warp_ctrl.configure(&accepted_warp, &accepted_video);

    let start = Instant::now();
    let (stop_tx, stop_rx) = watch::channel(false);
    let poller = tokio::spawn(run_local_poller(
        session.ring_buffer(),
        PanningStickSweep { start },
        1000,
        start,
        stop_rx,
    ));

    let mut uplink_tick = tokio::time::interval(Duration::from_millis(4)); // 250 Hz uplink
    let mut warp_120hz_tick = tokio::time::interval(Duration::from_micros(8_333)); // 120 Hz warp refresh
    let mut net_fb_tick = tokio::time::interval(Duration::from_millis(25));

    let mut decoded_frames = 0u32;
    let mut latest_ack_seq = 0u32;
    let mut warp_ticks_phase_a = 0u64;
    let mut max_uv_shift_x = 0.0f32;
    let mut peak_conf = 0.0f32;
    let mut locked_gain_x = 0.0f32;
    let mut latest_hud_texels: Option<(u8, u8, Vec<u8>)> = None;

    // Phase A: 2.3s active panning under 150 ms cellular RTT.
    let phase_a_end = Instant::now() + Duration::from_millis(2_300);
    while Instant::now() < phase_a_end {
        tokio::select! {
            _ = uplink_tick.tick() => {
                let ts = start.elapsed().as_micros() as u32;
                let _ = session.send_uplink_tick(&quic_conn, ts);
            }
            _ = net_fb_tick.tick() => {
                let nf = reassembler.build_network_feedback();
                let _ = quic_conn.send_datagram(Bytes::copy_from_slice(nf.as_wire_bytes()));
            }
            _ = warp_120hz_tick.tick() => {
                let ring = session.ring_buffer();
                let guard = ring.lock().unwrap();
                let out = warp_ctrl.compute_reprojection(
                    &guard,
                    latest_ack_seq,
                    start.elapsed().as_micros() as u32,
                );
                warp_ticks_phase_a += 1;
                max_uv_shift_x = max_uv_shift_x.max(out.uv_shift[0].abs());
                if let Some(m) = warp_ctrl.take_dirty_hud_mask() {
                    if warp_ctrl.hud_active_tiles() > 0 {
                        latest_hud_texels = Some(m);
                    }
                }
            }
            dgram = quic_conn.read_datagram() => {
                let Ok(bytes) = dgram else { break };
                match bytes.first().copied() {
                    Some(t) if t == DatagramType::DownlinkWarpTelemetry as u8 => {
                        if let Ok(wt) = DownlinkWarpTelemetryDatagram::from_wire_bytes(&bytes) {
                            warp_ctrl.on_warp_telemetry(wt);
                            if wt.confidence() > peak_conf {
                                peak_conf = wt.confidence();
                                locked_gain_x = wt.gain_x_uv_per_s();
                            }
                        }
                    }
                    Some(t) if t == DatagramType::DownlinkHudMask as u8 => {
                        if let Ok((hdr, pl)) = DownlinkHudMaskHeader::split_from_wire_bytes(&bytes) {
                            let _ = warp_ctrl.on_hud_mask_datagram(hdr, pl);
                        }
                    }
                    Some(t) if t == DatagramType::DownlinkVideoSlice as u8 => {
                        if let Ok((hdr, pl)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) {
                            if let Some(enc) = reassembler
                                .push_slice(hdr, pl, start.elapsed().as_micros() as u32)
                                .filter(|f| f.chain_clean)
                            {
                                if let Ok(Some(dec)) = v_dec.decode(&enc, start.elapsed().as_micros() as u32) {
                                    decoded_frames += 1;
                                    latest_ack_seq = dec.meta.ack_input_seq;
                                    let fb = reassembler.build_feedback(&dec.meta, false);
                                    let _ = quic_conn.send_datagram(Bytes::copy_from_slice(fb.as_wire_bytes()));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Phase B: simulate opening a static menu (stick moves, background frozen) for 1.1s -> auto-unlock!
    menu_freeze.store(true, Ordering::Release);
    let mut unlocked_shift = f32::MAX;
    let phase_b_end = Instant::now() + Duration::from_millis(1_100);
    while Instant::now() < phase_b_end {
        tokio::select! {
            _ = uplink_tick.tick() => {
                let ts = start.elapsed().as_micros() as u32;
                let _ = session.send_uplink_tick(&quic_conn, ts);
            }
            _ = net_fb_tick.tick() => {
                let nf = reassembler.build_network_feedback();
                let _ = quic_conn.send_datagram(Bytes::copy_from_slice(nf.as_wire_bytes()));
            }
            _ = warp_120hz_tick.tick() => {
                let ring = session.ring_buffer();
                let guard = ring.lock().unwrap();
                let out = warp_ctrl.compute_reprojection(
                    &guard,
                    latest_ack_seq,
                    start.elapsed().as_micros() as u32,
                );
                unlocked_shift = out.uv_shift[0];
            }
            dgram = quic_conn.read_datagram() => {
                let Ok(bytes) = dgram else { break };
                if bytes.first().copied() == Some(DatagramType::DownlinkWarpTelemetry as u8) {
                    if let Ok(wt) = DownlinkWarpTelemetryDatagram::from_wire_bytes(&bytes) {
                        warp_ctrl.on_warp_telemetry(wt);
                    }
                }
            }
        }
    }

    let _ = stop_tx.send(true);
    let _ = poller.await;
    stop_proxy.store(true, Ordering::Relaxed);
    quic_conn.close(0u32.into(), b"done");
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;

    let (gw, gh, texels) = latest_hud_texels
        .clone()
        .expect("expected static HUD mask datagram during panning");
    let has_mask_in = |rx0: usize, rx1: usize, ry0: usize, ry1: usize| -> usize {
        let mut count = 0;
        for y in ry0..ry1.min(usize::from(gh)) {
            for x in rx0..rx1.min(usize::from(gw)) {
                if texels[y * usize::from(gw) + x] > 128 {
                    count += 1;
                }
            }
        }
        count
    };
    let tl_hud = has_mask_in(2, 28, 1, 16);
    let tr_hud = has_mask_in(100, 125, 1, 14);
    let sub_hud = has_mask_in(28, 100, 58, 70);
    let clean_bg = has_mask_in(20, 48, 22, 34);

    println!(
        "[Phase4 Warp+Cal+HUD] decoded={}, warp_ticks_120hz={}, peak_conf={:.2}, gain_x={:.3}, max_uv_shift={:.4}, tl_hud={}, tr_hud={}, sub_hud={}, clean_bg={}, menu_unlock_conf={:.2}, unlocked_shift={:.4}",
        decoded_frames,
        warp_ticks_phase_a,
        peak_conf,
        locked_gain_x,
        max_uv_shift_x,
        tl_hud,
        tr_hud,
        sub_hud,
        clean_bg,
        warp_ctrl.confidence(),
        unlocked_shift,
    );

    assert!(decoded_frames >= 80, "expected continuous encoded/decoded frames, got {decoded_frames}");
    assert!(warp_ticks_phase_a >= 220, "expected >=120 Hz warp refresh rate, got {warp_ticks_phase_a}");
    assert!(peak_conf >= 0.55, "expected high optical-flow lock confidence, got {peak_conf}");
    assert!(
        (0.45..=1.15).contains(&locked_gain_x),
        "expected calibrated gain_x near 0.75 UV/s, got {locked_gain_x}"
    );
    assert!(max_uv_shift_x > 0.018, "expected active UV reprojection during 150ms RTT, got {max_uv_shift_x}");
    assert!(tl_hud > 0 && tr_hud > 0 && sub_hud > 0, "expected HUD mask to lock corner UIs and subtitles");
    assert_eq!(clean_bg, 0, "expected background camera-panning tiles to stay unmasked");
    assert!(
        warp_ctrl.confidence() < 0.25 && unlocked_shift.abs() < 0.005,
        "expected menu freeze auto-unlock, got conf={} shift={}",
        warp_ctrl.confidence(),
        unlocked_shift
    );
}
