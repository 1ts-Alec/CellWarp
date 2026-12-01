//! Host capture-to-encode-to-QUIC-socket video streaming pipeline with
//! SCReAM congestion control, adaptive RS/XOR FEC, packet pacing, and dynamic FPS stepping.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_protocol::camera_cal::CameraGainCalibrator;
use cellwarp_protocol::hud_mask::{dilate_binary_mask, encode_hud_mask};
use cellwarp_protocol::video::WarpStreamConfig;
use cellwarp_protocol::wire::{
    DownlinkHudMaskHeader, DownlinkVideoSliceHeader, DownlinkWarpTelemetryDatagram,
    HUD_MASK_FLAG_ENABLED, HUD_MASK_FLAG_RAW_BITPACK, VIDEO_FLAG_END_OF_FRAME, VIDEO_FLAG_IDR,
    VIDEO_FLAG_INTRA_REFRESH, VIDEO_FLAG_RECOVERY, WARP_FLAG_LOCKED, WARP_FLAG_PANNING,
};
use cellwarp_transport::effective_max_video_payload;
use cellwarp_telemetry::{HostFrameTrace, TraceWriter};
use tracing::{debug, error, info, warn};

use crate::capture::mailbox::SingleSlotMailbox;
use crate::capture::DmaBufFrame;
use crate::encode::pacer::{build_paced_frame_job, HostPacketPacer};
use crate::encode::{EncodedFrame, FrameParams, RefreshRequest, VideoEncoder};
use crate::input_rx::HostRightStickShared;

/// Aggregate performance telemetry recorded by the host video pipeline.
#[derive(Copy, Clone, Debug, Default)]
pub struct VideoPipelineStats {
    pub frames_encoded: u64,
    pub slices_sent: u64,
    pub fec_parity_slices_sent: u64,
    pub idr_frames: u64,
    pub intra_refresh_frames: u64,
    pub preempted_frames: u64,
    pub total_encoded_bytes: u64,
    pub total_encode_us: u64,
    pub total_capture_to_socket_us: u64,
    pub max_capture_to_socket_us: u64,
    pub total_pacing_span_us: u64,
}

impl VideoPipelineStats {
    pub fn avg_encode_ms(&self) -> f64 {
        if self.frames_encoded == 0 {
            0.0
        } else {
            (self.total_encode_us as f64) / (self.frames_encoded as f64) / 1000.0
        }
    }

    pub fn avg_capture_to_socket_ms(&self) -> f64 {
        if self.frames_encoded == 0 {
            0.0
        } else {
            (self.total_capture_to_socket_us as f64) / (self.frames_encoded as f64) / 1000.0
        }
    }

    pub fn avg_pacing_span_ms(&self) -> f64 {
        if self.frames_encoded == 0 {
            0.0
        } else {
            (self.total_pacing_span_us as f64) / (self.frames_encoded as f64) / 1000.0
        }
    }
}

/// Lockless runtime adaptation parameters shared between SCReAM CC, video encoder,
/// audio encoder, and packet pacer.
#[derive(Debug)]
pub struct HostAdaptationShared {
    pub total_pacing_kbps: AtomicU32,
    pub media_bitrate_kbps: AtomicU32,
    pub target_fps: AtomicU16,
    pub base_fps: u16,
    pub audio_bitrate_kbps: AtomicU16,
    /// Configured `--audio-bitrate-kbps`: the adaptive audio rate never exceeds it.
    pub audio_cap_kbps: u16,
    /// Smoothed loss permille mirrored from `AdaptiveFecPolicy` or feedback.
    pub fec_parity_override: AtomicU16,
    /// Active target overhead ratio in permille (`0..=350`).
    pub fec_ratio_permille: AtomicU16,
    pub enable_fec: bool,
    pub enable_pacing: bool,
    /// Monotonic client-visible frame id.
    ///
    /// Lives here (rather than in the encoder) so a pipeline restart — codec
    /// change, capture switch, or a virtual output resize — continues the frame
    /// sequence instead of restarting at zero, which receivers discard as stale.
    pub next_frame_id: AtomicU32,
    /// Latest network queue delay reported by the client (microseconds).
    pub last_qdelay_us: AtomicU32,
    /// Latest slice loss permille reported by SCReAM (`0..=1000`).
    pub last_loss_permille: AtomicU16,
    /// Client lost its reference chain; next frame should be a recovery frame
    /// (ACK-anchored P-frame, or IDR when no anchor is usable).
    pub recovery_requested: AtomicBool,
    /// Frame ids the client decoded with an intact chain, awaiting the encoder.
    clean_acks: Mutex<Vec<u32>>,
    /// Recovery P-frames emitted / recovery requests that needed an IDR.
    pub recovery_frames: AtomicU64,
}

