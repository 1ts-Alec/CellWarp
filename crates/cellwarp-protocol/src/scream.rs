//! Ericsson SCReAM-inspired One-Way Delay (OWD) gradient congestion controller
//! and hysteresis-guarded dynamic framerate stepping (`60 -> 40 -> 30 fps`).

use core::num::Wrapping;
use std::collections::VecDeque;

use crate::wire::{UplinkNetworkFeedbackDatagram, FEEDBACK_NET_FLAG_FEC_ACTIVE};

const OWD_BUCKET_MS: u64 = 1_000;
const OWD_BASE_HISTORY_BUCKETS: usize = 10;
const TREND_WINDOW_SEC: f64 = 0.45;
const TREND_SAMPLE_STEP_SEC: f64 = 0.012;
const TREND_MAX_SAMPLES: usize = 48;

/// Path-change rebase: this many most recent 1 s buckets must agree...
const PATH_CHANGE_BUCKETS: usize = 3;
/// ...within this spread of their per-second minima (a flat floor)...
const PATH_CHANGE_MAX_SPREAD_US: i64 = 6_000;
/// ...while sitting at least this far above the older baseline...
const PATH_CHANGE_MIN_STEP_US: i64 = 20_000;
/// ...with a flat queue-delay trend and little loss.
const PATH_CHANGE_MAX_TREND_US_PER_S: i32 = 5_000;
const PATH_CHANGE_MAX_LOSS_PERMILLE: u16 = 10;

/// Unwrapped client-side OWD & slice-loss tracker feeding SCReAM feedback.
#[derive(Debug)]
pub struct OwdDelayTracker {
    initialized: bool,
    last_tx_us: u32,
    last_rx_us: u32,
    elapsed_tx_us: i64,
    elapsed_rx_us: i64,

    bucket_start_ms: u64,
    bucket_mins: VecDeque<i64>,
    current_bucket_min: i64,
    current_bucket_min2: i64,
    current_bucket_samples: u32,

    qdelay_ewma_us: f64,
    trend_samples: VecDeque<(f64, f64)>, // (t_sec, qdelay_us)
    qdelay_trend_us_per_s: i32,

    highest_frame_id: Option<u32>,
    highest_frame_expected_slices: u16,
    recent_frames: VecDeque<FrameSliceWindow>,
    window_bytes: VecDeque<(u64, usize)>,
    fec_recovered_since_report: u16,
    next_ack_seq: u32,
    path_rebases: u32,
}

#[derive(Debug)]
struct FrameSliceWindow {
    frame_id: u32,
    expected_data: u16,
    seen_data: Vec<bool>,
}

impl Default for OwdDelayTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl OwdDelayTracker {
    pub fn new() -> Self {
        Self {
            initialized: false,
            last_tx_us: 0,
            last_rx_us: 0,
            elapsed_tx_us: 0,
            elapsed_rx_us: 0,
            bucket_start_ms: 0,
            bucket_mins: VecDeque::with_capacity(OWD_BASE_HISTORY_BUCKETS),
            current_bucket_min: i64::MAX,
            current_bucket_min2: i64::MAX,
            current_bucket_samples: 0,
            qdelay_ewma_us: 0.0,
            trend_samples: VecDeque::with_capacity(TREND_MAX_SAMPLES),
            qdelay_trend_us_per_s: 0,
            highest_frame_id: None,
            highest_frame_expected_slices: 0,
            recent_frames: VecDeque::with_capacity(64),
            window_bytes: VecDeque::with_capacity(128),
            fec_recovered_since_report: 0,
            next_ack_seq: 1,
            path_rebases: 0,
        }
    }

    /// Times the baseline was re-anchored after a detected path change.
    pub fn path_rebases(&self) -> u32 {
        self.path_rebases
    }

