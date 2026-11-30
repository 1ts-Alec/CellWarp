//! Real RX 6750 XT GPU zero-copy integration test:
//! `GbmTestPatternSource` VRAM DMA-BUF -> `VaapiHevcEncoder` (NV12 & P010,
//! rolling intra-refresh, ROI QP delta maps, packed VPS/SPS/PPS) -> mTLS QUIC
//! (`1200`-byte MTU) -> `FrameReassembler` -> `VaapiVideoDecoder` -> `UplinkFeedbackDatagram`.

#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_client::{
    ClientSession, ClientSessionConfig, DecodedFrameData, FrameReassembler, VideoDecoder,
};
use cellwarp_client_cli::decode::VaapiVideoDecoder;
use cellwarp_host::capture::mailbox::SingleSlotMailbox;
use cellwarp_host::capture::DmaBufFrame;
use cellwarp_host::encode::hevc_headers::scan_annex_b_nal_types;
use cellwarp_host::encode::pipeline::{slice_and_send_frame, VideoPipelineStats};
use cellwarp_host::encode::vaapi::GbmTestPatternSource;
use cellwarp_host::encode::{create_best_encoder, probe_gpu_capabilities, FrameParams, RefreshRequest};
use cellwarp_host::input_rx::HostInputReceiver;
use cellwarp_host::uinput::MockVirtualGamepad;
use cellwarp_protocol::control::ControlMessage;
use cellwarp_protocol::input::{AntiDeadzoneConfig, InputState};
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};
use cellwarp_protocol::wire::{
    DatagramType, DownlinkVideoSliceHeader, UplinkFeedbackDatagram, FEEDBACK_FLAG_REQUEST_IDR,
    PROTOCOL_VERSION, VIDEO_FLAG_IDR, VIDEO_FLAG_INTRA_REFRESH,
};
use cellwarp_transport::{
    effective_max_video_payload, CertFingerprint, ClientEndpoint, DeviceIdentity, HostEndpoint,
};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
    let mut s = HashSet::new();
    s.insert(fp);
    s
}

#[test]
fn rx6750xt_exposes_hevc_rolling_ir_and_roi_qp_delta() {
    let drm = Path::new("/dev/dri/renderD128");
    let caps = probe_gpu_capabilities(drm).expect("probe RX 6750 XT VAAPI caps");
    println!("GPU caps: {caps:?}");

    assert!(caps.supported_codecs.contains(&VideoCodec::Hevc));
    assert!(caps.supports_rolling_intra_refresh);
    assert!(caps.roi_rc_qp_delta);
    assert!(caps.max_roi_regions >= 3);
    assert_eq!(caps.hevc_ctu_size, 64);
}