impl HostAdaptationShared {
    pub fn new(
        initial_bitrate_kbps: u32,
        initial_fps: u16,
        initial_audio_kbps: u16,
        enable_fec: bool,
        enable_pacing: bool,
    ) -> Self {
        Self {
            total_pacing_kbps: AtomicU32::new(initial_bitrate_kbps),
            media_bitrate_kbps: AtomicU32::new(initial_bitrate_kbps),
            target_fps: AtomicU16::new(initial_fps.max(1)),
            base_fps: initial_fps.max(1),
            audio_bitrate_kbps: AtomicU16::new(initial_audio_kbps),
            audio_cap_kbps: initial_audio_kbps,
            fec_parity_override: AtomicU16::new(u16::MAX),
            fec_ratio_permille: AtomicU16::new(0),
            next_frame_id: AtomicU32::new(0),
            last_qdelay_us: AtomicU32::new(0),
            last_loss_permille: AtomicU16::new(0),
            recovery_requested: AtomicBool::new(false),
            clean_acks: Mutex::new(Vec::with_capacity(64)),
            recovery_frames: AtomicU64::new(0),
            enable_fec,
            enable_pacing,
        }
    }

    /// Continue the client-visible frame sequence of a previous pipeline.
    pub fn with_first_frame_id(self, first_frame_id: u32) -> Self {
        self.next_frame_id.store(first_frame_id, Ordering::Relaxed);
        self
    }

    /// Queue a `FEEDBACK_FLAG_REF_CLEAN` ACK for the encoder thread.
    pub fn push_clean_ack(&self, frame_id: u32) {
        if let Ok(mut acks) = self.clean_acks.lock() {
            // Bounded: if the encoder stalls, only the newest ACKs matter.
            if acks.len() >= 256 {
                acks.drain(..128);
            }
            acks.push(frame_id);
        }
    }

    fn drain_clean_acks(&self, out: &mut Vec<u32>) {
        out.clear();
        if let Ok(mut acks) = self.clean_acks.lock() {
            out.append(&mut acks);
        }
    }

    /// Compute parity slice count per 180-slice stripe for a frame with `data_slices`.
    pub fn compute_parity_for_frame(&self, data_slices: usize, is_idr: bool) -> u16 {
        if !self.enable_fec {
            return 0;
        }
        let ov = self.fec_parity_override.load(Ordering::Relaxed);
        if ov != u16::MAX {
            return ov;
        }
        let ratio = f32::from(self.fec_ratio_permille.load(Ordering::Relaxed)) / 1000.0;
        cellwarp_protocol::fec::parity_for_ratio(data_slices, ratio, is_idr)
    }
}

/// How long an IDR of `bytes` takes to reach the client: its send time at
/// `bitrate_kbps` (paced at that rate), one RTT, and a margin for the client's
/// reassembly and feedback cadence. Bounded to [150 ms, 1.5 s].
pub(crate) fn keyframe_flight_time(bytes: usize, bitrate_kbps: u32, rtt: Duration) -> Duration {
    let send_ms = (bytes as f64 * 8.0) / f64::from(bitrate_kbps.max(200));
    let total = Duration::from_secs_f64(send_ms / 1000.0) + rtt + Duration::from_millis(50);
    total.clamp(Duration::from_millis(150), Duration::from_millis(1500))
}

/// Immediately slice an [`EncodedFrame`] into MTU-safe [`DownlinkVideoSliceHeader`]
/// datagrams and transmit them (used directly by unit/Phase-2 latency benchmarks).
pub fn slice_and_send_frame(
    conn: &quinn::Connection,
    frame: &EncodedFrame,
    max_payload: usize,
) -> Result<u16, String> {
    let chunk_cap = max_payload.max(128);
    let total_slices = frame.data.len().div_ceil(chunk_cap).max(1);
    let total_slices_u16 = u16::try_from(total_slices).map_err(|_| {
        format!(
            "encoded frame {} too large ({} bytes -> {total_slices} slices)",
            frame.frame_id,
            frame.data.len()
        )
    })?;

    let mut base_flags = 0u8;
    if frame.is_idr {
        base_flags |= VIDEO_FLAG_IDR;
    }
    if frame.recovery {
        base_flags |= VIDEO_FLAG_RECOVERY;
    }
    if frame.intra_refresh {
        base_flags |= VIDEO_FLAG_INTRA_REFRESH;
    }

    let mut scratch = Vec::with_capacity(DownlinkVideoSliceHeader::SIZE + chunk_cap);
    for idx in 0..total_slices {
        let start = idx * chunk_cap;
        let end = ((idx + 1) * chunk_cap).min(frame.data.len());
        let slice_bytes = if frame.data.is_empty() {
            &[][..]
        } else {
            &frame.data[start..end]
        };

        let mut flags = base_flags;
        if idx + 1 == total_slices {
            flags |= VIDEO_FLAG_END_OF_FRAME;
        }
        let hdr = DownlinkVideoSliceHeader::new(
            frame.frame_id,
            frame.ack_input_seq,
            frame.host_encode_ts_us,
            idx as u16,
            total_slices_u16,
            0,
            flags,
        );
        hdr.encode_slice(slice_bytes, &mut scratch)
            .map_err(|e| e.to_string())?;
        conn.send_datagram(Bytes::copy_from_slice(&scratch))
            .map_err(|e| e.to_string())?;
    }

    Ok(total_slices_u16)
}