    /// Detect a *propagation* delay step (cell/core handover, route change) and
    /// re-anchor the baseline instead of reading it as a queue for the whole
    /// 10 s history window.
    ///
    /// A real queue behind a sender that keeps backing off either drains (the
    /// per-second minimum falls back) or keeps growing (positive trend) and
    /// eventually tail-drops (loss). A path change instead shows a *flat*
    /// elevated per-second minimum while the sender is throttled. Only that
    /// signature rebases, so a queue the sender cannot drain still registers.
    fn maybe_rebase_after_path_change(&mut self) {
        let n = self.bucket_mins.len();
        if n < PATH_CHANGE_BUCKETS + 2 {
            return;
        }
        let recent = self.bucket_mins.iter().skip(n - PATH_CHANGE_BUCKETS);
        let (rmin, rmax) = recent.fold((i64::MAX, i64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        let older_min = self
            .bucket_mins
            .iter()
            .take(n - PATH_CHANGE_BUCKETS)
            .copied()
            .min()
            .unwrap_or(rmin);
        if rmax - rmin <= PATH_CHANGE_MAX_SPREAD_US
            && rmin - older_min >= PATH_CHANGE_MIN_STEP_US
            && self.qdelay_trend_us_per_s.abs() < PATH_CHANGE_MAX_TREND_US_PER_S
            && self.slice_loss_permille() <= PATH_CHANGE_MAX_LOSS_PERMILLE
        {
            let keep = PATH_CHANGE_BUCKETS;
            while self.bucket_mins.len() > keep {
                self.bucket_mins.pop_front();
            }
            self.path_rebases = self.path_rebases.saturating_add(1);
        }
    }

    fn update_bucket_mins(&mut self, rel_owd: i64) {
        if rel_owd <= self.current_bucket_min {
            self.current_bucket_min2 = self.current_bucket_min;
            self.current_bucket_min = rel_owd;
        } else if rel_owd < self.current_bucket_min2 {
            self.current_bucket_min2 = rel_owd;
        }
        self.current_bucket_samples = self.current_bucket_samples.saturating_add(1);
    }

    fn effective_bucket_min(&self) -> Option<i64> {
        // Require at least two samples (2nd lowest value) once populated so a
        // single out-of-order early packet cannot poison the 10-second baseline.
        if self.current_bucket_samples >= 2 && self.current_bucket_min2 != i64::MAX {
            Some(self.current_bucket_min2)
        } else if self.current_bucket_min != i64::MAX {
            Some(self.current_bucket_min)
        } else {
            None
        }
    }

    /// Record arrival of a single video slice datagram using host wire-departure timestamp `host_tx_ts_us`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_slice_arrival(
        &mut self,
        frame_id: u32,
        slice_idx: u16,
        total_data_slices: u16,
        is_parity: bool,
        host_tx_ts_us: u32,
        client_recv_ts_us: u32,
        now_ms: u64,
        wire_bytes: usize,
    ) {
        if !self.initialized {
            self.initialized = true;
            self.last_tx_us = host_tx_ts_us;
            self.last_rx_us = client_recv_ts_us;
            self.bucket_start_ms = now_ms;
            self.current_bucket_min = i64::MAX;
            self.current_bucket_min2 = i64::MAX;
            self.current_bucket_samples = 0;
        } else {
            let d_tx = (Wrapping(host_tx_ts_us) - Wrapping(self.last_tx_us)).0 as i32 as i64;
            let d_rx = (Wrapping(client_recv_ts_us) - Wrapping(self.last_rx_us)).0 as i32 as i64;
            // Ignore pathological negative steps (extreme reordering > ~30 min or wrap jumps).
            if d_tx.abs() < 60_000_000 {
                self.elapsed_tx_us += d_tx;
                self.last_tx_us = host_tx_ts_us;
            }
            if (0..60_000_000).contains(&d_rx) {
                self.elapsed_rx_us += d_rx;
                self.last_rx_us = client_recv_ts_us;
            }
        }

        let rel_owd = self.elapsed_rx_us - self.elapsed_tx_us;
        if now_ms.saturating_sub(self.bucket_start_ms) >= OWD_BUCKET_MS {
            if let Some(bucket_floor) = self.effective_bucket_min() {
                if self.bucket_mins.len() >= OWD_BASE_HISTORY_BUCKETS {
                    self.bucket_mins.pop_front();
                }
                self.bucket_mins.push_back(bucket_floor);
                self.maybe_rebase_after_path_change();
            }
            self.bucket_start_ms = now_ms;
            self.current_bucket_min = rel_owd;
            self.current_bucket_min2 = i64::MAX;
            self.current_bucket_samples = 1;
        } else {
            self.update_bucket_mins(rel_owd);
        }

        let base_owd = self
            .bucket_mins
            .iter()
            .copied()
            .chain(self.effective_bucket_min())
            .min()
            .unwrap_or(rel_owd);

        let raw_qdelay = (rel_owd - base_owd).max(0) as f64;
        self.qdelay_ewma_us = if self.trend_samples.is_empty() {
            raw_qdelay
        } else {
            self.qdelay_ewma_us * 0.82 + raw_qdelay * 0.18
        };

        let t_sec = (now_ms as f64) / 1000.0;
        if let Some(last) = self.trend_samples.back_mut() {
            if t_sec - last.0 < TREND_SAMPLE_STEP_SEC {
                last.1 = self.qdelay_ewma_us;
            } else {
                self.trend_samples.push_back((t_sec, self.qdelay_ewma_us));
            }
        } else {
            self.trend_samples.push_back((t_sec, self.qdelay_ewma_us));
        }
        while self.trend_samples.len() > 4
            && self.trend_samples.front().is_some_and(|&(front_t, _)| {
                t_sec - front_t > TREND_WINDOW_SEC || self.trend_samples.len() > TREND_MAX_SAMPLES
            })
        {
            self.trend_samples.pop_front();
        }
        self.recompute_trend();

        self.window_bytes.push_back((now_ms, wire_bytes));
        while let Some(&(ts, _)) = self.window_bytes.front() {
            if now_ms.saturating_sub(ts) > 250 {
                self.window_bytes.pop_front();
            } else {
                break;
            }
        }

        self.highest_frame_id = Some(match self.highest_frame_id {
            Some(prev) if crate::input::seq_is_newer(frame_id, prev) => {
                self.highest_frame_expected_slices = total_data_slices;
                frame_id
            }
            Some(prev) => prev,
            None => {
                self.highest_frame_expected_slices = total_data_slices;
                frame_id
            }
        });

        if !is_parity && total_data_slices > 0 && usize::from(slice_idx) < usize::from(total_data_slices) {
            if let Some(win) = self.recent_frames.iter_mut().find(|w| w.frame_id == frame_id) {
                if usize::from(slice_idx) < win.seen_data.len() {
                    win.seen_data[usize::from(slice_idx)] = true;
                }
            } else {
                if self.recent_frames.len() >= 64 {
                    self.recent_frames.pop_front();
                }
                let mut seen_data = vec![false; usize::from(total_data_slices)];
                seen_data[usize::from(slice_idx)] = true;
                self.recent_frames.push_back(FrameSliceWindow {
                    frame_id,
                    expected_data: total_data_slices,
                    seen_data,
                });
            }
        }
    }

    pub fn record_fec_recovered(&mut self, recovered_slices: u16) {
        self.fec_recovered_since_report =
            self.fec_recovered_since_report.saturating_add(recovered_slices);
    }

    fn recompute_trend(&mut self) {
        if self.trend_samples.len() < 4 {
            self.qdelay_trend_us_per_s = 0;
            return;
        }
        let n = self.trend_samples.len() as f64;
        let mean_t = self.trend_samples.iter().map(|s| s.0).sum::<f64>() / n;
        let mean_q = self.trend_samples.iter().map(|s| s.1).sum::<f64>() / n;
        let mut num = 0.0;
        let mut den = 0.0;
        for &(t, q) in &self.trend_samples {
            let dt = t - mean_t;
            num += dt * (q - mean_q);
            den += dt * dt;
        }
        if den <= 1e-6 {
            self.qdelay_trend_us_per_s = 0;
        } else {
            let slope = (num / den).clamp(-2_000_000.0, 2_000_000.0);
            self.qdelay_trend_us_per_s = slope as i32;
        }
    }

    /// Estimate slice loss rate (permille `0..=1000`) over completed older frames
    /// (excludes only the currently arriving highest `frame_id`).
    pub fn slice_loss_permille(&self) -> u16 {
        let Some(hi) = self.highest_frame_id else {
            return 0;
        };
        let mut expected = 0u64;
        let mut received = 0u64;
        for w in &self.recent_frames {
            if w.frame_id == hi {
                continue;
            }
            expected += u64::from(w.expected_data);
            received += w.seen_data.iter().filter(|&&b| b).count() as u64;
        }
        if expected == 0 {
            return 0;
        }
        let lost = expected.saturating_sub(received);
        ((lost * 1000) / expected).min(1000) as u16
    }

    pub fn rx_bitrate_kbps(&self) -> u32 {
        if self.window_bytes.len() < 2 {
            return 0;
        }
        let first_ts = self.window_bytes.front().map(|e| e.0).unwrap_or(0);
        let last_ts = self.window_bytes.back().map(|e| e.0).unwrap_or(0);
        let span_ms = last_ts.saturating_sub(first_ts).max(20);
        let bytes: u64 = self.window_bytes.iter().map(|e| e.1 as u64).sum();
        ((bytes * 8) / span_ms).min(u64::from(u32::MAX)) as u32
    }

    pub fn current_qdelay_us(&self) -> u32 {
        self.qdelay_ewma_us.max(0.0) as u32
    }

    pub fn qdelay_trend_us_per_s(&self) -> i32 {
        self.qdelay_trend_us_per_s
    }

    /// Build a 28-byte [`UplinkNetworkFeedbackDatagram`] resetting delta FEC counters.
    pub fn build_network_feedback(&mut self, fec_active: bool) -> UplinkNetworkFeedbackDatagram {
        let flags = if fec_active {
            FEEDBACK_NET_FLAG_FEC_ACTIVE
        } else {
            0
        };
        let fec_rec = self.fec_recovered_since_report;
        self.fec_recovered_since_report = 0;
        let ack_seq = self.next_ack_seq;
        self.next_ack_seq = self.next_ack_seq.wrapping_add(1);

        UplinkNetworkFeedbackDatagram::new(
            ack_seq,
            self.highest_frame_id.unwrap_or(0),
            self.current_qdelay_us(),
            self.qdelay_trend_us_per_s,
            self.rx_bitrate_kbps(),
            self.slice_loss_permille(),
            fec_rec,
            flags,
        )
    }
}

/// Configuration thresholds for [`ScreamCongestionController`] and dynamic FPS stepping.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ScreamConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub initial_fps: u16,
    /// Standing queuing delay target in microseconds before early throttle (default `25_000` us).
    pub qdelay_target_us: u32,
    /// Delay trend threshold (+us/s) triggering proactive slowdown (default `+15_000` us/s).
    pub trend_thresh_us_per_s: i32,
    /// Bitrate thresholds for dynamic `60 -> 40 -> 30` FPS stepping with hysteresis.
    pub fps_step_down_40_kbps: u32,
    pub fps_step_down_30_kbps: u32,
    pub fps_step_up_40_kbps: u32,
    pub fps_step_up_60_kbps: u32,
    /// Above-60 fps (the client's requested rate, e.g. 90/120) is only kept
    /// above this total rate; below it the stream steps down to 60.
    pub fps_step_down_60_kbps: u32,
    /// Step back up from 60 to the requested high rate at/above this rate.
    pub fps_step_up_high_kbps: u32,
    pub step_down_hold_ms: u64,
    pub step_up_hold_ms: u64,
    pub enable_dynamic_fps: bool,
}

