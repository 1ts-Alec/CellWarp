//! CellWarp streaming host core library.

#[cfg(unix)]
pub mod admin;
pub mod apps;
pub mod audio;
pub mod capture;
pub mod encode;
#[cfg(target_os = "linux")]
pub mod headless;
pub mod input_rx;
pub mod logbuf;
pub mod notify;
pub mod pairing_host;
pub mod session_mgr;
pub mod trust_store;
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod vision;
pub mod web;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cellwarp_protocol::control::{
    AppStatus, AudioStreamConfig, ControlMessage, SessionInfo, VirtualOutputMode, CLOSE_SESSION_ENDED,
};
use cellwarp_protocol::fec::AdaptiveFecPolicy;
use cellwarp_protocol::input::AntiDeadzoneConfig;
use cellwarp_protocol::scream::{ScreamConfig, ScreamCongestionController};
use cellwarp_protocol::video::{
    overscan_dimensions, overscan_uv_margin, PixelFormat, VideoStreamConfig, WarpStreamConfig,
};
use cellwarp_protocol::wire::{
    DatagramType, UplinkFeedbackDatagram, UplinkHidDatagram, UplinkNetworkFeedbackDatagram,
    FEEDBACK_FLAG_REF_CLEAN, FEEDBACK_FLAG_REQUEST_IDR, FEEDBACK_NET_FLAG_REQUEST_IDR,
    PROTOCOL_VERSION,
};
use cellwarp_telemetry::{HostFrameTrace, TraceWriter};
use cellwarp_transport::{effective_max_video_payload, CellwarpConnection};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::audio::AudioCaptureMode;
use crate::capture::mailbox::SingleSlotMailbox;
use crate::capture::{CaptureMode, DmaBufFrame};
use crate::encode::pipeline::{HostAdaptationShared, HostTraceConfig, HostWarpContext};
use crate::input_rx::{HostInputReceiver, HostRightStickShared};
use crate::uinput::VirtualGamepad;

/// Headless Wayland session configuration (Phase 5).
#[derive(Clone, Debug)]
pub struct HeadlessVideoConfig {
    /// Initial virtual output mode (before the client's first offer).
    pub mode: VirtualOutputMode,
    /// Mirror of [`HostVideoOptions::drm_device`] for standalone construction.
    pub drm_device: PathBuf,
    /// Enable the per-session Xwayland server.
    pub enable_xwayland: bool,
    /// Preferred X11 display number.
    pub x11_display: Option<u32>,
    /// Compositor swapchain depth.
    pub swapchain_depth: usize,
    /// Game / launcher command to run inside the session.
    pub launch: Option<cellwarp_session::launcher::LaunchSpec>,
    /// Recorded `.evemu` macro replayed into the seat after the game presents.
    pub macro_path: Option<PathBuf>,
    /// Settle delay after the first game frame before replaying the macro.
    pub macro_settle_ms: u64,
}

impl Default for HeadlessVideoConfig {
    fn default() -> Self {
        Self {
            mode: VirtualOutputMode::default(),
            drm_device: PathBuf::from("/dev/dri/renderD128"),
            enable_xwayland: true,
            x11_display: None,
            swapchain_depth: 3,
            launch: None,
            macro_path: None,
            macro_settle_ms: 12_000,
        }
    }
}

impl HeadlessVideoConfig {
    /// Output mode for a client offer, honouring Phase 4 overscan.
    pub fn mode_for_offer(
        &self,
        nominal_width: u16,
        nominal_height: u16,
        overscan_pct: u8,
    ) -> VirtualOutputMode {
        VirtualOutputMode {
            width: nominal_width.max(320),
            height: nominal_height.max(200),
            refresh_mhz: self.mode.refresh_mhz,
            overscan_pct: overscan_pct.min(10),
        }
    }
}

/// Host video capture, adaptive cellular control, Phase 4 warp, & audio configuration for a client session.
#[derive(Clone, Debug)]
pub struct HostVideoOptions {
    pub capture_mode: CaptureMode,
    pub drm_device: PathBuf,
    pub restore_token_path: PathBuf,
    pub default_config: VideoStreamConfig,
    pub enable_pacing: bool,
    pub enable_fec: bool,
    pub scream_config: ScreamConfig,
    pub audio_mode: AudioCaptureMode,
    pub audio_bitrate_kbps: u16,
    pub silence_suppression: bool,
    pub warp_config: WarpStreamConfig,
    /// Optional freeze flag for interactive scene tests simulating static menus/cutscenes.
    pub interactive_scene_freeze: Option<Arc<AtomicBool>>,
    /// Headless session configuration (required for [`CaptureMode::HeadlessCompositor`]).
    pub headless: Option<HeadlessVideoConfig>,
    /// Optional per-frame CSV trace output path.
    pub trace_out: Option<PathBuf>,
    /// Trace sampling stride (`1` = record every frame).
    pub trace_every: u32,
    /// Periodic stats log interval in milliseconds (`0` = disabled).
    pub stats_interval_ms: u64,
    /// HDR10 streaming (headless capture only).
    pub hdr: HdrOptions,
}

/// Host-side HDR10 settings.
#[derive(Copy, Clone, Debug)]
pub struct HdrOptions {
    /// Allow clients to request [`PixelFormat::Hdr10`].
    pub enabled: bool,
    /// Where SDR white (untagged / X11 windows) sits in the HDR stream (cd/m²).
    pub sdr_white_nits: f32,
    /// Peak luminance advertised to games and in the stream's HDR metadata (cd/m²).
    pub peak_nits: f32,
}

impl Default for HdrOptions {
    fn default() -> Self {
        Self { enabled: true, sdr_white_nits: 203.0, peak_nits: 1000.0 }
    }
}

impl Default for HostVideoOptions {
    fn default() -> Self {
        Self {
            capture_mode: CaptureMode::None,
            drm_device: PathBuf::from("/dev/dri/renderD128"),
            restore_token_path: PathBuf::from(".cellwarp-host/portal_restore_token.txt"),
            default_config: VideoStreamConfig::default(),
            enable_pacing: true,
            enable_fec: true,
            scream_config: ScreamConfig::default(),
            audio_mode: AudioCaptureMode::None,
            audio_bitrate_kbps: 96,
            silence_suppression: true,
            warp_config: WarpStreamConfig::default(),
            interactive_scene_freeze: None,
            headless: None,
            trace_out: None,
            trace_every: 1,
            stats_interval_ms: 0,
            hdr: HdrOptions::default(),
        }
    }
}

/// Serve a single authenticated client session (input-only compatibility wrapper).
pub async fn serve_session<G: VirtualGamepad>(
    conn: CellwarpConnection,
    anti_deadzone: AntiDeadzoneConfig,
    gamepad: G,
) -> anyhow::Result<HostInputReceiver<G>> {
    serve_session_with_video(conn, anti_deadzone, gamepad, None).await
}