/// Host Phase 4 GPU optical-flow, camera-gain calibration, & static HUD masking parameters.
#[derive(Clone, Debug)]
pub struct HostWarpContext {
    pub warp_config: WarpStreamConfig,
    pub crop_uv_min: [f32; 2],
    pub crop_uv_max: [f32; 2],
    pub drm_device: PathBuf,
    pub stick_shared: Arc<HostRightStickShared>,
}

/// Host per-frame CSV trace writer and periodic stats logging configuration.
#[derive(Clone)]
pub struct HostTraceConfig {
    pub writer: Arc<TraceWriter<HostFrameTrace>>,
    pub stats_interval: Duration,
}

/// Handle owning the dedicated OS hardware encoding + pacing threads.
pub struct VideoPipelineHandle {
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    thread: Option<JoinHandle<VideoPipelineStats>>,
    /// Whether this pipeline owns the mailbox and may close it on stop.
    owns_mailbox: bool,
}

impl VideoPipelineHandle {
    /// Spawn the capture-mailbox -> encoder -> pacer/QUIC thread with default adaptation.
    pub fn spawn(
        encoder: Box<dyn VideoEncoder>,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
        conn: quinn::Connection,
        latest_input_seq: Arc<AtomicU32>,
        idr_requested: Arc<AtomicBool>,
        session_start: Instant,
    ) -> anyhow::Result<Self> {
        let cfg = *encoder.config();
        let adaptation = Arc::new(HostAdaptationShared::new(
            cfg.bitrate_kbps,
            cfg.fps,
            48,
            true,
            true,
        ));
        Self::spawn_with_adaptation(
            encoder,
            mailbox,
            conn,
            latest_input_seq,
            idr_requested,
            adaptation,
            session_start,
        )
    }

    /// Spawn the full Phase 3 capture-mailbox -> dynamic-rate encoder -> FEC -> packet-pacer pipeline.
    pub fn spawn_with_adaptation(
        encoder: Box<dyn VideoEncoder>,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
        conn: quinn::Connection,
        latest_input_seq: Arc<AtomicU32>,
        idr_requested: Arc<AtomicBool>,
        adaptation: Arc<HostAdaptationShared>,
        session_start: Instant,
    ) -> anyhow::Result<Self> {
        Self::spawn_full(
            encoder,
            mailbox,
            conn,
            latest_input_seq,
            idr_requested,
            adaptation,
            session_start,
            None,
            std::path::PathBuf::from("/dev/dri/renderD128"),
            true,
        )
    }