impl Default for ScreamConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 900,
            max_bitrate_kbps: 10_000,
            initial_bitrate_kbps: 2_500,
            initial_fps: 60,
            qdelay_target_us: 25_000,
            trend_thresh_us_per_s: 15_000,
            fps_step_down_40_kbps: 1_800,
            fps_step_down_30_kbps: 1_200,
            fps_step_up_40_kbps: 1_550,
            fps_step_up_60_kbps: 2_200,
            fps_step_down_60_kbps: 4_000,
            fps_step_up_high_kbps: 5_000,
            step_down_hold_ms: 1_500,
            step_up_hold_ms: 4_000,
            enable_dynamic_fps: true,
        }
    }
}

/// Actionable host rate, framerate, and audio adaptation computed by SCReAM.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ScreamDecision {
    /// Total wire budget (video media + FEC parity) for packet pacer & CBR cap.
    pub total_pacing_kbps: u32,
    /// Bitrate assigned strictly to the video encoder (`total_pacing_kbps / (1 + fec_ratio)`).
    pub media_bitrate_kbps: u32,
    /// Active quantized framerate (`60`, `40`, or `30` when dynamic stepping is enabled).
    pub target_fps: u16,
    /// Recommended Opus stereo bitrate (`32..=64` kbps).
    pub audio_bitrate_kbps: u16,
    /// Latest client slice loss permille passed to adaptive FEC.
    pub loss_permille: u16,
}