#[cfg(target_os = "linux")]
struct ActiveVideoResources {
    pipeline: encode::pipeline::VideoPipelineHandle,
    /// Configuration the running pipeline/encoder was created with (encoded size).
    accepted_config: VideoStreamConfig,
    _pw_capture: Option<capture::pipewire::PipeWireCapture>,
    test_stop: Option<Arc<AtomicBool>>,
    test_thread: Option<std::thread::JoinHandle<()>>,
    trace_writer: Option<Arc<TraceWriter<HostFrameTrace>>>,
}

#[cfg(target_os = "linux")]
impl ActiveVideoResources {
    fn shutdown(mut self) {
        if let Some(stop) = &self.test_stop {
            stop.store(true, Ordering::Release);
        }
        let stats = self.pipeline.stop();
        if let Some(handle) = self.test_thread.take() {
            let _ = handle.join();
        }
        drop(self._pw_capture.take());
        let trace_stats = self.trace_writer.take().map(|w| w.finish());
        info!(
            frames_encoded = stats.frames_encoded,
            slices_sent = stats.slices_sent,
            fec_parity_slices = stats.fec_parity_slices_sent,
            preempted_frames = stats.preempted_frames,
            idr_frames = stats.idr_frames,
            intra_refresh_frames = stats.intra_refresh_frames,
            avg_encode_ms = format_args!("{:.2}", stats.avg_encode_ms()),
            avg_capture_to_socket_ms = format_args!("{:.2}", stats.avg_capture_to_socket_ms()),
            avg_pacing_span_ms = format_args!("{:.2}", stats.avg_pacing_span_ms()),
            trace_written = trace_stats.map(|t| t.written).unwrap_or(0),
            trace_dropped = trace_stats.map(|t| t.dropped).unwrap_or(0),
            trace_drop_pct = format_args!("{:.3}", trace_stats.map(|t| t.drop_pct()).unwrap_or(0.0)),
            "stopped video pipeline"
        );
    }
}

#[cfg(target_os = "linux")]
struct HostNetworkControl {
    scream: ScreamCongestionController,
    fec: AdaptiveFecPolicy,
    shared: Arc<HostAdaptationShared>,
    last_notified_fps: u16,
    last_notified_kbps: u32,
}

#[cfg(target_os = "linux")]
impl HostNetworkControl {
    fn new(
        scream_cfg: ScreamConfig,
        shared: Arc<HostAdaptationShared>,
    ) -> Self {
        let init_fps = shared.target_fps.load(Ordering::Relaxed);
        let init_kbps = shared.total_pacing_kbps.load(Ordering::Relaxed);
        Self {
            scream: ScreamCongestionController::new(scream_cfg),
            fec: AdaptiveFecPolicy::default(),
            shared,
            last_notified_fps: init_fps,
            last_notified_kbps: init_kbps,
        }
    }