    /// Spawn the full Phase 4 pipeline adding host GPU optical flow, camera calibration,
    /// and compressed static HUD mask datagrams alongside the sub-8 ms video path.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_full(
        encoder: Box<dyn VideoEncoder>,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
        conn: quinn::Connection,
        latest_input_seq: Arc<AtomicU32>,
        idr_requested: Arc<AtomicBool>,
        adaptation: Arc<HostAdaptationShared>,
        session_start: Instant,
        warp_ctx: Option<HostWarpContext>,
        drm_device: std::path::PathBuf,
        owns_mailbox: bool,
    ) -> anyhow::Result<Self> {
        Self::spawn_full_with_trace(
            encoder,
            mailbox,
            conn,
            latest_input_seq,
            idr_requested,
            adaptation,
            session_start,
            warp_ctx,
            drm_device,
            owns_mailbox,
            None,
        )
    }

    /// Spawn the full pipeline with optional per-frame CSV tracing and periodic stats logging.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_full_with_trace(
        mut encoder: Box<dyn VideoEncoder>,
        mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
        conn: quinn::Connection,
        latest_input_seq: Arc<AtomicU32>,
        idr_requested: Arc<AtomicBool>,
        adaptation: Arc<HostAdaptationShared>,
        session_start: Instant,
        warp_ctx: Option<HostWarpContext>,
        drm_device: std::path::PathBuf,
        owns_mailbox: bool,
        trace_cfg: Option<HostTraceConfig>,
    ) -> anyhow::Result<Self> {
        // A restarted pipeline may attach to a mailbox left in shutdown state.
        mailbox.resume();
        let mb_worker = mailbox.clone();
        let max_payload = effective_max_video_payload(&conn).unwrap_or(1140);
        let trace_writer = trace_cfg.as_ref().map(|t| t.writer.clone());
        let stats_interval = trace_cfg
            .as_ref()
            .map(|t| t.stats_interval)
            .unwrap_or(Duration::ZERO);
        let pacer = if adaptation.enable_pacing {
            let rate_adapt = adaptation.clone();
            Some(HostPacketPacer::spawn_with_trace(
                conn.clone(),
                Arc::new(move || rate_adapt.total_pacing_kbps.load(Ordering::Relaxed)),
                session_start,
                trace_writer.clone(),
            )?)
        } else {
            None
        };

        let thread = thread::Builder::new()
            .name("cellwarp-video-enc".to_string())
            .spawn(move || {
                let mut direct_stats = VideoPipelineStats::default();
                let mut last_capture_time: Option<Instant> = None;
                let mut last_stats_log = Instant::now();
                let mut stats_frames = 0u64;
                let mut applied_bitrate = encoder.config().bitrate_kbps;
                let mut applied_fps = encoder.config().fps;

                let mut vision_analyzer = warp_ctx.as_ref().and_then(|ctx| {
                    if ctx.warp_config.enabled {
                        match crate::vision::GpuVisionAnalyzer::new(&ctx.drm_device) {
                            Ok(v) => Some(v),
                            Err(e) => {
                                warn!("host GPU vision disabled: {e}");
                                None
                            }
                        }
                    } else {
                        None
                    }
                });
                let mut calibrator = CameraGainCalibrator::default();
                let mut warp_seq = 0u32;
                let mut mask_seq = 0u32;
                let mut last_telemetry_at = Instant::now();
                let mut last_hud_at = Instant::now();
                let mut last_was_locked = false;
                let mut last_active_tiles = 0u16;
                let mut hud_scratch = Vec::with_capacity(256);
                let mut ack_scratch: Vec<u32> = Vec::with_capacity(64);
                let mut last_latency_hint: Option<Instant> = None;
                // While an IDR is still travelling (RTT + its send time at the
                // current rate) another one can't help: requests in that window
                // come from the same loss, or from the IDR burst itself.
                let mut keyframe_in_flight_until: Option<Instant> = None;
                let mut suppressed_recoveries: u64 = 0;
                // Bits encoded beyond the media target (leaky bucket). Hardware
                // CQP can't shrink frames below what its QP ceiling yields, so on
                // a slow link the encoder can overshoot a low target by 50%; that
                // excess is a standing network queue (seen as 1-1.6 s on
                // `cellular-swing`). Skipping frames keeps the target binding.
                let mut rate_debt_bits: f64 = 0.0;
                let mut last_budget_at: Option<Instant> = None;
                let mut rate_skipped: u64 = 0;
                let mut last_skip_log = Instant::now();

                'enc_loop: loop {
                    let target_fps = adaptation.target_fps.load(Ordering::Relaxed).max(1);
                    let target_period = Duration::from_secs_f64(1.0 / f64::from(target_fps));
                    if let Some(prev_cap) = last_capture_time {
                        // Wake just ahead of the next target frame slot so we capture the
                        // freshest compositor buffer without starving or outrunning the pacer.
                        let wake_at = prev_cap + target_period.saturating_sub(Duration::from_micros(400));
                        if let Some(wait) = wake_at.checked_duration_since(Instant::now()) {
                            thread::sleep(wait);
                        }
                    }

                    let mut frame = match mb_worker.take_blocking() {
                        Some(f) => f,
                        None => break 'enc_loop,
                    };
                    if let Some(prev_cap) = last_capture_time {
                        // Discard stale/intermediate compositor frames (e.g. 120 Hz feeding a
                        // 60/40/30 fps encoder) until we reach the next aligned target slot.
                        let min_delta = target_period
                            .saturating_sub(Duration::from_millis(2))
                            .max(target_period.mul_f64(0.75));
                        while frame.capture_time.saturating_duration_since(prev_cap) < min_delta {
                            drop(frame);
                            frame = match mb_worker.take_blocking() {
                                Some(f) => f,
                                None => break 'enc_loop,
                            };
                        }
                    }
                    last_capture_time = Some(frame.capture_time);

                    let desired_fps = adaptation.target_fps.load(Ordering::Relaxed).max(1);
                    let desired_bitrate = adaptation.media_bitrate_kbps.load(Ordering::Relaxed);
                    let bitrate_delta = desired_bitrate.abs_diff(applied_bitrate);
                    let bitrate_hysteresis = (applied_bitrate / 20).max(100);
                    if desired_fps != applied_fps || bitrate_delta >= bitrate_hysteresis {
                        if let Err(e) = encoder.set_target_rate(desired_bitrate, desired_fps) {
                            warn!("failed applying dynamic encoder rate/fps: {e}");
                        } else {
                            applied_bitrate = desired_bitrate;
                            applied_fps = desired_fps;
                        }
                    }

                    let now = Instant::now();
                    let frame_budget_bits = f64::from(desired_bitrate.max(100)) * 1000.0 / f64::from(desired_fps);
                    if let Some(prev) = last_budget_at {
                        let credit = f64::from(desired_bitrate.max(100)) * 1000.0 * now.duration_since(prev).as_secs_f64();
                        // Bank at most one frame of unused budget.
                        rate_debt_bits = (rate_debt_bits - credit).max(-frame_budget_bits);
                    }
                    last_budget_at = Some(now);
                    // Only a hard IDR need bypasses the budget: a recovery request
                    // can wait one frame slot, but under steady loss one is nearly
                    // always pending and exempting it disables the budget entirely.
                    let refresh_pending = idr_requested.load(Ordering::Acquire);
                    let geometry_change = frame.width != u32::from(encoder.config().width)
                        || frame.height != u32::from(encoder.config().height);
                    let skip_threshold = (frame_budget_bits * 1.5)
                        .max(f64::from(desired_bitrate.max(100)) * 1000.0 * 0.120);
                    if !refresh_pending && !geometry_change && rate_debt_bits > skip_threshold {
                        rate_skipped += 1;
                        drop(frame);
                        continue 'enc_loop;
                    }
                    if rate_skipped > 0 && last_skip_log.elapsed() >= Duration::from_secs(2) {
                        info!(
                            skipped = rate_skipped,
                            media_kbps = desired_bitrate,
                            fps = desired_fps,
                            "skipped frames to hold the encoder to the link rate"
                        );
                        rate_skipped = 0;
                        last_skip_log = Instant::now();
                    }

                    // Phase 5: a virtual-output resize changes the frame geometry.
                    // Rebuild the hardware encoder for the new resolution so VPP
                    // surfaces, recon buffers, and coded buffers are reallocated; the
                    // fresh encoder emits a new VPS/SPS/PPS and an IDR on its first
                    // frame, which is exactly what hardware decoders need to switch.
                    if frame.width != u32::from(encoder.config().width)
                        || frame.height != u32::from(encoder.config().height)
                    {
                        let mut resized_cfg = *encoder.config();
                        resized_cfg.width = frame.width.min(u32::from(u16::MAX)) as u16;
                        resized_cfg.height = frame.height.min(u32::from(u16::MAX)) as u16;
                        resized_cfg.fps = applied_fps;
                        resized_cfg.bitrate_kbps = applied_bitrate;
                        match crate::encode::create_best_encoder(&drm_device, resized_cfg) {
                            Ok(new_encoder) => {
                                info!(
                                    old_width = encoder.config().width,
                                    old_height = encoder.config().height,
                                    new_width = resized_cfg.width,
                                    new_height = resized_cfg.height,
                                    "rebuilt hardware encoder for virtual output resize"
                                );
                                encoder = new_encoder;
                                applied_fps = resized_cfg.fps;
                                applied_bitrate = resized_cfg.bitrate_kbps;

                            }
                            Err(e) => {
                                warn!("failed to rebuild encoder for resize: {e}");
                            }
                        }
                    }

                    let ack_input_seq = latest_input_seq.load(Ordering::Acquire);
                    let host_encode_ts_us = session_start.elapsed().as_micros() as u32;
                    let frame_capture_time = frame.capture_time;
                    let mailbox_wait_us = frame_capture_time.elapsed().as_micros() as u64;
                    let render_us = frame.render_duration.as_micros() as u64;
                    let capture_ts_us = frame.capture_mono_us;
                    let qdelay_us = adaptation.last_qdelay_us.load(Ordering::Relaxed);
                    let loss_permille = adaptation.last_loss_permille.load(Ordering::Relaxed);
                    // Feed client ACKs and the ACK round-trip estimate to the
                    // encoder's reference manager before choosing this frame's refs.
                    adaptation.drain_clean_acks(&mut ack_scratch);
                    for &fid in &ack_scratch {
                        encoder.on_frame_acked(fid);
                    }
                    if last_latency_hint.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                        last_latency_hint = Some(Instant::now());
                        let rtt_s = conn.rtt().as_secs_f64();
                        // RTT plus ~3 frames of client decode + feedback cadence.
                        let frames = (rtt_s * f64::from(desired_fps)).ceil() as u32 + 3;
                        encoder.set_ack_latency_frames(frames);
                    }
                    let refresh = if idr_requested.swap(false, Ordering::AcqRel) {
                        adaptation.recovery_requested.store(false, Ordering::Release);
                        RefreshRequest::Idr
                    } else if adaptation.recovery_requested.swap(false, Ordering::AcqRel) {
                        if !encoder.can_recover_cheaply()
                            && keyframe_in_flight_until.is_some_and(|t| Instant::now() < t)
                        {
                            suppressed_recoveries += 1;
                            RefreshRequest::None
                        } else {
                            RefreshRequest::Recover
                        }
                    } else {
                        RefreshRequest::None
                    };
                    // Reserve the id without consuming it, so a failed encode does
                    // not open a gap the client would treat as loss.
                    let frame_id = adaptation.next_frame_id.load(Ordering::Relaxed);

                    let enc_res = encoder.encode_dmabuf(
                        &frame,
                        FrameParams {
                            frame_id,
                            ack_input_seq,
                            host_encode_ts_us,
                            refresh,
                        },
                    );

                    let mut keep_running = true;
                    match enc_res {
                        Ok(encoded) => {
                            adaptation
                                .next_frame_id
                                .store(frame_id.wrapping_add(1), Ordering::Relaxed);
                            if encoded.recovery {
                                adaptation.recovery_frames.fetch_add(1, Ordering::Relaxed);
                                info!(frame_id, bytes = encoded.data.len(), "sent ACK-anchored recovery frame");
                            } else if encoded.is_idr && refresh == RefreshRequest::Recover {
                                info!(
                                    frame_id,
                                    bytes = encoded.data.len(),
                                    suppressed_since_last = suppressed_recoveries,
                                    "recovery requested but no confirmed anchor; sent IDR"
                                );
                                suppressed_recoveries = 0;
                            }
                            rate_debt_bits += encoded.data.len() as f64 * 8.0;
                            if encoded.is_idr {
                                keyframe_in_flight_until = Some(
                                    Instant::now()
                                        + keyframe_flight_time(
                                            encoded.data.len(),
                                            encoder.config().bitrate_kbps,
                                            conn.rtt(),
                                        ),
                                );
                            }
                            stats_frames += 1;
                            if let Some(ref pacer) = pacer {
                                let mut slice_payload_cap = max_payload;
                                let initial_k = encoded
                                    .data
                                    .len()
                                    .div_ceil(max_payload.saturating_sub(2).max(128))
                                    .max(1);
                                let mut parity =
                                    adaptation.compute_parity_for_frame(initial_k, encoded.is_idr);
                                if !encoded.is_idr && parity > 0 {
                                    if loss_permille >= 12
                                        && initial_k < 9
                                        && encoded.data.len() >= 1_050
                                    {
                                        // Under >=1.2% cellular loss, split small-to-medium P-frames (>=1.05 KB) into 9 sub-MTU
                                        // slices so Cauchy RS adds 2 parity slices (9+2 = 22.2% <= 25% budget),
                                        // masking double-packet losses per frame (~7x fewer drops at 2%, ~3.2x at 5%).
                                        slice_payload_cap = encoded
                                            .data
                                            .len()
                                            .div_ceil(9)
                                            .clamp(128, max_payload.saturating_sub(2).max(128));
                                        let eff_k =
                                            encoded.data.len().div_ceil(slice_payload_cap).max(1);
                                        parity = adaptation.compute_parity_for_frame(eff_k, false);
                                    } else if initial_k < 5 && encoded.data.len() >= 1_200 {
                                        // Low-loss cellular (<1.2%): 4-5 slices with single parity (20-25% overhead).
                                        let target_k = if encoded.data.len() >= 2_400 { 5 } else { 4 };
                                        slice_payload_cap = encoded
                                            .data
                                            .len()
                                            .div_ceil(target_k)
                                            .clamp(320, max_payload.saturating_sub(2).max(320));
                                        let eff_k =
                                            encoded.data.len().div_ceil(slice_payload_cap).max(1);
                                        parity = adaptation.compute_parity_for_frame(eff_k, false);
                                    }
                                }
                                match build_paced_frame_job(
                                    &encoded,
                                    frame_capture_time,
                                    slice_payload_cap,
                                    parity,
                                    desired_fps,
                                ) {
                                    Ok(job) => {
                                        let wait_for_idr = encoded.is_idr
                                            && (loss_permille > 0 || qdelay_us >= 8_000);
                                        let job = job
                                            .with_attribution(
                                                capture_ts_us,
                                                render_us,
                                                mailbox_wait_us,
                                                Instant::now(),
                                                desired_bitrate,
                                                qdelay_us,
                                            )
                                            .with_loss_permille(loss_permille);
                                        pacer.submit(job);
                                        if wait_for_idr {
                                            pacer.wait_idle();
                                        }
                                    }
                                    Err(e) => {
                                        warn!("failed preparing paced FEC frame: {e}");
                                    }
                                }
                            } else {
                                let send_start = Instant::now();
                                let first_tx_mono = cellwarp_telemetry::monotonic_us();
                                let send_res = slice_and_send_frame(&conn, &encoded, max_payload);
                                let send_span_us = send_start.elapsed().as_micros() as u64;
                                let capture_to_socket = if capture_ts_us > 0 {
                                    first_tx_mono.saturating_sub(capture_ts_us)
                                } else {
                                    frame_capture_time.elapsed().as_micros() as u64
                                };

                                match send_res {
                                    Ok(slices) => {
                                        let enc_us = encoded.encode_duration.as_micros() as u64;
                                        let total_c2s = enc_us.max(capture_to_socket);
                                        let wire_bytes = encoded.data.len()
                                            + usize::from(slices) * DownlinkVideoSliceHeader::SIZE;
                                        direct_stats.frames_encoded += 1;
                                        direct_stats.slices_sent += u64::from(slices);
                                        if encoded.is_idr {
                                            direct_stats.idr_frames += 1;
                                        }
                                        if encoded.intra_refresh {
                                            direct_stats.intra_refresh_frames += 1;
                                        }
                                        direct_stats.total_encoded_bytes += encoded.data.len() as u64;
                                        direct_stats.total_encode_us += enc_us;
                                        direct_stats.total_capture_to_socket_us += total_c2s;
                                        direct_stats.max_capture_to_socket_us =
                                            direct_stats.max_capture_to_socket_us.max(total_c2s);

                                        if let Some(ref writer) = trace_writer {
                                            writer.try_push(HostFrameTrace {
                                                frame_id: encoded.frame_id,
                                                capture_ts_us,
                                                render_us,
                                                mailbox_wait_us,
                                                encode_us: enc_us,
                                                slices,
                                                fec_slices: 0,
                                                bytes: wire_bytes.min(u32::MAX as usize) as u32,
                                                idr: encoded.is_idr,
                                                rir: encoded.intra_refresh,
                                                pacer_queue_us: 0,
                                                send_span_us,
                                                c2s_us: total_c2s,
                                                target_bitrate_kbps: desired_bitrate,
                                                target_fps: desired_fps,
                                                qdelay_us,
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        debug!("stopping video encoder pipeline on datagram send: {e}");
                                        keep_running = false;
                                    }
                                }
                            }
                            if !stats_interval.is_zero() && last_stats_log.elapsed() >= stats_interval {
                                last_stats_log = Instant::now();
                                let tstats = trace_writer.as_ref().map(|w| w.stats());
                                info!(
                                    frames = stats_frames,
                                    target_kbps = desired_bitrate,
                                    target_fps = desired_fps,
                                    qdelay_us,
                                    render_us,
                                    mailbox_wait_us,
                                    encode_us = encoded.encode_duration.as_micros() as u64,
                                    trace_written = tstats.map(|s| s.written).unwrap_or(0),
                                    trace_dropped = tstats.map(|s| s.dropped).unwrap_or(0),
                                    "host pipeline periodic stats"
                                );
                            }
                        }
                        Err(e) => {
                            error!("hardware encode error: {e}");
                        }
                    }

                    if keep_running {
                        if let (Some(analyzer), Some(ctx)) = (&mut vision_analyzer, &warp_ctx) {
                            for (ts_ms, rx, ry) in ctx.stick_shared.drain_events() {
                                calibrator.record_input(ts_ms, rx, ry);
                            }
                            if let Ok(vis) =
                                analyzer.process_frame(&frame, ctx.crop_uv_min, ctx.crop_uv_max)
                            {
                                // Anchor flow delta to exact frame capture time rather than variable VAAPI encode end time.
                                let capture_ms = frame
                                    .capture_time
                                    .saturating_duration_since(session_start)
                                    .as_millis() as u64;
                                let cal =
                                    calibrator.record_optical_flow(capture_ms, &vis.grid_flows_uv);

                                if ctx.warp_config.hud_mask_enabled {
                                    let want_read = last_hud_at.elapsed() >= Duration::from_millis(500);
                                    if let Ok(Some(raw_mask)) = analyzer.update_hud_mask(
                                        cal.median_flow_uv,
                                        cal.is_panning,
                                        want_read,
                                    ) {
                                        last_hud_at = Instant::now();
                                        let gw = ctx.warp_config.hud_grid_w;
                                        let gh = ctx.warp_config.hud_grid_h;
                                        let dilated = dilate_binary_mask(
                                            usize::from(gw),
                                            usize::from(gh),
                                            &raw_mask,
                                            1,
                                        );
                                        if let Ok((payload, is_raw, active_tiles)) =
                                            encode_hud_mask(gw, gh, &dilated)
                                        {
                                            if active_tiles > 0 || last_active_tiles > 0 {
                                                last_active_tiles = active_tiles;
                                                mask_seq = mask_seq.wrapping_add(1);
                                                let mut flags = HUD_MASK_FLAG_ENABLED;
                                                if is_raw {
                                                    flags |= HUD_MASK_FLAG_RAW_BITPACK;
                                                }
                                                let hdr = DownlinkHudMaskHeader::new(
                                                    mask_seq,
                                                    gw,
                                                    gh,
                                                    payload.len() as u16,
                                                    active_tiles,
                                                    flags,
                                                );
                                                if hdr.encode_packet(&payload, &mut hud_scratch).is_ok()
                                                {
                                                    let _ = conn.send_datagram(Bytes::copy_from_slice(
                                                        &hud_scratch,
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                }

                                let is_locked = cal.confidence >= 0.35;
                                let lock_edge = is_locked != last_was_locked;
                                if lock_edge || last_telemetry_at.elapsed() >= Duration::from_millis(40)
                                {
                                    last_was_locked = is_locked;
                                    last_telemetry_at = Instant::now();
                                    warp_seq = warp_seq.wrapping_add(1);
                                    let mut wflags = 0u8;
                                    if is_locked {
                                        wflags |= WARP_FLAG_LOCKED;
                                    }
                                    if cal.is_panning {
                                        wflags |= WARP_FLAG_PANNING;
                                    }
                                    let fx_px = cal.median_flow_uv.0
                                        * f32::from(ctx.warp_config.nominal_width.max(1));
                                    let fy_px = cal.median_flow_uv.1
                                        * f32::from(ctx.warp_config.nominal_height.max(1));
                                    let wt = DownlinkWarpTelemetryDatagram::new(
                                        warp_seq,
                                        cal.gain_x_uv_per_s,
                                        cal.gain_y_uv_per_s,
                                        cal.est_lag_us,
                                        cal.confidence,
                                        fx_px,
                                        fy_px,
                                        wflags,
                                    );
                                    let _ = conn.send_datagram(Bytes::copy_from_slice(
                                        wt.as_wire_bytes(),
                                    ));
                                }
                            }
                        }
                    }

                    drop(frame);
                    if !keep_running {
                        break;
                    }
                }

                if let Some(pacer) = pacer {
                    let ps = pacer.stop();
                    VideoPipelineStats {
                        frames_encoded: ps.frames_sent,
                        slices_sent: ps.slices_sent,
                        fec_parity_slices_sent: ps.fec_parity_slices_sent,
                        idr_frames: ps.idr_frames,
                        intra_refresh_frames: ps.intra_refresh_frames,
                        preempted_frames: ps.preempted_frames,
                        total_encoded_bytes: ps.total_encoded_bytes,
                        total_encode_us: ps.total_encode_us,
                        total_capture_to_socket_us: ps.total_capture_to_socket_us,
                        max_capture_to_socket_us: ps.max_capture_to_socket_us,
                        total_pacing_span_us: ps.total_pacing_span_us,
                    }
                } else {
                    direct_stats
                }
            })?;

        Ok(Self {
            mailbox,
            thread: Some(thread),
            owns_mailbox,
        })
    }

    /// Stop the pipeline and return accumulated statistics.
    pub fn stop(mut self) -> VideoPipelineStats {
        self.mailbox.request_shutdown();
        if self.owns_mailbox {
            self.mailbox.close();
        }
        match self.thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => VideoPipelineStats::default(),
        }
    }
}

impl Drop for VideoPipelineHandle {
    fn drop(&mut self) {
        self.mailbox.request_shutdown();
        if self.owns_mailbox {
            self.mailbox.close();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Optional test helper generating frames from [`crate::encode::vaapi::GbmTestPatternSource`]
/// into `mailbox` at `fps` until `stop` becomes `true`.
#[cfg(target_os = "linux")]
pub fn spawn_test_pattern_producer(
    drm_device: std::path::PathBuf,
    width: u32,
    height: u32,
    fps: u16,
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<JoinHandle<()>> {
    let mut source = crate::encode::vaapi::GbmTestPatternSource::new(&drm_device, width, height)?;
    let frame_period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let handle = thread::Builder::new()
        .name("cellwarp-test-pattern".to_string())
        .spawn(move || {
            let mut next_tick = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                match source.next_frame() {
                    Ok(frame) => {
                        mailbox.publish(frame);
                    }
                    Err(e) => {
                        warn!("test pattern generator error: {e}");
                        break;
                    }
                }
                next_tick += frame_period;
                let now = Instant::now();
                if next_tick > now {
                    thread::sleep(next_tick - now);
                } else {
                    next_tick = now;
                }
            }
        })?;
    Ok(handle)
}

/// Interactive camera-panning + stationary-HUD GBM test producer driven live by right-stick input.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub fn spawn_interactive_pattern_producer(
    drm_device: std::path::PathBuf,
    width: u32,
    height: u32,
    nominal_width: u32,
    nominal_height: u32,
    fps: u16,
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    stick_shared: Arc<HostRightStickShared>,
    freeze_override: Option<Arc<AtomicBool>>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<JoinHandle<()>> {
    let mut source = crate::encode::vaapi::GbmInteractiveSceneSource::new(
        &drm_device,
        width,
        height,
        nominal_width,
        nominal_height,
        stick_shared,
        freeze_override,
    )?;
    let frame_period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let handle = thread::Builder::new()
        .name("cellwarp-interactive-scene".to_string())
        .spawn(move || {
            let mut next_tick = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                match source.next_frame() {
                    Ok(frame) => {
                        mailbox.publish(frame);
                    }
                    Err(e) => {
                        warn!("interactive scene generator error: {e}");
                        break;
                    }
                }
                next_tick += frame_period;
                let now = Instant::now();
                if next_tick > now {
                    thread::sleep(next_tick - now);
                } else {
                    next_tick = now;
                }
            }
        })?;
    Ok(handle)
}

#[cfg(test)]
mod keyframe_flight_tests {
    use super::keyframe_flight_time;
    use std::time::Duration;

    #[test]
    fn keyframe_flight_time_covers_send_time_and_rtt() {
        // 18 KB at 1 Mbps = 144 ms + 80 ms RTT + 50 ms margin.
        assert_eq!(keyframe_flight_time(18_000, 1_000, Duration::from_millis(80)).as_millis(), 274);
        // Fast link: floor of 150 ms.
        assert_eq!(keyframe_flight_time(20_000, 50_000, Duration::from_millis(10)).as_millis(), 150);
        // Huge IDR on a crawl: capped.
        assert_eq!(keyframe_flight_time(200_000, 300, Duration::from_millis(200)).as_millis(), 1500);
    }
}