/// Host-side SCReAM congestion controller and 120 Hz divisor FPS state machine.
#[derive(Debug)]
pub struct ScreamCongestionController {
    config: ScreamConfig,
    target_total_kbps: f64,
    current_fps: u16,
    pending_fps: Option<u16>,
    pending_since_ms: u64,
    last_feedback_ms: Option<u64>,
    last_throttle_ms: Option<u64>,
    last_loss_permille: u16,
    /// ~1 s time-constant EWMA of the reported queue delay, used for fps
    /// step-*up* decisions so link jitter does not keep resetting the hold.
    qdelay_slow_us: f64,
    /// Path RTT hint from the transport (QUIC smoothed RTT).
    rtt_ms: u64,
    /// Queue delay when the last reduction was applied.
    qdelay_at_throttle_us: f64,
    /// Link capacity measured by the client (its receive rate) while a queue
    /// was standing, and when. Under a queue the receive rate *is* the
    /// bottleneck rate.
    capacity_kbps: f64,
    capacity_at_ms: Option<u64>,
    /// Effective bitrate floor: `min_bitrate_kbps`, lowered toward a fresh
    /// capacity measurement when the link is slower than that floor.
    floor_kbps: u32,
}

/// How long a capacity measurement may lower the bitrate floor.
const CAPACITY_HINT_TTL_MS: u64 = 10_000;
/// Absolute lowest rate when the link can't carry `min_bitrate_kbps`.
const DRAIN_FLOOR_KBPS: u32 = 200;
/// Queue delay beyond which the backlog is mostly stale burst that only
/// drains at (capacity - send rate): send far below capacity until it clears.
/// Trading ~1.5 s of low frame rate for 4-5 s of one-second input lag.
const DEEP_QUEUE_US: f64 = 400_000.0;

/// Time constant of [`ScreamCongestionController::qdelay_slow_us`].
const QDELAY_SLOW_TAU_S: f64 = 1.0;

impl ScreamCongestionController {
    pub fn new(mut config: ScreamConfig) -> Self {
        config.min_bitrate_kbps = config.min_bitrate_kbps.max(300);
        config.max_bitrate_kbps = config.max_bitrate_kbps.max(config.min_bitrate_kbps);
        let init_kbps = config
            .initial_bitrate_kbps
            .clamp(config.min_bitrate_kbps, config.max_bitrate_kbps);
        let init_fps = if config.enable_dynamic_fps {
            quantize_fps(config.initial_fps)
        } else {
            config.initial_fps.max(1)
        };
        Self {
            config,
            target_total_kbps: f64::from(init_kbps),
            current_fps: init_fps,
            pending_fps: None,
            pending_since_ms: 0,
            last_feedback_ms: None,
            last_throttle_ms: None,
            last_loss_permille: 0,
            qdelay_slow_us: 0.0,
            rtt_ms: 100,
            qdelay_at_throttle_us: 0.0,
            capacity_kbps: 0.0,
            capacity_at_ms: None,
            floor_kbps: config.min_bitrate_kbps,
        }
    }

    /// Bitrate floor right now (see `floor_kbps`).
    pub fn floor_kbps(&self) -> u32 {
        self.floor_kbps
    }

    /// While a queue stands, the floor sits at 70% of the measured link so the
    /// backlog drains (35% when it is deep); afterwards at 85% (never above
    /// `min_bitrate_kbps`).
    fn update_floor(&mut self, now_ms: u64, queue_standing: bool, deep_queue: bool) {
        let min = self.config.min_bitrate_kbps;
        self.floor_kbps = match self.capacity_at_ms {
            Some(t) if now_ms.saturating_sub(t) < CAPACITY_HINT_TTL_MS && self.capacity_kbps > 0.0 => {
                let share = if deep_queue {
                    0.35
                } else if queue_standing {
                    0.70
                } else {
                    0.85
                };
                ((self.capacity_kbps * share) as u32).clamp(DRAIN_FLOOR_KBPS.min(min), min)
            }
            _ => min,
        };
    }

    /// Feed the transport's smoothed RTT. Rate reductions are applied at most
    /// once per RTT (clamped to 100-400 ms) unless queue delay keeps rising: a queue cannot
    /// drain faster than one round trip, so reacting to every 25 ms feedback
    /// compounds several cuts for one congestion event (seen as 7 → 1.7 Mbps
    /// oscillation at 200 ms RTT on `cellular-rtt-step`).
    /// Apply a client's mid-stream re-offer: `fps` becomes the top of the
    /// frame-rate ladder (and the current rate), and an offered bitrate
    /// becomes the new target the controller adapts from.
    pub fn reconfigure(&mut self, fps: u16, bitrate_kbps: Option<u32>) {
        let fps = fps.clamp(1, 240);
        self.config.initial_fps = fps;
        self.current_fps = if self.config.enable_dynamic_fps { quantize_fps(fps) } else { fps };
        self.pending_fps = None;
        if let Some(kbps) = bitrate_kbps {
            self.config.initial_bitrate_kbps = kbps;
            self.target_total_kbps = f64::from(kbps.clamp(self.floor_kbps, self.config.max_bitrate_kbps));
        }
    }

    pub fn set_rtt_ms(&mut self, rtt_ms: u64) {
        self.rtt_ms = rtt_ms.clamp(1, 2_000);
    }

    pub fn current_decision(&self, fec_overhead_ratio: f32) -> ScreamDecision {
        let total = (self.target_total_kbps.round() as u32).clamp(self.floor_kbps, self.config.max_bitrate_kbps);
        let media = compute_media_bitrate(total, self.floor_kbps, fec_overhead_ratio);
        // Audio is a few percent of the link at these rates and is what
        // listeners notice first, so it steps up early: 96 kbps stereo CELT
        // is near-transparent for game audio, 32 kbps audibly smeared.
        let audio = if total < 600 {
            32
        } else if total < 1_200 {
            48
        } else if total < 2_000 {
            64
        } else {
            96
        };
        ScreamDecision {
            total_pacing_kbps: total,
            media_bitrate_kbps: media,
            target_fps: self.current_fps,
            audio_bitrate_kbps: audio,
            loss_permille: self.last_loss_permille,
        }
    }

