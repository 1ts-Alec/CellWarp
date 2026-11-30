//! CellWarp Linux CLI, cellular input bench, and Phase 2 hardware video client.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_client::{
    run_local_poller, AudioJitterBuffer, ClientSession, ClientSessionConfig, ClientWarpController,
    FrameReassembler, VideoDecoder, VideoRenderer,
};
use cellwarp_protocol::control::{AudioStreamConfig, ControlMessage};
use cellwarp_protocol::input::{buttons, InputDeduplicatorStats, InputState};
use cellwarp_protocol::video::{
    PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig,
};
use cellwarp_protocol::wire::{
    DatagramType, DownlinkAudioHeader, DownlinkHudMaskHeader, DownlinkVideoSliceHeader,
    DownlinkWarpTelemetryDatagram,
};
use cellwarp_telemetry::{ClientFrameTrace, TraceWriter};
use cellwarp_transport::{CertFingerprint, ClientEndpoint, DeviceIdentity};
use clap::{Parser, ValueEnum};
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliCodec {
    Hevc,
    Av1,
    H264,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliPixelFormat {
    Nv12,
    P010,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliRoiPreset {
    Off,
    DefaultGameplay,
    SubtitlesHeavy,
}

#[derive(Parser, Debug, Clone)]
#[command(name = "cellwarp-client-cli", about = "CellWarp client CLI & video viewer")]
struct Args {
    /// Host QUIC UDP address to connect to.
    #[arg(long, default_value = "127.0.0.1:47990")]
    server: SocketAddr,

    /// Server TLS SNI name (`localhost` or `host` for self-signed dev certs).
    #[arg(long, default_value = "host")]
    server_name: String,

    /// Directory where client Ed25519 certificate and private key are persisted.
    #[arg(long, default_value = ".cellwarp-client")]
    data_dir: PathBuf,

    /// Development mode: accept any host certificate without pinning.
    #[arg(long)]
    dev_pair: bool,

    /// Trusted host SHA-256 certificate fingerprint (repeatable).
    #[arg(long = "trust-host")]
    trusted_hosts: Vec<CertFingerprint>,

    /// Uplink input transmission cadence in Hz (125 or 250 recommended).
    #[arg(long, default_value_t = 250)]
    rate_hz: u16,

    /// Number of sequential 16-bit input ticks to stream in input-only bench mode.
    #[arg(long, default_value_t = 500)]
    count: u32,

    /// Optional 1-based packet index at which to trigger QUIC Connection Migration.
    #[arg(long)]
    migrate_at: Option<u32>,

    /// Exit non-zero if any unrecoverable input gap occurs or fewer than `--count`
    /// snapshots are reconstructed on the host.
    #[arg(long)]
    assert_zero_loss: bool,

    /// Print the client SHA-256 certificate fingerprint and exit.
    #[arg(long)]
    print_fingerprint: bool,

    /// Enable video streaming with a Vulkan (`ash` + `winit`) presentation window.
    #[arg(long)]
    video_window: bool,

    /// Enable video streaming & hardware VAAPI decoding without opening a window.
    #[arg(long)]
    headless_decode: bool,

    /// Stop after decoding N frames in `--headless-decode` mode (0 = run until disconnect).
    #[arg(long, default_value_t = 0)]
    video_frames: u32,

    /// DRM render node path for hardware VAAPI video decoding.
    #[arg(long, default_value = "/dev/dri/renderD128")]
    drm_device: PathBuf,

    /// Requested video codec.
    #[arg(long, value_enum, default_value_t = CliCodec::Hevc)]
    codec: CliCodec,

    /// Requested video pixel format (`nv12` = 8-bit, `p010` = 10-bit).
    #[arg(long, value_enum, default_value_t = CliPixelFormat::Nv12)]
    pixel_format: CliPixelFormat,

    /// Requested stream width.
    #[arg(long, default_value_t = 1280)]
    width: u16,

    /// Requested stream height.
    #[arg(long, default_value_t = 720)]
    height: u16,

    /// Requested capture/encode framerate.
    #[arg(long, default_value_t = 60)]
    fps: u16,

    /// Requested CBR video bitrate in kbps.
    #[arg(long, default_value_t = 2500)]
    bitrate_kbps: u32,

    /// Requested ROI QP map preset.
    #[arg(long, value_enum, default_value_t = CliRoiPreset::DefaultGameplay)]
    roi_preset: CliRoiPreset,

    /// Play stereo Opus audio over the default local speaker (`cpal`).
    #[arg(long)]
    audio_out: bool,

    /// Negotiate and decode stereo Opus audio headlessly without opening speaker hardware.
    #[arg(long)]
    headless_audio: bool,

    /// Requested stereo Opus bitrate in kbps (`32` to `64`).
    #[arg(long, default_value_t = 48)]
    audio_bitrate_kbps: u16,

    /// Linux evdev gamepad (`auto`, `off`, or `/dev/input/eventX`) polled at 1000 Hz.
    #[arg(long, default_value = "auto")]
    gamepad: String,

    /// Drive a synthetic smooth right-stick camera pan sweep for interactive Phase 4 testing.
    #[arg(long)]
    simulate_sweep: bool,

    /// Requested per-edge overscan percentage (`0..=10`; default `0` for desktop, `8` for interactive warp).
    #[arg(long, default_value_t = 0)]
    overscan_pct: u8,

    /// Horizontal camera FOV in degrees for perspective UV homography reprojection.
    #[arg(long, default_value_t = 90)]
    fov_deg: u16,

    /// Disable client-side 120 Hz right-stick UV reprojection.
    #[arg(long)]
    disable_warp: bool,

    /// Disable static HUD tile masking in the fragment shader.
    #[arg(long)]
    disable_hud_mask: bool,

    /// Evaluate 120 Hz warp integration & telemetry headlessly alongside `--headless-decode`.
    #[arg(long)]
    headless_warp: bool,

    /// Write per-frame client attribution CSV trace to this path.
    #[arg(long)]
    trace_out: Option<PathBuf>,

    /// Emit one CSV trace row every N decoded frames.
    #[arg(long, default_value_t = 1)]
    trace_every: u32,

    /// Periodic client stats log interval in milliseconds (0 = off).
    #[arg(long, default_value_t = 0)]
    stats_interval: u64,

    /// Stop automatically after N seconds in video mode (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    duration_secs: u64,

    /// Trigger QUIC connection migration after N seconds in video mode (0 = off).
    #[arg(long, default_value_t = 0)]
    migrate_at_secs: u64,

    /// Pair with the host: prints a PIN to enter with `cellwarp-host pair`,
    /// then remembers the host fingerprint in `<data-dir>/known_hosts.txt`.
    #[arg(long)]
    pair: bool,

    /// Name this device presents to the host when pairing.
    #[arg(long, default_value = "cellwarp-client-cli")]
    device_name: String,

    /// Print the host's app catalog and exit.
    #[arg(long)]
    list_apps: bool,

    /// Launch this catalog app after connecting (no-op if it is already running).
    #[arg(long)]
    app: Option<String>,

    /// End the host session (stop the game) on exit instead of leaving it
    /// running for a later resume.
    #[arg(long)]
    end_session_on_exit: bool,

    /// Ask the host to clock its headless virtual output at this refresh rate
    /// (sends `VirtualOutputOffer`; e.g. 120 for a 120 Hz panel).
    #[arg(long)]
    refresh_hz: Option<u16>,
}

fn build_video_offer(args: &Args) -> VideoStreamConfig {
    VideoStreamConfig {
        codec: match args.codec {
            CliCodec::Hevc => VideoCodec::Hevc,
            CliCodec::Av1 => VideoCodec::Av1,
            CliCodec::H264 => VideoCodec::H264,
        },
        pixel_format: match args.pixel_format {
            CliPixelFormat::Nv12 => PixelFormat::Nv12,
            CliPixelFormat::P010 => PixelFormat::P010,
        },
        width: args.width,
        height: args.height,
        fps: args.fps,
        bitrate_kbps: args.bitrate_kbps,
        intra_refresh_frames: 45,
        roi_preset: match args.roi_preset {
            CliRoiPreset::Off => RoiPreset::Off,
            CliRoiPreset::DefaultGameplay => RoiPreset::DefaultGameplay,
            CliRoiPreset::SubtitlesHeavy => RoiPreset::SubtitlesHeavy,
        },
    }
}

async fn run_input_bench(
    args: &Args,
    identity: &DeviceIdentity,
    trusted: HashSet<CertFingerprint>,
) -> anyhow::Result<()> {
    let bind_addr = match args.server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };

    let endpoint = ClientEndpoint::bind(bind_addr, identity, trusted, args.dev_pair)?;
    let conn = endpoint.connect(args.server, &args.server_name).await?;
    let (quic_conn, mut ctrl) = conn.split();

    let mut session = ClientSession::new(ClientSessionConfig {
        poll_rate_hz: 1000,
        uplink_rate_hz: args.rate_hz,
        client_name: "cellwarp-client-cli".to_string(),
        ring_capacity: 2048,
    });

    let hello = session.handshake(&mut ctrl).await?;
    info!(
        protocol = hello.protocol_version,
        max_datagram_payload = hello.max_datagram_payload,
        rate_hz = hello.negotiated_input_rate_hz,
        rtt_ms = quic_conn.rtt().as_secs_f64() * 1000.0,
        "connected to CellWarp host"
    );

    let start = Instant::now();
    let period = Duration::from_secs_f64(1.0 / (args.rate_hz.max(1) as f64));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    for seq in 1..=args.count {
        ticker.tick().await;
        let ts_us = start.elapsed().as_micros() as u32;

        let state = InputState {
            buttons: if seq % 40 == 10 { buttons::SOUTH } else { 0 },
            lt: (seq % 256) as u8,
            rt: ((seq * 2) % 256) as u8,
            lx: ((seq as i32 * 37) % 32767) as i16,
            ly: -(((seq as i32 * 29) % 32767) as i16),
            rx: -5000 + (seq as i16),
            ry: 5000 - (seq as i16),
        };

        session.record_local_sample(ts_us, state);
        session.send_uplink_tick(&quic_conn, ts_us)?;

        if args.migrate_at == Some(seq) {
            let new_addr = endpoint.migrate_to_new_socket(bind_addr)?;
            info!(seq, %new_addr, "triggered QUIC connection migration");
        }
    }

    tokio::time::sleep(Duration::from_millis(400)).await;
    let stats = ClientSession::request_stats(&mut ctrl).await?;

    println!(
        "Input Delivery Summary: sent={}, received_dgrams={}, applied_snapshots={}, recovered_from_history={}, duplicates_ignored={}, unrecoverable_gaps={}, last_applied_seq={}",
        args.count,
        stats.received_datagrams,
        stats.applied_snapshots,
        stats.recovered_from_history,
        stats.duplicates_ignored,
        stats.unrecoverable_gaps,
        stats.last_applied_seq,
    );

    quic_conn.close(0u32.into(), b"done");
    endpoint.close();

    if args.assert_zero_loss
        && (stats.unrecoverable_gaps > 0 || stats.applied_snapshots < u64::from(args.count))
    {
        anyhow::bail!(
            "cellular zero-loss check failed: gaps={}, applied={}/{}",
            stats.unrecoverable_gaps,
            stats.applied_snapshots,
            args.count
        );
    }

    Ok(())
}

#[cfg(target_os = "linux")]
async fn run_video_session(
    args: &Args,
    identity: &DeviceIdentity,
    trusted: HashSet<CertFingerprint>,
    mut renderer: Option<cellwarp_client_cli::render::VulkanWindowSink>,
) -> anyhow::Result<()> {
    let bind_addr = match args.server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };

    // Pre-initialize hardware VAAPI decoder and gamepad source before negotiating
    // the video stream so initial frames do not pile up in the QUIC receive buffer.
    let offer = build_video_offer(args);
    let mut decoder = cellwarp_client_cli::decode::VaapiVideoDecoder::new(&args.drm_device)?;
    decoder.configure(&offer)?;
    let gp_src = cellwarp_client_cli::gamepad::ClientGamepadSource::open_auto_or_path(
        &args.gamepad,
        args.simulate_sweep,
    );

    let endpoint = ClientEndpoint::bind(bind_addr, identity, trusted, args.dev_pair)?;
    let conn = endpoint.connect(args.server, &args.server_name).await?;
    let (quic_conn, mut ctrl) = conn.split();

    let mut session = ClientSession::new(ClientSessionConfig {
        poll_rate_hz: 1000,
        uplink_rate_hz: args.rate_hz,
        client_name: "cellwarp-video-client".to_string(),
        ring_capacity: 2048,
    });
    let hello = session.handshake(&mut ctrl).await?;
    session_preamble(args, &mut ctrl, hello.protocol_version).await?;

    let accepted_warp = ClientSession::negotiate_warp(
        &mut ctrl,
        WarpStreamConfig {
            enabled: !args.disable_warp,
            overscan_pct: args.overscan_pct.min(10),
            fov_deg: args.fov_deg.clamp(50, 120),
            hud_mask_enabled: !args.disable_hud_mask,
            nominal_width: args.width,
            nominal_height: args.height,
            ..Default::default()
        },
    )
    .await?;
    info!(?accepted_warp, "negotiated Phase 4 warp parameters");

    if let Some(hz) = args.refresh_hz {
        let applied = ClientSession::negotiate_virtual_output(
            &mut ctrl,
            cellwarp_protocol::control::VirtualOutputMode {
                width: args.width,
                height: args.height,
                refresh_mhz: u32::from(hz.clamp(24, 240)) * 1_000,
                overscan_pct: if accepted_warp.enabled { accepted_warp.overscan_pct } else { 0 },
            },
        )
        .await?;
        info!(?applied, "host applied virtual output mode");
    }

    let accepted = ClientSession::negotiate_video(&mut ctrl, offer).await?;
    info!(?accepted, "negotiated video stream");
    if accepted.codec != offer.codec
        || accepted.pixel_format != offer.pixel_format
        || accepted.width != offer.width
        || accepted.height != offer.height
    {
        decoder.configure(&accepted)?;
    }

    let start = Instant::now();
    if let Some(ref sink) = renderer {
        sink.attach_warp_sources(session.ring_buffer(), start, &accepted_warp, &accepted);
    }

    let mut headless_warp = ClientWarpController::new();
    headless_warp.configure(&accepted_warp, &accepted);
    let track_headless_warp = args.headless_warp || args.headless_decode;

    let want_audio = args.audio_out || args.headless_audio;
    let audio_state = if want_audio {
        let offer = AudioStreamConfig {
            enabled: true,
            bitrate_kbps: args.audio_bitrate_kbps.clamp(32, 64),
            ..Default::default()
        };
        let acc_audio = ClientSession::negotiate_audio(&mut ctrl, offer).await?;
        info!(?acc_audio, "negotiated audio stream");
        if acc_audio.enabled {
            let dec = cellwarp_client_cli::audio::OpusAudioDecoder::new(
                acc_audio.sample_rate_hz,
                acc_audio.channels,
            )?;
            let out = if args.audio_out {
                Some(cellwarp_client_cli::audio::CpalAudioOutput::open_default()?)
            } else {
                None
            };
            let jb = AudioJitterBuffer::new(
                2,
                12,
                ((u32::from(acc_audio.frame_duration_ms) * acc_audio.sample_rate_hz) / 1000) as u16,
            );
            Some((jb, dec, out))
        } else {
            None
        }
    } else {
        None
    };

    let (mut ctrl_tx, mut ctrl_rx) = ctrl.into_split().await?;
    let (input_stats_tx, mut input_stats_rx) =
        tokio::sync::mpsc::unbounded_channel::<InputDeduplicatorStats>();
    let adapt_reader = tokio::spawn(async move {
        while let Ok(msg) = ctrl_rx.recv().await {
            match msg {
                ControlMessage::StreamAdaptation {
                    target_fps,
                    target_bitrate_kbps,
                    fec_ratio_permille,
                } => {
                    info!(
                        target_fps,
                        target_bitrate_kbps,
                        fec_pct = format_args!("{:.1}%", f64::from(fec_ratio_permille) / 10.0),
                        "host SCReAM adaptation"
                    );
                }
                ControlMessage::InputStatsResponse(stats) => {
                    let _ = input_stats_tx.send(stats);
                }
                _ => {}
            }
        }
    });

    let trace_writer = match &args.trace_out {
        Some(path) => Some(TraceWriter::<ClientFrameTrace>::open(
            path,
            4096,
            args.trace_every.max(1),
        )?),
        None => None,
    };

    let mut audio_state = audio_state;
    let mut audio_decoded_frames = 0u64;

    let (stop_tx, stop_rx) = watch::channel(false);
    let poller_handle = tokio::spawn(run_local_poller(
        session.ring_buffer(),
        gp_src,
        1000,
        start,
        stop_rx,
    ));

    let mut reassembler = FrameReassembler::default();
    let mut decoded_count = 0u64;
    let mut skipped_dirty_frames = 0u64;
    let mut total_decode_us = 0u64;
    let mut latest_ack_seq = 0u32;
    let mut warp_updates = 0u64;
    let mut warp_ticks_since_frame = 0u32;
    let mut last_warp_uv = [0.0f32; 2];

    let mut input_ticker = tokio::time::interval(Duration::from_secs_f64(
        1.0 / f64::from(args.rate_hz.max(1)),
    ));
    input_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut net_fb_ticker = tokio::time::interval(Duration::from_millis(25));
    net_fb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut audio_ticker = tokio::time::interval(Duration::from_millis(20));
    audio_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut warp_ticker = tokio::time::interval(Duration::from_micros(8_333));
    warp_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);

    let stats_enabled = args.stats_interval > 0;
    let mut stats_ticker = tokio::time::interval(Duration::from_millis(args.stats_interval.max(100)));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let duration_limit = (args.duration_secs > 0).then(|| Duration::from_secs(args.duration_secs));
    let duration_sleep = tokio::time::sleep(
        duration_limit.unwrap_or_else(|| Duration::from_secs(86_400 * 365)),
    );
    tokio::pin!(duration_sleep);

    let migrate_after = (args.migrate_at_secs > 0).then(|| Duration::from_secs(args.migrate_at_secs));
    let migrate_sleep = tokio::time::sleep(
        migrate_after.unwrap_or_else(|| Duration::from_secs(86_400 * 365)),
    );
    tokio::pin!(migrate_sleep);
    let mut migrated = false;

    loop {
        if let Some(ref sink) = renderer {
            if sink.is_closed() {
                break;
            }
        }
        if args.video_frames > 0 && decoded_count >= u64::from(args.video_frames) {
            break;
        }

        tokio::select! {
            _ = &mut duration_sleep, if duration_limit.is_some() => {
                info!(duration_secs = args.duration_secs, "client video duration reached");
                break;
            }
            _ = &mut migrate_sleep, if migrate_after.is_some() && !migrated => {
                migrated = true;
                match endpoint.migrate_to_new_socket(bind_addr) {
                    Ok(new_addr) => info!(
                        %new_addr,
                        after_secs = args.migrate_at_secs,
                        "triggered QUIC connection migration in video session"
                    ),
                    Err(e) => warn!("QUIC connection migration failed: {e}"),
                }
            }
            _ = input_ticker.tick() => {
                let ts_us = start.elapsed().as_micros() as u32;
                let _ = session.send_uplink_tick(&quic_conn, ts_us);
            }
            _ = net_fb_ticker.tick() => {
                let net_fb = reassembler.build_network_feedback();
                let _ = quic_conn.send_datagram(Bytes::copy_from_slice(net_fb.as_wire_bytes()));
            }
            _ = audio_ticker.tick(), if audio_state.is_some() => {
                if let Some((ref mut jb, ref mut a_dec, ref out)) = audio_state {
                    if cellwarp_client_cli::audio::step_audio_playout(jb, a_dec, out.as_ref()).is_some() {
                        audio_decoded_frames += 1;
                    }
                }
            }
            _ = warp_ticker.tick(), if track_headless_warp && renderer.is_none() => {
                let ring = session.ring_buffer();
                let guard = ring.lock().expect("input ring poisoned");
                let params = headless_warp.compute_reprojection(
                    &guard,
                    latest_ack_seq,
                    start.elapsed().as_micros() as u32,
                );
                last_warp_uv = params.uv_shift;
                warp_updates += 1;
                warp_ticks_since_frame += 1;
            }
            _ = stats_ticker.tick(), if stats_enabled => {
                let tstats = trace_writer.as_ref().map(|w| w.stats());
                info!(
                    decoded = decoded_count,
                    dropped = reassembler.total_frames_dropped(),
                    fec_recovered = reassembler.total_fec_recovered_slices(),
                    qdelay_us = reassembler.owd_qdelay_us(),
                    loss_permille = reassembler.loss_permille(),
                    warp_updates,
                    trace_written = tstats.map(|s| s.written).unwrap_or(0),
                    trace_dropped = tstats.map(|s| s.dropped).unwrap_or(0),
                    "client session periodic stats"
                );
            }
            dgram = quic_conn.read_datagram() => {
                let bytes = match dgram {
                    Ok(b) => b,
                    Err(e) => {
                        info!("video session closed: {e}");
                        break;
                    }
                };
                match bytes.first().copied() {
                    Some(t) if t == DatagramType::DownlinkAudio as u8 => {
                        if let Some((ref mut jb, _, _)) = audio_state {
                            if let Ok((ahdr, apl)) = DownlinkAudioHeader::split_from_wire_bytes(&bytes) {
                                jb.push_packet(ahdr, apl);
                            }
                        }
                        continue;
                    }
                    Some(t) if t == DatagramType::DownlinkWarpTelemetry as u8 => {
                        if let Ok(wt) = DownlinkWarpTelemetryDatagram::from_wire_bytes(&bytes) {
                            if let Some(ref sink) = renderer {
                                sink.on_warp_telemetry(wt);
                            }
                            headless_warp.on_warp_telemetry(wt);
                        }
                        continue;
                    }
                    Some(t) if t == DatagramType::DownlinkHudMask as u8 => {
                        if let Ok((mhdr, mpl)) = DownlinkHudMaskHeader::split_from_wire_bytes(&bytes) {
                            if let Some(ref sink) = renderer {
                                let _ = sink.on_hud_mask_datagram(mhdr, mpl);
                            }
                            let _ = headless_warp.on_hud_mask_datagram(mhdr, mpl);
                        }
                        continue;
                    }
                    Some(t) if t == DatagramType::DownlinkVideoSlice as u8 => {}
                    _ => continue,
                }
                let Ok((hdr, payload)) = DownlinkVideoSliceHeader::split_from_wire_bytes(&bytes) else {
                    continue;
                };
                let recv_us = start.elapsed().as_micros() as u32;
                let Some(encoded) = reassembler.push_slice(hdr, payload, recv_us) else {
                    continue;
                };
                // Never feed a frame whose reference chain is broken: decoders
                // (FFmpeg/VAAPI here, VideoToolbox on iOS) may fail building its
                // RPS and evict the host's recovery anchor with it. Holding the
                // DPB at the last clean frame keeps the anchor, so the next
                // VIDEO_FLAG_RECOVERY / IDR frame decodes cleanly; the renderer
                // keeps warping the last clean picture meanwhile.
                if !encoded.chain_clean {
                    skipped_dirty_frames += 1;
                    continue;
                }

                let t_dec = Instant::now();
                let decode_ts_us = start.elapsed().as_micros() as u32;
                match decoder.decode(&encoded, decode_ts_us) {
                    Ok(Some(decoded)) => {
                        let decode_us = t_dec.elapsed().as_micros() as u64;
                        total_decode_us += decode_us;
                        decoded_count += 1;
                        latest_ack_seq = decoded.meta.ack_input_seq;

                        let fb = reassembler.build_feedback(&decoded.meta, false);
                        let _ = quic_conn.send_datagram(Bytes::copy_from_slice(fb.as_wire_bytes()));

                        let mut presented = true;
                        if let Some(ref mut sink) = renderer {
                            if sink.present(&decoded).is_err() {
                                presented = false;
                            }
                        }
                        let present_ts_us = cellwarp_telemetry::monotonic_us();
                        if let Some(ref writer) = trace_writer {
                            let (warp_ticks, warp_uv) = if let Some(ref sink) = renderer {
                                sink.take_warp_snapshot()
                            } else {
                                (std::mem::take(&mut warp_ticks_since_frame), last_warp_uv)
                            };
                            writer.try_push(ClientFrameTrace {
                                frame_id: decoded.meta.frame_id,
                                first_slice_ts_us: encoded.first_slice_mono_us,
                                last_slice_ts_us: encoded.last_slice_mono_us,
                                completed_ts_us: encoded.completed_mono_us,
                                decode_us,
                                decoded_w: decoded.meta.width,
                                decoded_h: decoded.meta.height,
                                present_ts_us,
                                warp_offset_u: warp_uv[0],
                                warp_offset_v: warp_uv[1],
                                warp_ticks,
                                fec_recovered: encoded.fec_recovered_slices,
                                ack_input_seq: decoded.meta.ack_input_seq,
                                host_encode_ts_us: encoded.host_encode_ts_us,
                                owd_us: reassembler.owd_qdelay_us(),
                            });
                        }
                        if !presented {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(frame_id = encoded.frame_id, "decode error (requesting IDR): {e}");
                        reassembler.note_decode_error();
                        let _ = ctrl_tx.send(&ControlMessage::RequestIdr { reason_code: 1 }).await;
                    }
                }
            }
        }
    }

    let _ = stop_tx.send(true);
    let _ = poller_handle.await;

    let input_gaps = if ctrl_tx.send(&ControlMessage::InputStatsRequest).await.is_ok() {
        tokio::time::timeout(Duration::from_millis(300), input_stats_rx.recv())
            .await
            .ok()
            .flatten()
            .map(|s| s.unrecoverable_gaps)
            .unwrap_or(0)
    } else {
        0
    };

    let trace_stats = trace_writer.as_ref().map(|w| w.finish());

    let elapsed_s = start.elapsed().as_secs_f64().max(1e-6);
    let avg_decode_ms = if decoded_count > 0 {
        (total_decode_us as f64) / (decoded_count as f64) / 1000.0
    } else {
        0.0
    };
    let audio_stats = audio_state
        .as_ref()
        .map(|(jb, _, _)| jb.stats())
        .unwrap_or_default();
    let (gx, gy) = headless_warp.gains();
    println!(
        "Video Telemetry Summary: decoded_frames={}, skipped_dirty_frames={skipped_dirty_frames}, dropped_frames={}, fec_recovered_slices={}, avg_fps={:.2}, avg_decode_ms={:.2}, qdelay_ms={:.2}, loss_permille={}, hw_vaapi={}, audio_frames={}, audio_fec={}, audio_plc={}, audio_silence={}, warp_updates={}, warp_locked={}, gain=({:.3},{:.3}), hud_tiles={}, input_unrecoverable_gaps={}, trace_written={}, trace_dropped={}",
        decoded_count,
        reassembler.total_frames_dropped(),
        reassembler.total_fec_recovered_slices(),
        (decoded_count as f64) / elapsed_s,
        avg_decode_ms,
        f64::from(reassembler.owd_qdelay_us()) / 1000.0,
        reassembler.loss_permille(),
        decoder.is_using_hardware_vaapi(),
        audio_decoded_frames,
        audio_stats.fec_recovered,
        audio_stats.plc_frames,
        audio_stats.silence_keepalives,
        warp_updates,
        headless_warp.is_locked(),
        gx,
        gy,
        headless_warp.hud_active_tiles(),
        input_gaps,
        trace_stats.map(|s| s.written).unwrap_or(0),
        trace_stats.map(|s| s.dropped).unwrap_or(0),
    );

    adapt_reader.abort();
    let _ = adapt_reader.await;
    if args.end_session_on_exit && ctrl_tx.send(&ControlMessage::EndSession).await.is_ok() {
        info!("asked host to end the session");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    quic_conn.close(0u32.into(), b"done");
    endpoint.close();
    Ok(())
}

/// v2 session handling right after the handshake: report resume state and
/// launch the requested app.
async fn session_preamble(
    args: &Args,
    ctrl: &mut cellwarp_transport::ControlChannel,
    host_version: u8,
) -> anyhow::Result<()> {
    if host_version < 2 {
        if args.app.is_some() || args.list_apps {
            anyhow::bail!("host speaks protocol v{host_version}; app launching needs v2");
        }
        return Ok(());
    }
    if args.list_apps {
        for app in ClientSession::list_apps(ctrl).await? {
            println!("{}\t{}", app.id, app.name);
        }
        std::process::exit(0);
    }
    let info = ClientSession::query_session(ctrl).await?;
    info!(
        resumed = info.resumed,
        app = %info.app.app_id,
        app_state = ?info.app.state,
        linger_secs = info.linger_secs,
        "host session"
    );
    if let Some(app_id) = &args.app {
        let st = ClientSession::launch_app(ctrl, app_id).await?;
        if st.state == cellwarp_protocol::control::AppRunState::Failed {
            anyhow::bail!("host could not launch '{app_id}': {}", st.message);
        }
        info!(app_id, pid = st.pid, "app running on host");
    }
    Ok(())
}

fn known_hosts_path(args: &Args) -> PathBuf {
    args.data_dir.join("known_hosts.txt")
}

/// Host fingerprint remembered for `args.server` by `--pair`.
fn known_host(args: &Args) -> Option<CertFingerprint> {
    let text = std::fs::read_to_string(known_hosts_path(args)).ok()?;
    let key = args.server.to_string();
    text.lines().find_map(|l| {
        let (addr, fp) = l.split_once(char::is_whitespace)?;
        (addr == key).then(|| fp.trim().parse().ok()).flatten()
    })
}

async fn run_pairing(args: &Args, identity: &DeviceIdentity) -> anyhow::Result<()> {
    let bind_addr = match args.server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };
    let pinned: HashSet<CertFingerprint> = args.trusted_hosts.iter().copied().collect();
    let trust_any = pinned.is_empty();
    let endpoint = ClientEndpoint::bind(bind_addr, identity, pinned, trust_any)?;
    let conn = endpoint.connect(args.server, &args.server_name).await?;
    let host_fp = conn
        .peer_fingerprint()
        .ok_or_else(|| anyhow::anyhow!("host presented no certificate"))?;
    let pin = cellwarp_transport::pairing::generate_pin();
    println!();
    println!("  Pairing PIN: {} {}", &pin[..3], &pin[3..]);
    println!("  On the host run `cellwarp-host pair` and enter this PIN.");
    println!("  Host fingerprint: {host_fp}");
    println!();
    let (quic, mut ctrl) = conn.split();
    let result = tokio::time::timeout(
        Duration::from_secs(150),
        ClientSession::pair(&mut ctrl, &args.device_name, &pin, identity.fingerprint, host_fp),
    )
    .await;
    quic.close(0u32.into(), b"pairing done");
    match result {
        Err(_) => anyhow::bail!("pairing timed out"),
        Ok(Err(e)) => anyhow::bail!("{e}"),
        Ok(Ok(())) => {}
    }
    let path = known_hosts_path(args);
    let key = args.server.to_string();
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_whitespace().next() != Some(key.as_str()))
        .map(str::to_string)
        .collect();
    lines.push(format!("{key} {host_fp}"));
    std::fs::create_dir_all(&args.data_dir)?;
    std::fs::write(&path, lines.join("\n") + "\n")?;
    println!("Paired. Host fingerprint saved to {}.", path.display());
    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,cellwarp_client=debug".into()),
        )
        .init();

    let args = Args::parse();
    let identity = DeviceIdentity::load_or_generate(&args.data_dir, "client")?;
    println!("Client certificate fingerprint: {}", identity.fingerprint);
    if args.print_fingerprint {
        return Ok(());
    }

    if args.pair {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        return rt.block_on(run_pairing(&args, &identity));
    }

    let mut trusted: HashSet<CertFingerprint> = args.trusted_hosts.iter().copied().collect();
    if trusted.is_empty() {
        if let Some(fp) = known_host(&args) {
            info!(host = %args.server, fingerprint = %fp, "using host fingerprint saved by --pair");
            trusted.insert(fp);
        }
    }
    if !args.dev_pair && trusted.is_empty() {
        anyhow::bail!(
            "no trusted host configured; run with --pair first, or pass --trust-host <SHA256> / --dev-pair"
        );
    }

    if args.video_window {
        #[cfg(target_os = "linux")]
        {
            let args_clone = args.clone();
            let id_clone = identity.clone();
            let trusted_clone = trusted.clone();
            return cellwarp_client_cli::render::run_vulkan_viewer(
                u32::from(args.width),
                u32::from(args.height),
                move |sink| {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                        .expect("tokio runtime");
                    if let Err(e) =
                        rt.block_on(run_video_session(&args_clone, &id_clone, trusted_clone, Some(sink)))
                    {
                        warn!("video worker exited with error: {e:#}");
                    }
                },
            );
        }
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("--video-window is currently supported on Linux only");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    if args.headless_decode {
        #[cfg(target_os = "linux")]
        return rt.block_on(run_video_session(&args, &identity, trusted, None));
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("--headless-decode requires Linux VAAPI/libavcodec");
    }

    rt.block_on(run_input_bench(&args, &identity, trusted))
}
