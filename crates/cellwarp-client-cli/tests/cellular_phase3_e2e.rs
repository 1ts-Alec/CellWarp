//! Real RX 6750 XT Phase 3 cellular link survival end-to-end tests:
//! Host Packet Pacer + SCReAM OWD-gradient CC + Adaptive RS/XOR FEC +
//! Dynamic 60->40->30 FPS stepping + Stereo Opus audio with in-band FEC,
//! evaluated across simulated cellular loss, jitter, and 8 Mbps -> 1.1 Mbps -> 6 Mbps swings.

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_client::{
    AudioJitterBuffer, ClientSession, ClientSessionConfig, FrameReassembler, VideoDecoder,
};
use cellwarp_client_cli::audio::{step_audio_playout, OpusAudioDecoder};
use cellwarp_client_cli::decode::VaapiVideoDecoder;
use cellwarp_host::audio::AudioCaptureMode;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_host::{serve_session_with_video, HostVideoOptions};
use cellwarp_protocol::control::{AudioStreamConfig, ControlMessage};
use cellwarp_protocol::input::{AntiDeadzoneConfig, InputState};
use cellwarp_protocol::scream::ScreamConfig;
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};
use cellwarp_protocol::wire::{DatagramType, DownlinkAudioHeader, DownlinkVideoSliceHeader};
use cellwarp_transport::{CertFingerprint, ClientEndpoint, DeviceIdentity, HostEndpoint};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
    let mut s = HashSet::new();
    s.insert(fp);
    s
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Spawns an async UDP proxy simulating either fixed cellular loss+jitter OR a dynamic
/// token-bucket bottleneck (`bandwidth_bps` updated live over time, queueing packets up to
/// a shallow drop-tail ceiling so SCReAM sees realistic OWD queue growth).
async fn spawn_dynamic_cellular_proxy(
    host_addr: SocketAddr,
    downlink_bps: Arc<AtomicU64>,
    drop_mod_downlink: u64,
    base_one_way_ms: u64,
) -> (SocketAddr, Arc<AtomicBool>) {
    let client_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let host_facing = Arc::new(UdpSocket::bind(loopback(0)).await.unwrap());
    let proxy_addr = client_facing.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let client_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    // Uplink: client -> host with symmetric baseline latency.
    let cf_up = client_facing.clone();
    let hf_up = host_facing.clone();
    let caddr_up = client_addr.clone();
    let stop_up = stop.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while !stop_up.load(Ordering::Relaxed) {
            let Ok(Ok((len, src))) =
                tokio::time::timeout(Duration::from_millis(50), cf_up.recv_from(&mut buf)).await
            else {
                continue;
            };
            *caddr_up.lock().await = Some(src);
            let payload = buf[..len].to_vec();
            let hf_s = hf_up.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(base_one_way_ms)).await;
                let _ = hf_s.send_to(&payload, host_addr).await;
            });
        }
    });

    // Downlink: host -> client through virtual serializing cellular link queue + optional loss.
    let cf_down = client_facing;
    let hf_down = host_facing;
    let caddr_down = client_addr;
    let stop_down = stop.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
        let mut pkt_seq = 0u64;
        // Virtual wire serialization cursor models a bottleneck tower queue cleanly without blocking UDP recv.
        let mut wire_free_at = Instant::now();

        while !stop_down.load(Ordering::Relaxed) {
            let Ok(Ok((len, _))) =
                tokio::time::timeout(Duration::from_millis(50), hf_down.recv_from(&mut buf)).await
            else {
                continue;
            };
            let Some(dst) = *caddr_down.lock().await else {
                continue;
            };
            pkt_seq += 1;
            let is_short = (buf[0] & 0x80) == 0;
            // Warm up QUIC + initial frame 0 cleanly (first 25 packets), then apply cellular loss.
            if drop_mod_downlink > 0
                && is_short
                && pkt_seq > 25
                && rng.next_u64().is_multiple_of(drop_mod_downlink)
            {
                continue;
            }

            let bps = downlink_bps.load(Ordering::Relaxed).max(200_000);
            let ser_us = ((len as u64) * 8 * 1_000_000) / bps;
            let now = Instant::now();
            // Cap modeled tower bufferbloat queue at 140ms tail-drop (realistic LTE RLC buffer).
            if wire_free_at.saturating_duration_since(now) > Duration::from_millis(140) && is_short {
                continue;
            }
            let dep_time = wire_free_at.max(now) + Duration::from_micros(ser_us);
            wire_free_at = dep_time;
            let jitter_us = if base_one_way_ms > 5 && is_short {
                (rng.next_u64() % 4) * 1_000
            } else {
                0
            };
            let deliver_at = dep_time + Duration::from_millis(base_one_way_ms) + Duration::from_micros(jitter_us);
            let payload = buf[..len].to_vec();
            let cf_s = cf_down.clone();
            tokio::spawn(async move {
                let d = deliver_at.saturating_duration_since(Instant::now());
                if !d.is_zero() {
                    tokio::time::sleep(d).await;
                }
                let _ = cf_s.send_to(&payload, dst).await;
            });
        }
    });

    (proxy_addr, stop)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase3_pacer_and_fec_recover_under_cellular_loss_with_opus_audio() {
    let drm = Path::new("/dev/dri/renderD128");
    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

    let host = HostEndpoint::bind(loopback(0), &host_id, set_of(client_id.fingerprint), false).unwrap();
    let bw = Arc::new(AtomicU64::new(20_000_000)); // 20 Mbps clean capacity, ~8-10% packet drop
    let (proxy_addr, stop_proxy) = spawn_dynamic_cellular_proxy(host.local_addr(), bw, 11, 20).await;

    let opts = HostVideoOptions {
        capture_mode: CaptureMode::TestPattern,
        drm_device: drm.to_path_buf(),
        restore_token_path: std::env::temp_dir().join("cellwarp_phase3_rt1.txt"),
        default_config: VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 2_800,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        },
        enable_pacing: true,
        enable_fec: true,
        scream_config: ScreamConfig {
            enable_dynamic_fps: false,
            initial_bitrate_kbps: 2_800,
            ..Default::default()
        },
        audio_mode: AudioCaptureMode::TestTone,
        audio_bitrate_kbps: 48,
        silence_suppression: true,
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

    let session = ClientSession::new(ClientSessionConfig::default());
    let _hello = session.handshake(&mut ctrl).await.unwrap();
    let video_cfg = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            bitrate_kbps: 2_800,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let audio_cfg = ClientSession::negotiate_audio(&mut ctrl, AudioStreamConfig::default())
        .await
        .unwrap();
    assert!(audio_cfg.enabled);

    let mut v_dec = VaapiVideoDecoder::new(drm).unwrap();
    v_dec.configure(&video_cfg).unwrap();
    let mut a_dec = OpusAudioDecoder::new(audio_cfg.sample_rate_hz, audio_cfg.channels).unwrap();
    let mut jb = AudioJitterBuffer::new(2, 12, 960);

    let mut reassembler = FrameReassembler::default();
    let start = Instant::now();
    let mut decoded_frames = 0u32;
    let mut audio_decoded_frames = 0u64;
    let mut audio_non_silent_frames = 0u64;
    let mut slice_tx_times: HashMap<u32, Vec<u32>> = HashMap::new();

    let mut net_fb_tick = tokio::time::interval(Duration::from_millis(25));
    let mut audio_tick = tokio::time::interval(Duration::from_millis(20));
    let mut input_tick = tokio::time::interval(Duration::from_millis(8));
    let deadline = Instant::now() + Duration::from_secs(12);

    while decoded_frames < 50 && Instant::now() < deadline {
        tokio::select! {
            _ = input_tick.tick() => {
                let ts = start.elapsed().as_micros() as u32;
                session.record_local_sample(ts, InputState::default());
            }
            _ = net_fb_tick.tick() => {
                let net_fb = reassembler.build_network_feedback();
                let _ = quic_conn.send_datagram(Bytes::copy_from_slice(net_fb.as_wire_bytes()));
            }
            _ = audio_tick.tick() => {
                if let Some((_, peak)) = step_audio_playout(&mut jb, &mut a_dec, None) {
                    audio_decoded_frames += 1;
                    if peak > 0.02 {
                        audio_non_silent_frames += 1;
                    }
                }
            }
            dgram = quic_conn.read_datagram() => {
                let Ok(bytes) = dgram else { break };
                match bytes.first().copied() {
                    Some(t) if t == DatagramType::DownlinkAudio as u8 => {
                        if let Ok((ahdr, apl)) = DownlinkAudioHeader::split_from_wire_bytes(&bytes) {
                            jb.push_packet(ahdr, apl);
                        }
                    }
                    Some(t) if t == DatagramType::DownlinkVideoSlice as u8 => {
                        let Ok((hdr, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
                            continue;
                        };
                        let tx_ts = hdr.host_encode_ts_us.get();
                        slice_tx_times.entry(hdr.frame_id.get()).or_default().push(tx_ts);

                        let now_us = start.elapsed().as_micros() as u32;
                        // v2 client contract: never decode a frame with a broken chain.
                        if let Some(encoded) = reassembler.push_slice(hdr, payload, now_us).filter(|f| f.chain_clean) {
                            match v_dec.decode(&encoded, now_us) {
                                Ok(Some(decoded)) => {
                                    decoded_frames += 1;
                                    let fb = reassembler.build_feedback(&decoded.meta, false);
                                    let _ = quic_conn.send_datagram(Bytes::copy_from_slice(fb.as_wire_bytes()));
                                }
                                Ok(None) => {}
                                Err(_) => {
                                    reassembler.note_decode_error();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let fec_recovered = reassembler.total_fec_recovered_slices();
    let max_paced_span_ms = slice_tx_times
        .values()
        .filter(|v| v.len() >= 4)
        .filter_map(|v| {
            let min = *v.iter().min()?;
            let max = *v.iter().max()?;
            Some(f64::from(max.wrapping_sub(min)) / 1000.0)
        })
        .fold(0.0f64, f64::max);
    let audio_stats = jb.stats();

    println!(
        "[Phase3 Loss+FEC+Audio] decoded_frames={}, dropped_frames={}, fec_recovered_slices={}, max_paced_span_ms={:.2}, audio_decoded={}, audio_non_silent={}, audio_stats={:?}",
        decoded_frames,
        reassembler.total_frames_dropped(),
        fec_recovered,
        max_paced_span_ms,
        audio_decoded_frames,
        audio_non_silent_frames,
        audio_stats,
    );

    stop_proxy.store(true, Ordering::Relaxed);
    quic_conn.close(0u32.into(), b"done");
    drop(ctrl);
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;

    assert!(decoded_frames >= 45, "expected >=45 decoded frames, got {decoded_frames}");
    assert!(fec_recovered > 0, "expected adaptive RS/XOR FEC to recover dropped video slices");
    assert!(max_paced_span_ms > 4.0, "expected host pacer to spread multi-slice frames across interval (got {max_paced_span_ms:.2}ms)");
    assert!(audio_decoded_frames >= 15 && audio_non_silent_frames >= 10, "expected stereo Opus audio decode across cellular loss");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase3_scream_throttles_owd_and_steps_fps_without_bufferbloat_stall() {
    let drm = Path::new("/dev/dri/renderD128");
    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

    let host = HostEndpoint::bind(loopback(0), &host_id, set_of(client_id.fingerprint), false).unwrap();
    // Dynamic link: starts at 8 Mbps -> drops to 1.05 Mbps -> recovers to 6.5 Mbps.
    let bw = Arc::new(AtomicU64::new(8_000_000));
    let (proxy_addr, stop_proxy) = spawn_dynamic_cellular_proxy(host.local_addr(), bw.clone(), 0, 20).await;

    let opts = HostVideoOptions {
        capture_mode: CaptureMode::TestPattern,
        drm_device: drm.to_path_buf(),
        restore_token_path: std::env::temp_dir().join("cellwarp_phase3_rt2.txt"),
        default_config: VideoStreamConfig {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 3_500,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        },
        enable_pacing: true,
        enable_fec: false, // keep rate sweep isolated cleanly for SCReAM verification
        scream_config: ScreamConfig {
            min_bitrate_kbps: 900,
            max_bitrate_kbps: 6_500,
            initial_bitrate_kbps: 3_500,
            initial_fps: 60,
            qdelay_target_us: 22_000,
            trend_thresh_us_per_s: 15_000,
            fps_step_down_40_kbps: 2_200,
            fps_step_down_30_kbps: 1_500,
            fps_step_up_40_kbps: 1_800,
            fps_step_up_60_kbps: 2_300,
            step_down_hold_ms: 400,
            step_up_hold_ms: 550,
            enable_dynamic_fps: true,
            ..Default::default()
        },
        audio_mode: AudioCaptureMode::None,
        audio_bitrate_kbps: 48,
        silence_suppression: true,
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

    let session = ClientSession::new(ClientSessionConfig::default());
    let _hello = session.handshake(&mut ctrl).await.unwrap();
    let video_cfg = ClientSession::negotiate_video(
        &mut ctrl,
        VideoStreamConfig {
            bitrate_kbps: 3_500,
            fps: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let (_ctrl_tx, mut ctrl_rx) = ctrl.into_split().await.unwrap();
    let adaptations = Arc::new(Mutex::new(Vec::<(u64, u16, u32)>::new()));
    let adapt_log = adaptations.clone();
    let start = Instant::now();
    let adapt_task = tokio::spawn(async move {
        while let Ok(msg) = ctrl_rx.recv().await {
            if let ControlMessage::StreamAdaptation {
                target_fps,
                target_bitrate_kbps,
                ..
            } = msg
            {
                let ms = start.elapsed().as_millis() as u64;
                adapt_log.lock().await.push((ms, target_fps, target_bitrate_kbps));
            }
        }
    });

    let mut v_dec = VaapiVideoDecoder::new(drm).unwrap();
    v_dec.configure(&video_cfg).unwrap();
    let mut reassembler = FrameReassembler::default();
    let mut net_fb_tick = tokio::time::interval(Duration::from_millis(25));
    let mut decoded_frames = 0u32;
    let mut peak_qdelay_ms = 0.0f64;

    // Schedule dynamic link bandwidth swing:
    //  0.0..0.8s: 8.0 Mbps
    //  0.8..3.0s: 1.05 Mbps bottleneck -> SCReAM throttles + steps FPS down cleanly
    //  3.0..5.2s: 6.5 Mbps recovery -> queue drains + SCReAM ramps bitrate + steps FPS back up
    let bw_sched = bw.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        bw_sched.store(1_050_000, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(2_200)).await;
        bw_sched.store(6_500_000, Ordering::Relaxed);
    });

    let run_until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < run_until {
        tokio::select! {
            _ = net_fb_tick.tick() => {
                let net_fb = reassembler.build_network_feedback();
                peak_qdelay_ms = peak_qdelay_ms.max(f64::from(net_fb.owd_qdelay_us.get()) / 1000.0);
                let _ = quic_conn.send_datagram(Bytes::copy_from_slice(net_fb.as_wire_bytes()));
            }
            dgram = quic_conn.read_datagram() => {
                let Ok(bytes) = dgram else { break };
                if bytes.first().copied() != Some(DatagramType::DownlinkVideoSlice as u8) {
                    continue;
                }
                let Ok((hdr, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
                    continue;
                };
                // v2 client contract: never decode a frame with a broken chain.
                if let Some(encoded) = reassembler
                    .push_slice(hdr, payload, start.elapsed().as_micros() as u32)
                    .filter(|f| f.chain_clean)
                {
                    match v_dec.decode(&encoded, start.elapsed().as_micros() as u32) {
                        Ok(Some(decoded)) => {
                            decoded_frames += 1;
                            let fb = reassembler.build_feedback(&decoded.meta, false);
                            let _ = quic_conn.send_datagram(Bytes::copy_from_slice(fb.as_wire_bytes()));
                        }
                        Ok(None) => {}
                        Err(_) => {
                            reassembler.note_decode_error();
                        }
                    }
                }
            }
        }
    }

    let log = adaptations.lock().await.clone();
    let min_fps = log.iter().map(|x| x.1).min().unwrap_or(60);
    let min_kbps = log.iter().map(|x| x.2).min().unwrap_or(3_500);
    let final_fps = log.last().map(|x| x.1).unwrap_or(60);
    let final_kbps = log.last().map(|x| x.2).unwrap_or(0);

    println!(
        "[Phase3 SCReAM+DynFPS] decoded_frames={}, dropped={}, peak_qdelay_ms={:.2}, min_fps={}, min_kbps={}, final_fps={}, final_kbps={}, steps={:?}",
        decoded_frames,
        reassembler.total_frames_dropped(),
        peak_qdelay_ms,
        min_fps,
        min_kbps,
        final_fps,
        final_kbps,
        log,
    );

    adapt_task.abort();
    stop_proxy.store(true, Ordering::Relaxed);
    quic_conn.close(0u32.into(), b"done");
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;

    assert!(decoded_frames >= 100, "expected continuous frame flow through swing, got {decoded_frames}");
    assert!(min_kbps <= 2_100, "expected SCReAM OWD controller to throttle bitrate cleanly during 1.05 Mbps bottleneck, got {log:?}");
    assert!(min_fps <= 40, "expected dynamic FPS step down (<=40 fps), got {log:?}");
    assert!(final_kbps >= 2_200, "expected SCReAM recovery after bandwidth restored to 6.5 Mbps, got {log:?}");
}