    /// Update rate and dynamic FPS state from an incoming client [`UplinkNetworkFeedbackDatagram`].
    pub fn on_feedback(
        &mut self,
        fb: &UplinkNetworkFeedbackDatagram,
        fec_overhead_ratio: f32,
        now_ms: u64,
    ) -> ScreamDecision {
        let dt_s = self
            .last_feedback_ms
            .map(|prev| (now_ms.saturating_sub(prev) as f64 / 1000.0).clamp(0.005, 0.25))
            .unwrap_or(0.02);
        self.last_feedback_ms = Some(now_ms);
        self.last_loss_permille = fb.loss_permille.get();

        let qdelay = f64::from(fb.owd_qdelay_us.get());
        let alpha = (dt_s / QDELAY_SLOW_TAU_S).clamp(0.0, 1.0);
        self.qdelay_slow_us += (qdelay - self.qdelay_slow_us) * alpha;
        let trend = f64::from(fb.owd_trend_us_per_s.get());
        let target_qd = f64::from(self.config.qdelay_target_us.max(1_000));
        let trend_thresh = f64::from(self.config.trend_thresh_us_per_s.max(1_000));

        // SCReAM queue-growth backoff BEFORE cellular tower queues overflow.
        let qd_excess = (qdelay - target_qd) / target_qd;
        let trend_excess = (trend - trend_thresh) / (trend_thresh * 4.0);
        // Require nonzero standing queue (> 45% of target) before treating OWD slope as congestion,
        // so normal 0-4 ms cellular/scheduling jitter on an unloaded link never false-throttles.
        let trend_throttle = trend > trend_thresh && qdelay > target_qd * 0.45;
        let severe_unrecovered_loss = fb.loss_permille.get() > 150 && qdelay > target_qd * 0.6;

        // A standing queue means the client's receive rate is the link rate.
        let rx_kbps = f64::from(fb.rx_bitrate_kbps.get());
        let standing_queue = qdelay > target_qd * 2.0;
        if standing_queue && rx_kbps > 0.0 {
            self.capacity_kbps = rx_kbps;
            self.capacity_at_ms = Some(now_ms);
        }
        let deep_queue = qdelay > DEEP_QUEUE_US;
        self.update_floor(now_ms, standing_queue, deep_queue);
        let floor = f64::from(self.floor_kbps);
        // Severe queue (a capacity crash): stepping down 45% per RTT lets
        // several RTTs of excess pile up (seen as 1-1.7 s standing queues on
        // `cellular-swing`). Jump straight below the measured capacity
        // instead, far enough under it that the backlog actually drains.
        let crash = qdelay > (target_qd * 4.0).max(100_000.0) && rx_kbps > 0.0;
        let crash_share = if deep_queue { 0.35 } else { 0.70 };

        if qd_excess > 0.0 || trend_throttle || severe_unrecovered_loss {
            let severity = qd_excess.max(0.0) * 0.55 + trend_excess.max(0.0) * 0.35;
            let backoff_frac = (0.12 + severity * 0.35).clamp(0.05, 0.45);
            // One reduction per RTT (>= 100 ms): the queue measured now still
            // reflects rate sent before the previous cut took effect. Cut again
            // early only if the queue keeps growing well past the last cut.
            //
            // The window is capped at 400 ms: the smoothed RTT itself inflates
            // with the queue during a capacity crash (1-2 s on
            // `cellular-swing`), and an uncapped window would throttle the
            // reaction exactly when it must be fastest.
            let window_ms = self.rtt_ms.clamp(100, 400);
            let in_window = self
                .last_throttle_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < window_ms);
            let growing = qdelay > self.qdelay_at_throttle_us * 1.5 + 5_000.0;
            if !in_window || growing {
                let step = 1.0 - backoff_frac.min(0.45);
                let mut next = self.target_total_kbps * step;
                if crash {
                    next = next.min(rx_kbps * crash_share);
                }
                self.target_total_kbps = next.clamp(floor, f64::from(self.config.max_bitrate_kbps));
                self.last_throttle_ms = Some(now_ms);
                self.qdelay_at_throttle_us = qdelay;
            } else if crash {
                // Inside the window but already far above the link: still snap
                // down to the measured capacity (never up).
                self.target_total_kbps = self
                    .target_total_kbps
                    .min(rx_kbps * crash_share)
                    .clamp(floor, f64::from(self.config.max_bitrate_kbps));
            }
        } else {
            // Link is clean (`qdelay` below target and trend flat/draining).
            let post_backoff_caution = self
                .last_throttle_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < 450);
            let heavy_loss = fb.loss_permille.get() >= 25;
            let ramp_kbps_per_sec = if heavy_loss {
                // Under severe cellular loss (>=2.5%, e.g. edge links), probe conservatively so we
                // do not repeatedly overshoot the bottleneck and trigger IDR/queue spikes.
                350.0
            } else if qdelay < target_qd * 0.70 && trend <= 4_000.0 && !post_backoff_caution {
                // Fast clean-link recovery (~1.6 Mbps/s + 25% multiplicative headroom).
                1_600.0 + self.target_total_kbps * 0.25
            } else {
                // Steady probe (~500 kbps/s).
                500.0
            };
            self.target_total_kbps = (self.target_total_kbps + ramp_kbps_per_sec * dt_s)
                .clamp(floor, f64::from(self.config.max_bitrate_kbps));
        }

        if self.config.enable_dynamic_fps {
            self.update_fps_step(self.target_total_kbps as u32, fb.owd_qdelay_us.get(), now_ms);
        }

        self.current_decision(fec_overhead_ratio)
    }

    fn update_fps_step(&mut self, total_kbps: u32, qdelay_us: u32, now_ms: u64) {
        let cap_fps = quantize_fps(self.config.initial_fps);
        // Step up on the *smoothed* queue delay against the full target: on a
        // jittery cellular path the instantaneous value crosses 0.75 x target
        // often enough to reset the 4 s hold forever (seen on `cellular-rtt-step`:
        // stuck at 30 fps with 5-7 Mbps available). Step-down stays on the fast
        // signal.
        let step_up_qdelay_ok = self.qdelay_slow_us < f64::from(self.config.qdelay_target_us)
            && qdelay_us < self.config.qdelay_target_us.saturating_mul(2);
        let severe_qdelay = qdelay_us >= self.config.qdelay_target_us.saturating_mul(3);
        let desired = match self.current_fps {
            f if f > 60 => {
                if total_kbps < self.config.fps_step_down_40_kbps {
                    40
                } else if total_kbps < self.config.fps_step_down_60_kbps {
                    60
                } else {
                    f
                }
            }
            60 => {
                if cap_fps > 60 && total_kbps >= self.config.fps_step_up_high_kbps && step_up_qdelay_ok {
                    cap_fps
                } else if total_kbps < self.config.fps_step_down_30_kbps && severe_qdelay {
                    30
                } else if total_kbps < self.config.fps_step_down_40_kbps {
                    40
                } else {
                    60
                }
            }
            40 => {
                if total_kbps < self.config.fps_step_down_30_kbps {
                    30
                } else if total_kbps >= self.config.fps_step_up_60_kbps && step_up_qdelay_ok {
                    60
                } else {
                    40
                }
            }
            _ => {
                if total_kbps >= self.config.fps_step_up_40_kbps && step_up_qdelay_ok {
                    40
                } else {
                    30
                }
            }
        }
        .min(cap_fps);

        if desired == self.current_fps {
            self.pending_fps = None;
            return;
        }

        let required_hold = if desired < self.current_fps {
            if severe_qdelay {
                (self.config.step_down_hold_ms / 3).max(400)
            } else {
                self.config.step_down_hold_ms
            }
        } else {
            // Ample headroom (>= 2x the step-up threshold, e.g. after a handover
            // to a slower but healthy cell): a shorter hold is safe because the
            // step-down threshold is far away.
            let threshold = if desired > 60 {
                self.config.fps_step_up_high_kbps
            } else if desired >= 60 {
                self.config.fps_step_up_60_kbps
            } else {
                self.config.fps_step_up_40_kbps
            };
            if total_kbps >= threshold.saturating_mul(2) {
                (self.config.step_up_hold_ms / 2).max(1_000)
            } else {
                self.config.step_up_hold_ms
            }
        };

        if self.pending_fps == Some(desired) {
            if now_ms.saturating_sub(self.pending_since_ms) >= required_hold {
                self.current_fps = desired;
                self.pending_fps = None;
            }
        } else {
            self.pending_fps = Some(desired);
            self.pending_since_ms = now_ms;
        }
    }
}