async fn run_gpu_pipeline_for_format(pix_fmt: PixelFormat) {
    let drm = Path::new("/dev/dri/renderD128");
    let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
    let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

    let host = HostEndpoint::bind(
        loopback(0),
        &host_id,
        set_of(client_id.fingerprint),
        false,
    )
    .unwrap();
    let client = ClientEndpoint::bind(
        loopback(0),
        &client_id,
        set_of(host_id.fingerprint),
        false,
    )
    .unwrap();

    let host_addr = host.local_addr();
    let offer = VideoStreamConfig {
        codec: VideoCodec::Hevc,
        pixel_format: pix_fmt,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 2500,
        intra_refresh_frames: 45,
        roi_preset: RoiPreset::DefaultGameplay,
    };

    let host_task = tokio::spawn(async move {
        let conn = host.accept_connection().await.unwrap().unwrap();
        let (quic_conn, mut ctrl) = conn.split();
        let start = Instant::now();

        let hello = ctrl.recv().await.unwrap();
        assert!(matches!(hello, ControlMessage::ClientHello { .. }));
        ctrl.send(&ControlMessage::ServerHello {
            protocol_version: PROTOCOL_VERSION,
            max_datagram_payload: effective_max_video_payload(&quic_conn).unwrap() as u16,
            negotiated_input_rate_hz: 250,
        })
        .await
        .unwrap();

        let vid_offer = ctrl.recv().await.unwrap();
        let ControlMessage::VideoOffer(cfg) = vid_offer else {
            panic!("expected VideoOffer");
        };
        ctrl.send(&ControlMessage::VideoAccept(cfg)).await.unwrap();

        let latest_input_seq = Arc::new(AtomicU32::new(0));
        let idr_requested = Arc::new(AtomicBool::new(false));
        let mut input_rx = HostInputReceiver::with_shared_seq(
            MockVirtualGamepad::new(),
            AntiDeadzoneConfig::default(),
            latest_input_seq.clone(),
        );

        let mailbox = Arc::new(SingleSlotMailbox::<DmaBufFrame>::new());
        let mut encoder = create_best_encoder(drm, cfg).unwrap();
        let mut gbm_src =
            GbmTestPatternSource::new(drm, u32::from(cfg.width), u32::from(cfg.height)).unwrap();

        let max_payload = effective_max_video_payload(&quic_conn).unwrap();
        let mut pipe_stats = VideoPipelineStats::default();
        let mut feedback_acks = Vec::new();
        let mut saw_idr_request_feedback = false;

        // Run 60 sequential frames synchronously with input & feedback handling.
        for frame_num in 0..60u32 {
            // Ensure frame 0 sees the initial uplink input and frame 40 sees client's IDR request.
            let sync_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let need_wait = (frame_num == 0 && latest_input_seq.load(Ordering::Acquire) == 0)
                    || (frame_num == 40 && !saw_idr_request_feedback);
                let timeout = if need_wait {
                    Duration::from_millis(10)
                } else {
                    Duration::from_millis(1)
                };
                match tokio::time::timeout(timeout, quic_conn.read_datagram()).await {
                    Ok(Ok(bytes)) => match bytes.first().copied() {
                        Some(t) if t == DatagramType::UplinkInput as u8 => {
                            let _ = input_rx.handle_datagram(&bytes);
                        }
                        Some(t) if t == DatagramType::UplinkFeedback as u8 => {
                            let fb = UplinkFeedbackDatagram::from_wire_bytes(&bytes).unwrap();
                            if (fb.flags & FEEDBACK_FLAG_REQUEST_IDR) != 0 {
                                idr_requested.store(true, Ordering::Release);
                                saw_idr_request_feedback = true;
                            }
                            feedback_acks.push((
                                fb.ack_frame_id.get(),
                                fb.ack_input_seq.get(),
                                fb.host_encode_ts_us.get(),
                            ));
                        }
                        _ => {}
                    },
                    _ => {
                        let satisfied = (frame_num != 0
                            || latest_input_seq.load(Ordering::Acquire) != 0)
                            && (frame_num != 40 || saw_idr_request_feedback);
                        if satisfied || Instant::now() >= sync_deadline {
                            break;
                        }
                    }
                }
            }

            let dma_frame = gbm_src.next_frame().unwrap();
            let _ = mailbox.publish(dma_frame);
            let claimed = mailbox.try_take().unwrap();
            let t_claim = claimed.capture_time;
            let force_idr = idr_requested.swap(false, Ordering::AcqRel);
            let ack_seq = latest_input_seq.load(Ordering::Acquire);
            let host_ts = start.elapsed().as_micros() as u32;

            let encoded = encoder
                .encode_dmabuf(
                    &claimed,
                    FrameParams {
                        frame_id: frame_num,
                        ack_input_seq: ack_seq,
                        host_encode_ts_us: host_ts,
                        refresh: if force_idr { RefreshRequest::Idr } else { RefreshRequest::None },
                    },
                )
                .unwrap();
            drop(claimed);

            let slices = slice_and_send_frame(&quic_conn, &encoded, max_payload).unwrap();
            let c2s_us = t_claim.elapsed().as_micros() as u64;

            pipe_stats.frames_encoded += 1;
            pipe_stats.slices_sent += u64::from(slices);
            if encoded.is_idr {
                pipe_stats.idr_frames += 1;
            }
            if encoded.intra_refresh {
                pipe_stats.intra_refresh_frames += 1;
            }
            pipe_stats.total_encoded_bytes += encoded.data.len() as u64;
            pipe_stats.total_encode_us += encoded.encode_duration.as_micros() as u64;
            pipe_stats.total_capture_to_socket_us += c2s_us;
            pipe_stats.max_capture_to_socket_us =
                pipe_stats.max_capture_to_socket_us.max(c2s_us);

            let _ = frame_num;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        // Drain final feedback datagrams from client.
        let drain_deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < drain_deadline && feedback_acks.len() < 60 {
            if let Ok(Ok(bytes)) =
                tokio::time::timeout(Duration::from_millis(20), quic_conn.read_datagram()).await
            {
                if bytes.first().copied() == Some(DatagramType::UplinkFeedback as u8) {
                    let fb = UplinkFeedbackDatagram::from_wire_bytes(&bytes).unwrap();
                    feedback_acks.push((
                        fb.ack_frame_id.get(),
                        fb.ack_input_seq.get(),
                        fb.host_encode_ts_us.get(),
                    ));
                }
            }
        }

        host.close();
        (pipe_stats, feedback_acks, saw_idr_request_feedback)
    });

    let conn = client.connect(host_addr, "host").await.unwrap();
    let (quic_conn, mut ctrl) = conn.split();

    let mut session = ClientSession::new(ClientSessionConfig::default());
    let _hello = session.handshake(&mut ctrl).await.unwrap();
    let accepted = ClientSession::negotiate_video(&mut ctrl, offer).await.unwrap();

    let mut decoder = VaapiVideoDecoder::new(drm).unwrap();
    decoder.configure(&accepted).unwrap();

    let mut reassembler = FrameReassembler::default();
    let client_start = Instant::now();
    let mut decoded_frames = 0u32;
    let mut sent_input_seq;
    let mut idr_frame_ids = Vec::new();
    let mut non_idr_sizes = Vec::new();

    // Send initial input sample so frame 0 sees ack_input_seq >= 1.
    let ts_init = client_start.elapsed().as_micros() as u32;
    session.record_local_sample(ts_init, InputState { rx: 100, ..Default::default() });
    sent_input_seq = session.send_uplink_tick(&quic_conn, ts_init).unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    while decoded_frames < 60 {
        let bytes = tokio::time::timeout(Duration::from_secs(5), quic_conn.read_datagram())
            .await
            .expect("timed out waiting for video slice")
            .unwrap();

        if bytes.first().copied() != Some(DatagramType::DownlinkVideoSlice as u8) {
            continue;
        }
        let (hdr, payload) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes).unwrap();
        let recv_us = client_start.elapsed().as_micros() as u32;

        let Some(encoded) = reassembler.push_slice(hdr, payload, recv_us) else {
            continue;
        };

        let nals = scan_annex_b_nal_types(&encoded.data);
        if encoded.frame_id == 0 || (encoded.flags & VIDEO_FLAG_IDR) != 0 {
            assert!(nals.contains(&32), "IDR frame {} missing VPS (32): {nals:?}", encoded.frame_id);
            assert!(nals.contains(&33), "IDR frame {} missing SPS (33): {nals:?}", encoded.frame_id);
            assert!(nals.contains(&34), "IDR frame {} missing PPS (34): {nals:?}", encoded.frame_id);
            assert!(nals.contains(&19), "IDR frame {} missing IDR slice (19): {nals:?}", encoded.frame_id);
            idr_frame_ids.push(encoded.frame_id);
        } else {
            assert!(!nals.contains(&19), "unexpected periodic IDR at frame {}", encoded.frame_id);
            assert!((encoded.flags & VIDEO_FLAG_INTRA_REFRESH) != 0);
            non_idr_sizes.push(encoded.data.len());
        }

        let decode_ts_us = client_start.elapsed().as_micros() as u32;
        let decoded = decoder
            .decode(&encoded, decode_ts_us)
            .unwrap()
            .expect("low-delay HEVC decoder must output frame immediately");

        assert_eq!(decoded.meta.width, 1280);
        assert_eq!(decoded.meta.height, 720);
        assert!(decoded.meta.ack_input_seq >= 1);
        let DecodedFrameData::Rgba8(ref rgba) = decoded.data else {
            panic!("expected Rgba8 decoded output");
        };
        assert_eq!(rgba.len(), 1280 * 720 * 4);
        assert!(rgba.iter().any(|&b| b != 0 && b != 255), "decoded frame appears blank");

        // Request an explicit IDR recovery frame right after decoding frame 39.
        let req_idr = encoded.frame_id == 39;
        let fb = reassembler.build_feedback(&decoded.meta, req_idr);
        quic_conn
            .send_datagram(Bytes::copy_from_slice(fb.as_wire_bytes()))
            .unwrap();

        // Advance input sequence on every decoded frame.
        let ts_us = client_start.elapsed().as_micros() as u32;
        session.record_local_sample(
            ts_us,
            InputState {
                rx: 100 + (decoded_frames as i16),
                ..Default::default()
            },
        );
        sent_input_seq = session.send_uplink_tick(&quic_conn, ts_us).unwrap().unwrap();
        decoded_frames += 1;
    }

    let (stats, feedback_acks, saw_idr_req) = host_task.await.unwrap();
    client.close();

    println!(
        "[{pix_fmt:?}] frames={}, idr_frames={}, ir_frames={}, avg_encode_ms={:.2}, avg_capture_to_socket_ms={:.2}, max_c2s_ms={:.2}, hw_decode={}, sent_input_seq={}, fb_acks={}",
        stats.frames_encoded,
        stats.idr_frames,
        stats.intra_refresh_frames,
        stats.avg_encode_ms(),
        stats.avg_capture_to_socket_ms(),
        (stats.max_capture_to_socket_us as f64) / 1000.0,
        decoder.is_using_hardware_vaapi(),
        sent_input_seq,
        feedback_acks.len(),
    );

    assert_eq!(stats.frames_encoded, 60);
    assert_eq!(stats.idr_frames, 2, "expected IDR only on frame 0 and feedback-requested recovery frame, got {idr_frame_ids:?}");
    assert_eq!(idr_frame_ids[0], 0);
    assert!(idr_frame_ids[1] >= 40, "expected recovery IDR at/after frame 40, got {idr_frame_ids:?}");
    assert!(saw_idr_req);
    assert_eq!(stats.intra_refresh_frames, 58);
    assert!(!non_idr_sizes.is_empty());
    assert!(feedback_acks.iter().any(|&(fid, aseq, ts)| fid > 0 && aseq >= 1 && ts > 0));
    assert!(
        stats.avg_capture_to_socket_ms() < 8.0,
        "average capture-to-socket latency {:.2}ms exceeded 8.0ms target",
        stats.avg_capture_to_socket_ms()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rx6750xt_zero_copy_nv12_and_p010_hevc_pipeline_sub8ms() {
    run_gpu_pipeline_for_format(PixelFormat::Nv12).await;
    run_gpu_pipeline_for_format(PixelFormat::P010).await;
}