    fn on_feedback(
        &mut self,
        fb: &UplinkNetworkFeedbackDatagram,
        now_ms: u64,
    ) -> Option<ControlMessage> {
        let loss_pm = fb.loss_permille.get();
        if self.shared.enable_fec {
            self.fec.observe_loss_permille(loss_pm);
        }
        let fec_ratio = if self.shared.enable_fec {
            self.fec.target_overhead_ratio()
        } else {
            0.0
        };
        let decision = self.scream.on_feedback(fb, fec_ratio, now_ms);

        let fec_pm = (fec_ratio * 1000.0).round() as u16;
        self.shared
            .total_pacing_kbps
            .store(decision.total_pacing_kbps, Ordering::Relaxed);
        self.shared
            .media_bitrate_kbps
            .store(decision.media_bitrate_kbps, Ordering::Relaxed);
        self.shared
            .target_fps
            .store(decision.target_fps, Ordering::Relaxed);
        self.shared
            .audio_bitrate_kbps
            .store(decision.audio_bitrate_kbps.min(self.shared.audio_cap_kbps), Ordering::Relaxed);
        self.shared
            .fec_ratio_permille
            .store(fec_pm, Ordering::Relaxed);
        self.shared
            .last_qdelay_us
            .store(fb.owd_qdelay_us.get(), Ordering::Relaxed);
        self.shared
            .last_loss_permille
            .store(decision.loss_permille, Ordering::Relaxed);

        let fps_changed = decision.target_fps != self.last_notified_fps;
        let kbps_delta = decision.total_pacing_kbps.abs_diff(self.last_notified_kbps);
        if fps_changed || kbps_delta >= 250 {
            self.last_notified_fps = decision.target_fps;
            self.last_notified_kbps = decision.total_pacing_kbps;
            Some(ControlMessage::StreamAdaptation {
                target_fps: decision.target_fps,
                target_bitrate_kbps: decision.total_pacing_kbps,
                fec_ratio_permille: fec_pm,
            })
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn start_video_pipeline(
    opts: &HostVideoOptions,
    offer: VideoStreamConfig,
    negotiated_warp: Option<WarpStreamConfig>,
    quic_conn: quinn::Connection,
    latest_input_seq: Arc<AtomicU32>,
    stick_shared: Arc<HostRightStickShared>,
    idr_requested: Arc<AtomicBool>,
    session_start: Instant,
    #[cfg(target_os = "linux")] headless_mailbox: Option<
        Arc<SingleSlotMailbox<DmaBufFrame>>,
    >,
    first_frame_id: u32,
) -> anyhow::Result<(VideoStreamConfig, ActiveVideoResources, Arc<HostAdaptationShared>, ScreamConfig)> {
    let mut cfg = opts.default_config;
    if offer.width >= 128 && offer.height >= 128 {
        cfg.width = offer.width;
        cfg.height = offer.height;
    }
    if offer.fps > 0 {
        cfg.fps = offer.fps.min(240);
    }
    if offer.bitrate_kbps > 0 {
        cfg.bitrate_kbps = offer.bitrate_kbps.clamp(300, 100_000);
    }
    cfg.pixel_format = offer.pixel_format;
    cfg.roi_preset = offer.roi_preset;
    if offer.intra_refresh_frames > 0 {
        cfg.intra_refresh_frames = offer.intra_refresh_frames;
    }

    let mut warp_cfg = negotiated_warp.unwrap_or(opts.warp_config);
    let nominal_w = cfg.width;
    let nominal_h = cfg.height;
    warp_cfg.nominal_width = nominal_w;
    warp_cfg.nominal_height = nominal_h;
    if warp_cfg.enabled && warp_cfg.overscan_pct > 0 {
        let (ov_w, ov_h) = overscan_dimensions(nominal_w, nominal_h, warp_cfg.overscan_pct);
        cfg.width = ov_w;
        cfg.height = ov_h;
    }
    let (mu, mv) = overscan_uv_margin(nominal_w, nominal_h, cfg.width, cfg.height);
    let crop_uv_min = [mu, mv];
    let crop_uv_max = [1.0 - mu, 1.0 - mv];

    let encoder = encode::create_best_encoder(&opts.drm_device, cfg)?;
    #[cfg(target_os = "linux")]
    let has_headless_mailbox = headless_mailbox.is_some();
    #[cfg(target_os = "linux")]
    let mailbox = match headless_mailbox {
        Some(mailbox) => mailbox,
        None => Arc::new(SingleSlotMailbox::<DmaBufFrame>::new()),
    };
    #[cfg(not(target_os = "linux"))]
    let mailbox = Arc::new(SingleSlotMailbox::<DmaBufFrame>::new());

    let mut pw_capture = None;
    let mut test_stop = None;
    let mut test_thread = None;

    match opts.capture_mode {
        CaptureMode::Portal => {
            let portal = capture::portal::acquire_screencast_stream(&opts.restore_token_path).await?;
            pw_capture = Some(capture::pipewire::PipeWireCapture::start(
                Some(portal.pw_fd),
                portal.node_id,
                cfg.fps,
                mailbox.clone(),
            )?);
        }
        CaptureMode::PipeWireNode(node_id) => {
            pw_capture = Some(capture::pipewire::PipeWireCapture::start(
                None,
                node_id,
                cfg.fps,
                mailbox.clone(),
            )?);
        }
        CaptureMode::TestPattern => {
            let stop = Arc::new(AtomicBool::new(false));
            let handle = encode::pipeline::spawn_test_pattern_producer(
                opts.drm_device.clone(),
                u32::from(cfg.width),
                u32::from(cfg.height),
                cfg.fps,
                mailbox.clone(),
                stop.clone(),
            )?;
            test_stop = Some(stop);
            test_thread = Some(handle);
        }
        CaptureMode::InteractiveTestPattern => {
            let stop = Arc::new(AtomicBool::new(false));
            let handle = encode::pipeline::spawn_interactive_pattern_producer(
                opts.drm_device.clone(),
                u32::from(cfg.width),
                u32::from(cfg.height),
                u32::from(nominal_w),
                u32::from(nominal_h),
                cfg.fps,
                mailbox.clone(),
                stick_shared.clone(),
                opts.interactive_scene_freeze.clone(),
                stop.clone(),
            )?;
            test_stop = Some(stop);
            test_thread = Some(handle);
        }
        #[cfg(target_os = "linux")]
        CaptureMode::HeadlessCompositor => {
            if opts.headless.is_none() {
                anyhow::bail!(
                    "--capture headless requires headless session configuration (see --headless-refresh/--launch)"
                );
            }
            if !has_headless_mailbox {
                anyhow::bail!("headless compositor session was not started before the pipeline");
            }
            // Frames arrive through the pre-started compositor's mailbox.
        }
        #[cfg(not(target_os = "linux"))]
        CaptureMode::HeadlessCompositor => {
            anyhow::bail!("headless compositor capture requires Linux");
        }
        CaptureMode::None => {
            anyhow::bail!("host capture mode is disabled");
        }
    }

    let mut scream_cfg = opts.scream_config;
    scream_cfg.min_bitrate_kbps = scream_cfg.min_bitrate_kbps.max(300);
    scream_cfg.max_bitrate_kbps = scream_cfg.max_bitrate_kbps.max(scream_cfg.min_bitrate_kbps);
    scream_cfg.initial_bitrate_kbps = cfg
        .bitrate_kbps
        .clamp(scream_cfg.min_bitrate_kbps, scream_cfg.max_bitrate_kbps);
    scream_cfg.initial_fps = cfg.fps;

    // Continue the client-visible frame sequence across pipeline restarts: a
    // restart at 0 would be discarded by the client as stale.
    let shared = Arc::new(
        HostAdaptationShared::new(
            scream_cfg.initial_bitrate_kbps,
            cfg.fps,
            opts.audio_bitrate_kbps.clamp(32, 128),
            opts.enable_fec,
            opts.enable_pacing,
        )
        .with_first_frame_id(first_frame_id),
    );

    let warp_ctx = if warp_cfg.enabled {
        Some(HostWarpContext {
            warp_config: warp_cfg,
            crop_uv_min,
            crop_uv_max,
            drm_device: opts.drm_device.clone(),
            stick_shared,
        })
    } else {
        None
    };

    #[cfg(target_os = "linux")]
    let owns_mailbox = !has_headless_mailbox;
    #[cfg(not(target_os = "linux"))]
    let owns_mailbox = true;

    let trace_writer = match &opts.trace_out {
        Some(path) => Some(Arc::new(TraceWriter::<HostFrameTrace>::open(
            path,
            4096,
            opts.trace_every.max(1),
        )?)),
        None => None,
    };
    let trace_cfg = trace_writer.as_ref().map(|writer| HostTraceConfig {
        writer: writer.clone(),
        stats_interval: Duration::from_millis(opts.stats_interval_ms),
    });

    let pipeline = encode::pipeline::VideoPipelineHandle::spawn_full_with_trace(
        encoder,
        mailbox,
        quic_conn,
        latest_input_seq,
        idr_requested,
        shared.clone(),
        session_start,
        warp_ctx,
        opts.drm_device.clone(),
        owns_mailbox,
        trace_cfg,
    )?;

    Ok((
        cfg,
        ActiveVideoResources {
            pipeline,
            accepted_config: cfg,
            _pw_capture: pw_capture,
            test_stop,
            test_thread,
            trace_writer,
        },
        shared,
        scream_cfg,
    ))
}

/// A connection's binding to a host session (see [`session_mgr`]).
pub struct SessionBinding {
    pub live: Arc<session_mgr::LiveSession>,
    /// The session existed before this connection attached.
    pub resumed: bool,
    /// Persistent-session owner (`None` for ephemeral per-connection sessions).
    pub manager: Option<Arc<session_mgr::SessionManager>>,
    /// Advertised in `SessionInfo` (`0` = ends on disconnect, `u32::MAX` = until ended).
    pub linger_secs: u32,
    /// The lease epoch (for publishing link stats to the manager).
    pub epoch: u64,
}

/// Serve a single authenticated client session with optional zero-copy video,
/// SCReAM OWD congestion control, adaptive RS/XOR FEC, packet pacing, and Opus audio.
///
/// The headless desktop (if any) lives exactly as long as this connection; the
/// daemon uses [`serve_bound_session`] with a [`session_mgr::SessionManager`]
/// instead so the game survives reconnects.
pub async fn serve_session_with_video<G: VirtualGamepad>(
    conn: CellwarpConnection,
    anti_deadzone: AntiDeadzoneConfig,
    gamepad: G,
    video_opts: Option<HostVideoOptions>,
) -> anyhow::Result<HostInputReceiver<G>> {
    let live = Arc::new(session_mgr::LiveSession::start(
        video_opts.as_ref(),
        apps::CatalogSource::fixed(apps::AppCatalog::empty()),
        None,
    )?);
    let result = serve_bound_session(
        conn,
        anti_deadzone,
        gamepad,
        video_opts,
        SessionBinding {
            live: live.clone(),
            resumed: false,
            manager: None,
            linger_secs: 0,
            epoch: 0,
        },
    )
    .await;
    let _ = tokio::task::spawn_blocking(move || live.shutdown()).await;
    result
}

/// Overscan the headless output should use given host policy and the client's
/// negotiated warp (Phase 4).
fn effective_overscan(opts: &HostVideoOptions, negotiated_warp: Option<&WarpStreamConfig>) -> u8 {
    match negotiated_warp {
        Some(w) if w.enabled => w.overscan_pct.min(10),
        Some(_) => 0,
        None if opts.warp_config.enabled => opts.warp_config.overscan_pct.min(10),
        None => 0,
    }
}

/// Serve one authenticated, trusted connection bound to `binding.live`.
pub async fn serve_bound_session<G: VirtualGamepad>(
    conn: CellwarpConnection,
    anti_deadzone: AntiDeadzoneConfig,
    gamepad: G,
    video_opts: Option<HostVideoOptions>,
    binding: SessionBinding,
) -> anyhow::Result<HostInputReceiver<G>> {
    let start = Instant::now();
    let (quic_conn, mut ctrl) = conn.split();
    let max_video_payload = effective_max_video_payload(&quic_conn).unwrap_or(1140) as u16;
    let live = binding.live.clone();
    let stats_mgr = binding.manager.clone();
    let stats_epoch = binding.epoch;
    let client_name = Arc::new(Mutex::new(String::new()));
    let ctrl_client_name = client_name.clone();
    // Protocol version from ClientHello: gates fields older clients can't decode.
    let client_version = Arc::new(std::sync::atomic::AtomicU8::new(1));
    let ctrl_client_version = client_version.clone();

    #[cfg(target_os = "linux")]
    let headless_mailbox: Option<Arc<SingleSlotMailbox<DmaBufFrame>>> = live.mailbox();
    #[cfg(target_os = "linux")]
    let headless_compositor = live.compositor();

    let latest_input_seq = Arc::new(AtomicU32::new(0));
    let idr_requested = Arc::new(AtomicBool::new(false));
    let stick_shared = Arc::new(HostRightStickShared::new(start));

    let (stats_tx, mut stats_rx) =
        mpsc::channel::<oneshot::Sender<cellwarp_protocol::input::InputDeduplicatorStats>>(8);

    #[cfg(target_os = "linux")]
    let net_ctrl: Arc<Mutex<Option<HostNetworkControl>>> = Arc::new(Mutex::new(None));
    #[cfg(target_os = "linux")]
    let fallback_shared = Arc::new(HostAdaptationShared::new(
        video_opts
            .as_ref()
            .map(|o| o.default_config.bitrate_kbps)
            .unwrap_or(2500),
        video_opts.as_ref().map(|o| o.default_config.fps).unwrap_or(60),
        video_opts
            .as_ref()
            .map(|o| o.audio_bitrate_kbps)
            .unwrap_or(96),
        video_opts.as_ref().map(|o| o.enable_fec).unwrap_or(true),
        video_opts.as_ref().map(|o| o.enable_pacing).unwrap_or(true),
    ));

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<ControlMessage>(16);
    let ctrl_quic_conn = quic_conn.clone();
    let ctrl_input_seq = latest_input_seq.clone();
    let ctrl_stick_shared = stick_shared.clone();
    let ctrl_idr_req = idr_requested.clone();
    let ctrl_out_loop_tx = ctrl_out_tx.clone();
    let ctrl_live = live.clone();
    let ctrl_manager = binding.manager.clone();
    let session_info_base = SessionInfo {
        resumed: binding.resumed,
        can_launch_apps: live.can_launch_apps(),
        linger_secs: binding.linger_secs,
        app: AppStatus::default(),
        hdr_capable: None,
    };
    #[cfg(target_os = "linux")]
    let session_hdr_capable = video_opts.as_ref().is_some_and(|o| {
        o.hdr.enabled && o.capture_mode == CaptureMode::HeadlessCompositor && live.hdr_capable()
    });
    #[cfg(not(target_os = "linux"))]
    let session_hdr_capable = false;
    #[cfg(target_os = "linux")]
    let ctrl_headless_mailbox = headless_mailbox.clone();
    #[cfg(target_os = "linux")]
    let ctrl_net_ctrl = net_ctrl.clone();
    #[cfg(target_os = "linux")]
    let ctrl_fallback_shared = fallback_shared.clone();

    // Push app exits/crashes to the client as they happen.
    let watch_live = live.clone();
    let watch_tx = ctrl_out_tx.clone();
    let app_watch = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let l = watch_live.clone();
            let change = tokio::task::spawn_blocking(move || l.take_app_change())
                .await
                .ok()
                .flatten();
            if let Some(st) = change {
                info!(app_id = %st.app_id, state = ?st.state, exit_code = st.exit_code, "session app status changed");
                if watch_tx.send(ControlMessage::AppStatus(st)).await.is_err() {
                    break;
                }
            }
        }
    });