fn compute_media_bitrate(total_kbps: u32, min_kbps: u32, fec_overhead_ratio: f32) -> u32 {
    // Include ~7% QUIC/UDP/CellWarp slice header overhead so total wire rate stays under `total_kbps`.
    let denom = 1.0 + fec_overhead_ratio.max(0.0) + 0.07;
    let media = ((total_kbps as f32) / denom).round() as u32;
    media.clamp((min_kbps / 2 + 200).min(total_kbps), total_kbps)
}

#[inline]
/// Snap a requested rate onto the stepping ladder: 30 / 40 / 60, or the
/// requested rate itself above 60 (90, 120, …, capped at 240) as the top step.
fn quantize_fps(fps: u16) -> u16 {
    if fps <= 34 {
        30
    } else if fps <= 48 {
        40
    } else if fps <= 64 {
        60
    } else {
        fps.min(240)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owd_tracker_detects_queue_buildup_independent_of_clock_offset() {
        let mut tracker = OwdDelayTracker::new();
        // Arbitrary large clock offset & u32 wraparound between host and client.
        let host_base = 4_294_900_000u32;
        let client_base = 250_000u32;

        // Baseline clean packets: 0ms extra queue delay.
        for f in 0..8u32 {
            let tx = host_base.wrapping_add(f * 16_000);
            let rx = client_base.wrapping_add(f * 16_000);
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(f * 16), 1100);
        }
        assert!(tracker.current_qdelay_us() < 2_000);

        // Ramp queue growth (+5 ms/frame = ~+300 ms/s OWD gradient).
        for f in 8..20u32 {
            let queue_growth = (f - 7) * 5_000;
            let tx = host_base.wrapping_add(f * 16_000);
            let rx = client_base.wrapping_add(f * 16_000 + queue_growth);
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(f * 16), 1100);
        }
        assert!(tracker.current_qdelay_us() > 25_000);
        assert!(tracker.qdelay_trend_us_per_s() > 50_000);
    }

    #[test]
    fn scream_throttles_on_owd_gradient_and_steps_fps_with_hysteresis() {
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 3_000,
            ..Default::default()
        });

        let mut now_ms = 0u64;
        let mut decision = cc.current_decision(0.0);
        // Simulate growing OWD triggering cellular backoff below 1.2 Mbps.
        for i in 0..40u32 {
            now_ms += 60;
            let fb = UplinkNetworkFeedbackDatagram::new(i, i, 42_000, 80_000, 1_500, 0, 0, 0);
            decision = cc.on_feedback(&fb, 0.20, now_ms);
        }
        assert!(decision.total_pacing_kbps <= 1_200, "got {}", decision.total_pacing_kbps);
        assert!(decision.media_bitrate_kbps < decision.total_pacing_kbps);
        // Step-down requires 1.5s hold per step (60 -> 40 -> 30).
        for _ in 0..35 {
            now_ms += 100;
            let fb = UplinkNetworkFeedbackDatagram::new(1, 1, 45_000, 50_000, 1_000, 0, 0, 0);
            decision = cc.on_feedback(&fb, 0.0, now_ms);
        }
        assert_eq!(decision.target_fps, 30);

        // Clean link recovers bitrate and steps back 30 -> 40 -> 60 after hold windows.
        for _ in 0..110 {
            now_ms += 100;
            let fb = UplinkNetworkFeedbackDatagram::new(2, 2, 2_000, -10_000, 5_000, 0, 0, 0);
            decision = cc.on_feedback(&fb, 0.0, now_ms);
        }
        assert_eq!(decision.target_fps, 60);
        assert!(decision.total_pacing_kbps > 5_000);
    }

    #[test]
    fn owd_tracker_ignores_single_reorder_early_outlier() {
        let mut tracker = OwdDelayTracker::new();
        let host_base = 1_000_000u32;
        let client_base = 5_000_000u32;

        // Establish steady-state 0 ms OWD baseline across several packets.
        for f in 0..8u32 {
            let tx = host_base + f * 16_000;
            let rx = client_base + f * 16_000;
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(f * 16), 1100);
        }
        assert!(tracker.current_qdelay_us() < 1_000);

        // Inject a single early reordered packet arriving 80 ms ahead of its nominal delay.
        let outlier_tx = host_base + 12 * 16_000;
        let outlier_rx = client_base + 12 * 16_000 - 80_000;
        tracker.on_slice_arrival(12, 0, 4, false, outlier_tx, outlier_rx, 128, 1100);

        // Subsequent normal packets must not inherit an artificial +80 ms standing qdelay.
        for f in 8..24u32 {
            if f == 12 {
                continue;
            }
            let tx = host_base + f * 16_000;
            let rx = client_base + f * 16_000;
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(f * 16 + 16), 1100);
        }
        assert!(
            tracker.current_qdelay_us() < 10_000,
            "single reorder outlier poisoned baseline: qdelay={} us",
            tracker.current_qdelay_us()
        );

        // If the real path delay genuinely drops by ~44 ms for >= 2 consecutive packets
        // (with monotonically increasing client arrival timestamps), the baseline tracks the new floor.
        for i in 0..4u32 {
            let f = 27 + i;
            let tx = host_base + f * 16_000;
            let rx = client_base + (23 * 16_000 + 4_000) + i * 16_000;
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(450 + i * 16), 1100);
        }
        // Packets arriving back at the old latency (+40 ms above new floor) observe real qdelay > 20 ms.
        for i in 0..6u32 {
            let f = 31 + i;
            let tx = host_base + f * 16_000;
            let rx = client_base + f * 16_000;
            tracker.on_slice_arrival(f, 0, 4, false, tx, rx, u64::from(540 + i * 16), 1100);
        }
        assert!(
            tracker.current_qdelay_us() > 20_000,
            "baseline failed to track sustained lower OWD floor: qdelay={} us",
            tracker.current_qdelay_us()
        );
    }

    /// Feed `secs` seconds of 60 fps frames (4 slices) whose one-way delay is
    /// `owd_us(t_ms)`; returns the tracker's qdelay at the end.
    fn feed(tracker: &mut OwdDelayTracker, start_ms: u64, secs: u64, owd_us: impl Fn(u64) -> u32) -> u32 {
        let host_base = 2_000_000u32;
        let client_base = 9_000_000u32;
        let mut t = start_ms;
        let mut fid = (start_ms / 16) as u32;
        while t < start_ms + secs * 1000 {
            for slice in 0..4u16 {
                let tx = host_base + (t as u32) * 1000 + u32::from(slice) * 300;
                let rx = client_base + tx - host_base + owd_us(t);
                tracker.on_slice_arrival(fid, slice, 4, false, tx, rx, t, 1100);
            }
            fid += 1;
            t += 16;
        }
        tracker.current_qdelay_us()
    }

    #[test]
    fn owd_tracker_rebases_after_flat_propagation_step() {
        let mut tr = OwdDelayTracker::new();
        // 12 s at a 15 ms path, then a handover to a 100 ms path (+85 ms one-way).
        assert!(feed(&mut tr, 0, 12, |_| 15_000) < 2_000);
        let q_early = feed(&mut tr, 12_000, 1, |_| 100_000);
        assert!(q_early > 50_000, "a fresh step first looks like queueing: {q_early}");
        let q_late = feed(&mut tr, 13_000, 5, |_| 100_000);
        assert!(tr.path_rebases() >= 1);
        assert!(q_late < 10_000, "baseline should re-anchor within ~4 s, qdelay={q_late}");
    }

    #[test]
    fn owd_tracker_does_not_rebase_a_growing_queue() {
        let mut tr = OwdDelayTracker::new();
        feed(&mut tr, 0, 12, |_| 15_000);
        // Bufferbloat: queue grows ~25 ms/s for 6 s.
        let q = feed(&mut tr, 12_000, 6, |t| 15_000 + ((t - 12_000) * 25) as u32);
        assert_eq!(tr.path_rebases(), 0);
        assert!(q > 100_000, "growing queue must stay visible, qdelay={q}");
    }

    #[test]
    fn owd_tracker_does_not_rebase_a_draining_queue() {
        let mut tr = OwdDelayTracker::new();
        feed(&mut tr, 0, 12, |_| 15_000);
        // Queue spikes to +80 ms then drains as the sender backs off.
        feed(&mut tr, 12_000, 4, |t| 15_000 + 80_000u32.saturating_sub(((t - 12_000) * 20) as u32));
        assert_eq!(tr.path_rebases(), 0);
    }

    #[test]
    fn fps_steps_back_up_despite_jittery_queue_delay() {
        // After a handover the path is clean but jittery: qdelay alternates
        // 6 / 22 ms (crossing the old 0.75 x target step-up threshold).
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 600,
            initial_fps: 60,
            ..Default::default()
        });
        // Force the 30 fps state via a severe, low-rate episode.
        for i in 0..200u64 {
            let fb = UplinkNetworkFeedbackDatagram::new(1, 1, 120_000, 0, 500, 0, 0, 0);
            cc.on_feedback(&fb, 0.0, i * 25);
        }
        assert_eq!(cc.current_decision(0.0).target_fps, 30);
        let mut t = 5_000u64;
        let mut fps = 30;
        for i in 0..800u64 {
            let qd = if i % 2 == 0 { 6_000 } else { 22_000 };
            let fb = UplinkNetworkFeedbackDatagram::new(2, 2, qd, 0, 6_000, 0, 0, 0);
            fps = cc.on_feedback(&fb, 0.0, t).target_fps;
            t += 25;
        }
        assert_eq!(fps, 60, "should climb back to 60 fps within 20 s of clean-but-jittery link");
    }

    #[test]
    fn single_congestion_event_at_long_rtt_cuts_once_not_per_feedback() {
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 6_000,
            ..Default::default()
        });
        cc.set_rtt_ms(200);
        let mut t = 0u64;
        // Clean warm-up.
        for _ in 0..20 {
            let fb = UplinkNetworkFeedbackDatagram::new(1, 1, 2_000, 0, 6_000, 0, 0, 0);
            cc.on_feedback(&fb, 0.0, t);
            t += 25;
        }
        let before = cc.current_decision(0.0).total_pacing_kbps;
        // One event: 45 ms of queue visible for one RTT (8 feedbacks), then gone.
        for _ in 0..8 {
            let fb = UplinkNetworkFeedbackDatagram::new(2, 2, 45_000, 0, 6_000, 0, 0, 0);
            cc.on_feedback(&fb, 0.0, t);
            t += 25;
        }
        let after = cc.current_decision(0.0).total_pacing_kbps;
        let ratio = f64::from(after) / f64::from(before);
        assert!(ratio > 0.55, "one event over-cut: {before} -> {after} kbps");
        assert!(ratio < 0.95, "event must still cut: {before} -> {after} kbps");

        // A queue that keeps growing within the window is still cut again.
        let mut cc2 = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 6_000,
            ..Default::default()
        });
        cc2.set_rtt_ms(200);
        let mut t = 0u64;
        for i in 0..8u32 {
            let fb = UplinkNetworkFeedbackDatagram::new(2, 2, 40_000 + i * 30_000, 0, 6_000, 0, 0, 0);
            cc2.on_feedback(&fb, 0.0, t);
            t += 25;
        }
        assert!(cc2.current_decision(0.0).total_pacing_kbps < after);
    }

    #[test]
    fn capacity_crash_with_inflated_rtt_still_cuts_fast() {
        // Link collapses: queue grows 60 ms per feedback while QUIC's smoothed
        // RTT balloons to 2 s. The rate must reach the floor within ~1 s.
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 8_000,
            min_bitrate_kbps: 700,
            ..Default::default()
        });
        cc.set_rtt_ms(2_000);
        let mut t = 0u64;
        let mut q = 30_000u32;
        for _ in 0..40 {
            let fb = UplinkNetworkFeedbackDatagram::new(3, 3, q, 400_000, 1_200, 0, 0, 0);
            cc.on_feedback(&fb, 0.0, t);
            t += 25;
            q = q.saturating_add(60_000).min(2_000_000);
        }
        let kbps = cc.current_decision(0.0).total_pacing_kbps;
        assert!(kbps <= 1_200, "rate after 1 s of crash: {kbps} kbps");
    }

    #[test]
    fn capacity_crash_snaps_below_measured_rate_and_lowers_floor() {
        // Streaming at ~5 Mbps when the link drops to 1.2 Mbps with a 900 kbps floor.
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_bitrate_kbps: 5_000,
            ..ScreamConfig::default()
        });
        cc.set_rtt_ms(140);
        let fb = |qd: u32, rx: u32| UplinkNetworkFeedbackDatagram::new(1, 1, qd, 200_000, rx, 0, 0, 0);
        // First feedback that shows the queue: one step lands under the link
        // instead of 45% per RTT.
        let d = cc.on_feedback(&fb(180_000, 1_150), 0.0, 1_000);
        assert!(d.total_pacing_kbps <= 810, "{d:?}");
        assert!(cc.floor_kbps() < 900, "floor should drop below the link while draining");
        // Queue past 400 ms a moment later (burst backlog): drain hard.
        let d = cc.on_feedback(&fb(450_000, 1_150), 0.0, 1_025);
        assert!(d.total_pacing_kbps <= 410, "{d:?}");
        // Drained: the floor relaxes back to min(85% of link, 900) and the
        // rate ramps from there, still well under the 1.15 Mbps link.
        let d = cc.on_feedback(&fb(5_000, 780), 0.0, 3_000);
        assert_eq!(cc.floor_kbps(), 900);
        assert!(d.total_pacing_kbps < 1_150, "{d:?}");
        // A link slower than the configured floor keeps the floor under it.
        cc.on_feedback(&fb(300_000, 600), 0.0, 3_500);
        assert!(cc.floor_kbps() <= 420, "{}", cc.floor_kbps());
        cc.on_feedback(&fb(5_000, 600), 0.0, 6_000);
        assert_eq!(cc.floor_kbps(), 510);
        // Long after the measurement, the configured floor applies again.
        cc.on_feedback(&fb(5_000, 2_000), 0.0, 14_000);
        assert_eq!(cc.floor_kbps(), 900);
    }

    #[test]
    fn high_fps_request_is_the_top_step() {
        let mut cc = ScreamCongestionController::new(ScreamConfig {
            initial_fps: 120,
            initial_bitrate_kbps: 8_000,
            max_bitrate_kbps: 20_000,
            ..Default::default()
        });
        assert_eq!(cc.current_decision(0.0).target_fps, 120);
        // A sustained collapse to ~2.5 Mbps steps 120 -> 60 (not straight to 40).
        cc.target_total_kbps = 2_500.0;
        for t in 0..40 {
            cc.update_fps_step(2_500, 5_000, t * 100);
        }
        assert_eq!(cc.current_fps, 60);
        // Ample rate on a clean link climbs back to the requested 120.
        cc.qdelay_slow_us = 0.0;
        for t in 40..200 {
            cc.update_fps_step(12_000, 2_000, t * 100);
        }
        assert_eq!(cc.current_fps, 120);
    }

}