    let ctrl_handle = tokio::spawn(async move {
        // Handle initial handshake messages cleanly before splitting ControlChannel.
        #[allow(unused_assignments, unused_mut)]
        let mut active_adapt_shared: Arc<HostAdaptationShared>;
        #[cfg(target_os = "linux")]
        {
            active_adapt_shared = ctrl_fallback_shared;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &ctrl_out_loop_tx;
            active_adapt_shared = Arc::new(HostAdaptationShared::new(2500, 60, 48, false, false));
        }

        // Process at least first message so stream is opened cleanly, then split send/recv.
        match ctrl.recv().await {
            Ok(first_msg) => {
                let first_reply = match first_msg {
                    ControlMessage::ClientHello {
                        protocol_version,
                        input_rate_hz,
                        client_name,
                    } => {
                        debug!(
                            protocol_version,
                            input_rate_hz,
                            client_name = %client_name,
                            "received ClientHello"
                        );
                        if let Ok(mut n) = ctrl_client_name.lock() {
                            *n = client_name.clone();
                        }
                        ctrl_client_version.store(protocol_version, Ordering::Release);
                        Some(ControlMessage::ServerHello {
                            protocol_version: PROTOCOL_VERSION,
                            max_datagram_payload: max_video_payload,
                            negotiated_input_rate_hz: input_rate_hz,
                        })
                    }
                    ControlMessage::InputStatsRequest => {
                        let (tx, rx) = oneshot::channel();
                        if stats_tx.send(tx).await.is_ok() {
                            rx.await.ok().map(ControlMessage::InputStatsResponse)
                        } else {
                            None
                        }
                    }
                    other => {
                        warn!("unexpected initial control message: {other:?}");
                        None
                    }
                };
                if let Some(reply) = first_reply {
                    if ctrl.send(&reply).await.is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                debug!("control stream closed before initial frame: {e}");
                return;
            }
        }

        let Ok((mut ctrl_tx, mut ctrl_rx)) = ctrl.into_split().await else {
            return;
        };

        let writer_task = tokio::spawn(async move {
            while let Some(msg) = ctrl_out_rx.recv().await {
                if ctrl_tx.send(&msg).await.is_err() {
                    break;
                }
            }
        });

        #[cfg(target_os = "linux")]
        let mut active_video: Option<ActiveVideoResources> = None;
        #[cfg(target_os = "linux")]
        let mut active_audio: Option<audio::AudioPipelineHandle> = None;
        #[cfg(target_os = "linux")]
        let mut negotiated_warp: Option<WarpStreamConfig> = None;
        #[cfg(target_os = "linux")]
        let mut last_video_offer: Option<VideoStreamConfig> = None;
        #[cfg(target_os = "linux")]
        let mut next_frame_id: u32 = 0;
        let mut end_requested = false;

        // Stop the running pipeline, remembering where its frame ids ended.
        #[cfg(target_os = "linux")]
        fn stop_video(
            active_video: &mut Option<ActiveVideoResources>,
            shared: &Arc<HostAdaptationShared>,
            next_frame_id: &mut u32,
        ) {
            if let Some(prev) = active_video.take() {
                *next_frame_id = (*next_frame_id).max(shared.next_frame_id.load(Ordering::Relaxed));
                prev.shutdown();
            }
        }

        loop {
            let msg = match ctrl_rx.recv().await {
                Ok(m) => m,
                Err(e) => {
                    debug!("control stream ended: {e}");
                    break;
                }
            };

            let reply = match msg {
                ControlMessage::ClientHello {
                    protocol_version,
                    input_rate_hz,
                    client_name,
                } => {
                    debug!(protocol_version, input_rate_hz, %client_name, "received ClientHello");
                    ControlMessage::ServerHello {
                        protocol_version: PROTOCOL_VERSION,
                        max_datagram_payload: max_video_payload,
                        negotiated_input_rate_hz: input_rate_hz,
                    }
                }
                ControlMessage::InputStatsRequest => {
                    let (tx, rx) = oneshot::channel();
                    if stats_tx.send(tx).await.is_err() {
                        break;
                    }
                    let Ok(stats) = rx.await else {
                        break;
                    };
                    ControlMessage::InputStatsResponse(stats)
                }
                ControlMessage::Ping {
                    nonce,
                    client_time_us,
                } => ControlMessage::Pong {
                    nonce,
                    client_time_us,
                    host_time_us: start.elapsed().as_micros() as u64,
                },
                ControlMessage::WarpOffer(offer) => {
                    #[cfg(target_os = "linux")]
                    {
                        let base = video_opts.as_ref().map(|o| o.warp_config).unwrap_or_default();
                        let acc = WarpStreamConfig {
                            enabled: base.enabled && offer.enabled,
                            overscan_pct: if base.overscan_pct > 0 {
                                base.overscan_pct.min(10)
                            } else {
                                offer.overscan_pct.min(10)
                            },
                            fov_deg: offer.fov_deg.clamp(50, 120),
                            hud_mask_enabled: base.hud_mask_enabled && offer.hud_mask_enabled,
                            hud_grid_w: offer.hud_grid_w.clamp(32, 128),
                            hud_grid_h: offer.hud_grid_h.clamp(18, 72),
                            nominal_width: offer.nominal_width.max(128),
                            nominal_height: offer.nominal_height.max(128),
                        };
                        let prev_warp = negotiated_warp.replace(acc);
                        if ctrl_out_loop_tx
                            .send(ControlMessage::WarpAccept(acc))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        // Warp negotiated *after* video (the FFI's historical order):
                        // the running pipeline was sized/cropped for the host default
                        // warp, so rebuild it for the client's overscan & warp state.
                        if let (Some(opts), Some(offer_v)) = (video_opts.as_ref(), last_video_offer) {
                            let prev_enabled = prev_warp.map(|w| w.enabled).unwrap_or(base.enabled);
                            let changed = active_video.is_some()
                                && (effective_overscan(opts, prev_warp.as_ref())
                                    != effective_overscan(opts, Some(&acc))
                                    || prev_enabled != acc.enabled);
                            if changed {
                                info!(
                                    overscan_pct = acc.overscan_pct,
                                    warp_enabled = acc.enabled,
                                    "warp negotiated after video; rebuilding pipeline for new geometry"
                                );
                                if opts.capture_mode == CaptureMode::HeadlessCompositor {
                                    if let (Some(cfg), Some(cur)) = (opts.headless.as_ref(), ctrl_live.mode()) {
                                        let mut mode = cfg.mode_for_offer(
                                            offer_v.width,
                                            offer_v.height,
                                            effective_overscan(opts, Some(&acc)),
                                        );
                                        mode.refresh_mhz = cur.refresh_mhz;
                                        if mode != cur {
                                            if let Err(e) = ctrl_live.set_mode(mode) {
                                                warn!("failed to resize virtual output for warp: {e:#}");
                                            }
                                        }
                                    }
                                }
                                stop_video(&mut active_video, &active_adapt_shared, &mut next_frame_id);
                                match start_video_pipeline(
                                    opts,
                                    offer_v,
                                    negotiated_warp,
                                    ctrl_quic_conn.clone(),
                                    ctrl_input_seq.clone(),
                                    ctrl_stick_shared.clone(),
                                    ctrl_idr_req.clone(),
                                    start,
                                    ctrl_headless_mailbox.clone(),
                                    next_frame_id,
                                )
                                .await
                                {
                                    Ok((_accepted, resources, shared, scream_cfg)) => {
                                        active_video = Some(resources);
                                        active_adapt_shared = shared.clone();
                                        *ctrl_net_ctrl.lock().expect("net_ctrl mutex") =
                                            Some(HostNetworkControl::new(scream_cfg, shared));
                                    }
                                    Err(e) => warn!("failed restarting video pipeline after warp change: {e:#}"),
                                }
                            }
                        }
                        continue;
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        ControlMessage::WarpAccept(WarpStreamConfig {
                            enabled: false,
                            ..offer
                        })
                    }
                }
                ControlMessage::VideoOffer(offer) => {
                    #[cfg(target_os = "linux")]
                    {
                        let Some(opts) = video_opts.as_ref() else {
                            warn!("received VideoOffer without host video options configured");
                            continue;
                        };
                        if opts.capture_mode == CaptureMode::None {
                            warn!("received VideoOffer while host --capture=none");
                            continue;
                        }
                        let mut offer = offer;
                        if offer.pixel_format.is_hdr() && !session_hdr_capable {
                            info!("client asked for HDR10 but this host/session can't; streaming SDR");
                            offer.pixel_format = PixelFormat::Nv12;
                        }
                        last_video_offer = Some(offer);
                        // A headless session owns the virtual output: size it to
                        // the client's request (keeping the current refresh rate,
                        // which `VirtualOutputOffer` controls). Geometry-only
                        // changes on a running pipeline are applied in place — the
                        // encoder rebuilds itself from the first frame rendered at
                        // the new size with a fresh VPS/SPS/PPS + IDR.
                        let mut resized_in_place = None;
                        if opts.capture_mode == CaptureMode::HeadlessCompositor
                            && offer.width >= 128
                            && offer.height >= 128
                        {
                            if let (Some(config), Some(cur)) = (opts.headless.as_ref(), ctrl_live.mode()) {
                                let mut mode = config.mode_for_offer(
                                    offer.width,
                                    offer.height,
                                    effective_overscan(opts, negotiated_warp.as_ref()),
                                );
                                mode.refresh_mhz = cur.refresh_mhz;
                                let applied = if mode != cur {
                                    match ctrl_live.set_mode(mode) {
                                        Ok(a) => Some((a.width, a.height)),
                                        Err(e) => {
                                            warn!("failed to resize virtual output: {e:#}");
                                            None
                                        }
                                    }
                                } else {
                                    Some(mode.encoded_dimensions())
                                };
                                if let (Some((w, h)), Some(active)) = (applied, active_video.as_ref()) {
                                    let codec_unchanged = active.accepted_config.codec == offer.codec
                                        && active.accepted_config.pixel_format == offer.pixel_format;
                                    if codec_unchanged {
                                        let mut accepted = active.accepted_config;
                                        accepted.width = w;
                                        accepted.height = h;
                                        accepted.fps = offer.fps.clamp(1, 240);
                                        if offer.bitrate_kbps > 0 {
                                            accepted.bitrate_kbps = offer.bitrate_kbps.clamp(300, 100_000);
                                        }
                                        if offer.intra_refresh_frames > 0 {
                                            accepted.intra_refresh_frames = offer.intra_refresh_frames;
                                        }
                                        accepted.roi_preset = offer.roi_preset;
                                        resized_in_place = Some(accepted);
                                    }
                                }
                            }
                        }
                        if let Some(accepted) = resized_in_place {
                            // Frame-rate / bitrate changes take effect in the running
                            // rate controller (the encoder follows its decisions).
                            if let Some(nc) = ctrl_net_ctrl.lock().expect("net_ctrl mutex").as_mut() {
                                nc.scream.reconfigure(
                                    accepted.fps,
                                    (offer.bitrate_kbps > 0).then_some(accepted.bitrate_kbps),
                                );
                            }
                            if let Some(active) = active_video.as_mut() {
                                active.accepted_config = accepted;
                            }
                            info!(
                                width = accepted.width,
                                height = accepted.height,
                                fps = accepted.fps,
                                bitrate_kbps = accepted.bitrate_kbps,
                                "applied client re-offer in place"
                            );
                            ctrl_idr_req.store(true, Ordering::Release);
                            ControlMessage::VideoAccept(accepted)
                        } else {
                            stop_video(&mut active_video, &active_adapt_shared, &mut next_frame_id);
                            // Switch the virtual output between SDR and HDR10 before
                            // the new encoder starts consuming its frames.
                            if opts.capture_mode == CaptureMode::HeadlessCompositor {
                                let want_hdr = offer.pixel_format.is_hdr();
                                let l = ctrl_live.clone();
                                let hdr = opts.hdr;
                                let applied = tokio::task::spawn_blocking(move || {
                                    l.set_color_mode(want_hdr, hdr.sdr_white_nits, hdr.peak_nits)
                                })
                                .await;
                                match applied {
                                    Ok(Ok(on)) if on != want_hdr => offer.pixel_format = PixelFormat::Nv12,
                                    Ok(Ok(_)) => {}
                                    Ok(Err(e)) => {
                                        warn!("failed to switch virtual output colour mode: {e:#}");
                                        if want_hdr {
                                            offer.pixel_format = PixelFormat::Nv12;
                                        }
                                    }
                                    Err(e) => warn!("colour mode task failed: {e}"),
                                }
                            }
                            match start_video_pipeline(
                                opts,
                                offer,
                                negotiated_warp,
                                ctrl_quic_conn.clone(),
                                ctrl_input_seq.clone(),
                                ctrl_stick_shared.clone(),
                                ctrl_idr_req.clone(),
                                start,
                                ctrl_headless_mailbox.clone(),
                                next_frame_id,
                            )
                            .await
                            {
                                Ok((accepted, resources, shared, scream_cfg)) => {
                                    active_video = Some(resources);
                                    active_adapt_shared = shared.clone();
                                    *ctrl_net_ctrl.lock().expect("net_ctrl mutex") =
                                        Some(HostNetworkControl::new(scream_cfg, shared));
                                    ControlMessage::VideoAccept(accepted)
                                }
                                Err(e) => {
                                    warn!("failed starting video pipeline: {e:#}");
                                    continue;
                                }
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = (&video_opts, &ctrl_quic_conn, &ctrl_input_seq, &active_adapt_shared, offer);
                        continue;
                    }
                }
                ControlMessage::AudioOffer(offer) => {
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(prev_a) = active_audio.take() {
                            let _ = prev_a.stop();
                        }
                        let mode = video_opts
                            .as_ref()
                            .map(|o| o.audio_mode)
                            .unwrap_or(AudioCaptureMode::None);
                        if !offer.enabled || mode == AudioCaptureMode::None {
                            ControlMessage::AudioAccept(AudioStreamConfig {
                                enabled: false,
                                ..offer
                            })
                        } else {
                            let opts_ref = video_opts.as_ref().unwrap();
                            let accepted = AudioStreamConfig {
                                enabled: true,
                                sample_rate_hz: 48_000,
                                channels: 2,
                                frame_duration_ms: 20,
                                bitrate_kbps: offer
                                    .bitrate_kbps
                                    .max(opts_ref.audio_bitrate_kbps)
                                    .clamp(32, 128),
                                inband_fec: offer.inband_fec,
                                silence_suppression: opts_ref.silence_suppression
                                    && offer.silence_suppression,
                            };
                            // Prefer the session-lifetime sink so the game's audio
                            // stream stays routed to it across reconnects.
                            let started = match ctrl_live.audio() {
                                Some(source) => audio::AudioPipelineHandle::start_with_source(
                                    &source,
                                    accepted,
                                    ctrl_quic_conn.clone(),
                                    active_adapt_shared.clone(),
                                    start,
                                ),
                                None => audio::AudioPipelineHandle::start(
                                    mode,
                                    accepted,
                                    ctrl_quic_conn.clone(),
                                    active_adapt_shared.clone(),
                                    start,
                                ),
                            };
                            match started {
                                Ok(handle) => {
                                    active_audio = Some(handle);
                                    ControlMessage::AudioAccept(accepted)
                                }
                                Err(e) => {
                                    warn!("failed starting host Opus audio pipeline: {e:#}");
                                    ControlMessage::AudioAccept(AudioStreamConfig {
                                        enabled: false,
                                        ..accepted
                                    })
                                }
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        ControlMessage::AudioAccept(AudioStreamConfig {
                            enabled: false,
                            ..offer
                        })
                    }
                }
                ControlMessage::RequestIdr { reason_code } => {
                    debug!(reason_code, "client requested IDR recovery frame");
                    ctrl_idr_req.store(true, Ordering::Release);
                    continue;
                }
                ControlMessage::VirtualOutputOffer(requested) => {
                    // Client panel geometry + refresh. Width/height are the nominal
                    // viewport; overscan follows host warp policy.
                    #[cfg(target_os = "linux")]
                    {
                        let mut reply = ControlMessage::VirtualOutputAccept {
                            width: 0,
                            height: 0,
                            refresh_mhz: 0,
                        };
                        if let (Some(opts), Some(_)) = (video_opts.as_ref(), ctrl_live.mode()) {
                            // Overscan always follows the negotiated warp: the
                            // pipeline's crop margins were derived from it.
                            let mode = VirtualOutputMode {
                                overscan_pct: effective_overscan(opts, negotiated_warp.as_ref()),
                                ..requested
                            };
                            match ctrl_live.set_mode(mode) {
                                Ok(applied) => {
                                    info!(
                                        width = applied.width,
                                        height = applied.height,
                                        refresh_mhz = applied.refresh_mhz,
                                        "applied client VirtualOutputOffer"
                                    );
                                    ctrl_idr_req.store(true, Ordering::Release);
                                    reply = ControlMessage::VirtualOutputAccept {
                                        width: applied.width,
                                        height: applied.height,
                                        refresh_mhz: applied.refresh_mhz,
                                    };
                                }
                                Err(e) => warn!("rejected VirtualOutputOffer: {e:#}"),
                            }
                        }
                        reply
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = requested;
                        ControlMessage::VirtualOutputAccept {
                            width: 0,
                            height: 0,
                            refresh_mhz: 0,
                        }
                    }
                }
                ControlMessage::SessionQuery => {
                    let l = ctrl_live.clone();
                    let app = tokio::task::spawn_blocking(move || l.app_status())
                        .await
                        .unwrap_or_default();
                    let v3 = ctrl_client_version.load(Ordering::Acquire)
                        >= cellwarp_protocol::control::SESSION_INFO_HDR_MIN_VERSION;
                    ControlMessage::SessionInfo(SessionInfo {
                        app,
                        hdr_capable: v3.then_some(session_hdr_capable),
                        ..session_info_base.clone()
                    })
                }
                ControlMessage::ListApps => ControlMessage::AppList(ctrl_live.apps().current().entries()),
                ControlMessage::GetAppCover { app_id } => {
                    // Stream the cover back-to-back over the control stream (no
                    // per-chunk round trip). Clients should fetch covers while
                    // browsing, not mid-stream, since this shares the link.
                    let catalog = ctrl_live.apps().current();
                    let none = ControlMessage::AppCoverChunk {
                        app_id: app_id.clone(),
                        cover_etag: 0,
                        format: cellwarp_protocol::control::ImageFormat::None,
                        total_len: 0,
                        offset: 0,
                        data: Vec::new(),
                    };
                    match catalog.cover(&app_id) {
                        None => none,
                        Some(cover) => {
                            let total = cover.bytes.len() as u32;
                            let mut failed = false;
                            for (i, chunk) in cover.bytes.chunks(cellwarp_protocol::control::MAX_COVER_CHUNK).enumerate() {
                                let msg = ControlMessage::AppCoverChunk {
                                    app_id: app_id.clone(),
                                    cover_etag: cover.etag,
                                    format: cover.format,
                                    total_len: total,
                                    offset: (i * cellwarp_protocol::control::MAX_COVER_CHUNK) as u32,
                                    data: chunk.to_vec(),
                                };
                                if ctrl_out_loop_tx.send(msg).await.is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                break;
                            }
                            continue;
                        }
                    }
                }
                ControlMessage::LaunchApp { app_id } => {
                    let l = ctrl_live.clone();
                    let st = tokio::task::spawn_blocking(move || l.launch_app(&app_id))
                        .await
                        .unwrap_or_default();
                    ControlMessage::AppStatus(st)
                }
                ControlMessage::StopApp => {
                    let l = ctrl_live.clone();
                    let st = tokio::task::spawn_blocking(move || l.stop_app())
                        .await
                        .unwrap_or_default();
                    ControlMessage::AppStatus(st)
                }
                ControlMessage::EndSession => {
                    info!("client ended the session");
                    let _ = ctrl_out_loop_tx.send(ControlMessage::SessionEnded).await;
                    end_requested = true;
                    break;
                }
                other => {
                    warn!("ignoring unexpected control message on host: {other:?}");
                    continue;
                }
            };

            if ctrl_out_loop_tx.send(reply).await.is_err() {
                break;
            }
        }

        drop(ctrl_out_loop_tx);

        #[cfg(target_os = "linux")]
        {
            if let Some(a) = active_audio.take() {
                let astats = a.stop();
                info!(
                    audio_frames = astats.frames_encoded,
                    silence_keepalives = astats.silence_keepalives_sent,
                    packets = astats.packets_sent,
                    "stopped host audio pipeline"
                );
            }
            if let Some(video) = active_video.take() {
                video.shutdown();
            }
        }

        if end_requested {
            // Tear down first so the client sees the game gone, then let the
            // `SessionEnded` reply drain before closing.
            let mgr = ctrl_manager.clone();
            let l = ctrl_live.clone();
            let _ = tokio::task::spawn_blocking(move || match mgr {
                Some(m) => m.end_session(),
                None => l.shutdown(),
            })
            .await;
            let _ = tokio::time::timeout(Duration::from_millis(500), writer_task).await;
            ctrl_quic_conn.close(
                quinn::VarInt::from_u32(CLOSE_SESSION_ENDED),
                b"session ended",
            );
        } else {
            let _ = writer_task.await;
        }
    });

    let mut receiver = HostInputReceiver::with_shared_state(
        gamepad,
        anti_deadzone,
        latest_input_seq,
        stick_shared,
    );
    let mut last_recovery_req: Option<Instant> = None;
    let mut last_stats_publish: Option<Instant> = None;

    loop {
        tokio::select! {
            biased;
            dgram = quic_conn.read_datagram() => {
                match dgram {
                    Ok(bytes) => {
                        match bytes.first().copied() {
                            Some(t) if t == DatagramType::UplinkInput as u8 => {
                                if let Err(e) = receiver.handle_datagram(&bytes) {
                                    warn!("failed to handle uplink input datagram: {e}");
                                }
                            }
                            Some(t) if t == DatagramType::UplinkFeedback as u8 => {
                                match UplinkFeedbackDatagram::from_wire_bytes(&bytes) {
                                    Ok(fb) => {
                                        #[cfg(target_os = "linux")]
                                        {
                                            let guard = net_ctrl.lock().expect("net_ctrl mutex");
                                            if let Some(c) = guard.as_ref() {
                                                if (fb.flags & FEEDBACK_FLAG_REF_CLEAN) != 0 {
                                                    c.shared.push_clean_ack(fb.ack_frame_id.get());
                                                }
                                                if (fb.flags & FEEDBACK_FLAG_REQUEST_IDR) != 0
                                                    && recovery_allowed(&mut last_recovery_req, &quic_conn)
                                                {
                                                    c.shared.recovery_requested.store(true, Ordering::Release);
                                                }
                                            } else if (fb.flags & FEEDBACK_FLAG_REQUEST_IDR) != 0 {
                                                idr_requested.store(true, Ordering::Release);
                                            }
                                        }
                                        #[cfg(not(target_os = "linux"))]
                                        if (fb.flags & FEEDBACK_FLAG_REQUEST_IDR) != 0 {
                                            idr_requested.store(true, Ordering::Release);
                                        }
                                    }
                                    Err(e) => {
                                        warn!("invalid uplink feedback datagram: {e}");
                                    }
                                }
                            }
                            Some(t) if t == DatagramType::UplinkNetworkFeedback as u8 => {
                                #[cfg(target_os = "linux")]
                                match UplinkNetworkFeedbackDatagram::from_wire_bytes(&bytes) {
                                    Ok(fb) => {
                                        let wants_recovery = (fb.flags & FEEDBACK_NET_FLAG_REQUEST_IDR) != 0
                                            && recovery_allowed(&mut last_recovery_req, &quic_conn);
                                        let now_ms = start.elapsed().as_millis() as u64;
                                        let notify = {
                                            let mut guard = net_ctrl.lock().expect("net_ctrl mutex");
                                            if wants_recovery {
                                                match guard.as_ref() {
                                                    Some(c) => c.shared.recovery_requested.store(true, Ordering::Release),
                                                    None => idr_requested.store(true, Ordering::Release),
                                                }
                                            }
                                            let rtt_ms = quic_conn.rtt().as_millis() as u64;
                                            guard.as_mut().and_then(|c| {
                                                c.scream.set_rtt_ms(rtt_ms);
                                                c.on_feedback(fb, now_ms)
                                            })
                                        };
                                        if let Some(msg) = notify {
                                            let _ = ctrl_out_tx.try_send(msg);
                                        }
                                        if let Some(mgr) = stats_mgr.as_ref() {
                                            if last_stats_publish.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                                                last_stats_publish = Some(Instant::now());
                                                let mut stats = session_mgr::LinkStats {
                                                    device: client_name.lock().map(|n| n.clone()).unwrap_or_default(),
                                                    peer: quic_conn.remote_address().to_string(),
                                                    connected_secs: start.elapsed().as_secs(),
                                                    rtt_ms: quic_conn.rtt().as_millis() as u32,
                                                    qdelay_ms: fb.owd_qdelay_us.get() as f32 / 1000.0,
                                                    loss_pct: f32::from(fb.loss_permille.get()) / 10.0,
                                                    ..Default::default()
                                                };
                                                if let Some(c) = net_ctrl.lock().expect("net_ctrl mutex").as_ref() {
                                                    stats.bitrate_kbps = c.shared.total_pacing_kbps.load(Ordering::Relaxed);
                                                    stats.fps = c.shared.target_fps.load(Ordering::Relaxed);
                                                    stats.fec_pct = f32::from(c.shared.fec_ratio_permille.load(Ordering::Relaxed)) / 10.0;
                                                    stats.recoveries = c.shared.recovery_frames.load(Ordering::Relaxed);
                                                }
                                                if let Some(mode) = live.mode() {
                                                    let (w, h) = mode.encoded_dimensions();
                                                    stats.width = w;
                                                    stats.height = h;
                                                    stats.refresh_hz = mode.refresh_hz();
                                                }
                                                mgr.publish_stats(stats_epoch, stats);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        warn!("invalid uplink network feedback datagram: {e}");
                                    }
                                }
                            }
                            Some(t) if t == DatagramType::UplinkHid as u8 => {
                                #[cfg(target_os = "linux")]
                                match UplinkHidDatagram::from_wire_bytes(&bytes) {
                                    Ok(hid) => {
                                        if let Some(compositor) = headless_compositor.as_ref() {
                                            let events: Vec<_> = hid.iter_events().collect();
                                            compositor.inject_hid(&events);
                                        }
                                    }
                                    Err(e) => warn!("invalid uplink HID datagram: {e}"),
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e) => {
                        debug!("datagram loop closed: {e}");
                        break;
                    }
                }
            }
            Some(reply_tx) = stats_rx.recv() => {
                let _ = reply_tx.send(receiver.stats());
            }
        }
    }

    app_watch.abort();
    let _ = app_watch.await;
    // Drop our sender so the control writer can drain and exit, then give the
    // control task time to stop pipelines (and finish an `EndSession` teardown).
    drop(ctrl_out_tx);
    let mut ctrl_handle = ctrl_handle;
    if tokio::time::timeout(Duration::from_secs(10), &mut ctrl_handle)
        .await
        .is_err()
    {
        warn!("control task did not stop within 10 s; aborting it");
        ctrl_handle.abort();
        let _ = ctrl_handle.await;
    }

    Ok(receiver)
}

/// Rate-limit client recovery requests to one per RTT (≥ 100 ms): further
/// requests inside one RTT are for the same loss, since the recovery frame
/// cannot have reached the client yet.
fn recovery_allowed(last: &mut Option<Instant>, conn: &quinn::Connection) -> bool {
    let window = conn.rtt().max(Duration::from_millis(100));
    if last.is_none_or(|t| t.elapsed() >= window) {
        *last = Some(Instant::now());
        true
    } else {
        false
    }
}
