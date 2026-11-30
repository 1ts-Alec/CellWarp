//! Host-side cellular packet pacer spreading video data + FEC parity slices
//! evenly across the active frame interval (`60 / 40 / 30 fps`) instead of
//! bursting them simultaneously into modem queues.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_protocol::fec::encode_frame_fec;
use cellwarp_protocol::wire::{
    DownlinkVideoSliceHeader, VIDEO_FLAG_END_OF_FRAME, VIDEO_FLAG_FEC_PARITY, VIDEO_FLAG_IDR,
    VIDEO_FLAG_INTRA_REFRESH, VIDEO_FLAG_RECOVERY,
};
use cellwarp_telemetry::{HostFrameTrace, TraceWriter};
use tracing::debug;

use crate::encode::EncodedFrame;

/// One serialized video data or FEC parity slice waiting for paced wire dispatch.
#[derive(Clone, Debug)]
pub struct PacedSlice {
    pub slice_idx: u16,
    pub total_data_slices: u16,
    pub fec_parity_slices: u16,
    pub flags: u8,
    pub payload: Vec<u8>,
}

/// Complete FEC-encoded frame job handed to [`HostPacketPacer`].
#[derive(Clone, Debug)]
pub struct PacedFrameJob {
    pub frame_id: u32,
    pub ack_input_seq: u32,
    pub is_idr: bool,
    pub capture_time: Instant,
    pub capture_ts_us: u64,
    pub render_us: u64,
    pub mailbox_wait_us: u64,
    pub enqueued_at: Instant,
    pub encode_us: u64,
    pub intra_refresh: bool,
    pub target_bitrate_kbps: u32,
    pub target_fps: u16,
    pub qdelay_us: u32,
    pub loss_permille: u16,
    pub total_bytes: usize,
    pub parity_slices_count: u64,
    pub slices: Vec<PacedSlice>,
}

impl PacedFrameJob {
    /// Attach per-stage host timing and adaptation metadata for CSV tracing.
    pub fn with_attribution(
        mut self,
        capture_ts_us: u64,
        render_us: u64,
        mailbox_wait_us: u64,
        enqueued_at: Instant,
        target_bitrate_kbps: u32,
        qdelay_us: u32,
    ) -> Self {
        self.capture_ts_us = capture_ts_us;
        self.render_us = render_us;
        self.mailbox_wait_us = mailbox_wait_us;
        self.enqueued_at = enqueued_at;
        self.target_bitrate_kbps = target_bitrate_kbps;
        self.qdelay_us = qdelay_us;
        self
    }

    /// Attach latest SCReAM slice loss permille for adaptive pacing headroom.
    pub fn with_loss_permille(mut self, loss_permille: u16) -> Self {
        self.loss_permille = loss_permille;
        self
    }
}

/// Deterministic pacing offsets across a single frame interval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PacingSchedule {
    pub total_span: Duration,
    pub step: Duration,
}

impl PacingSchedule {
    /// Compute balanced transmit offsets for `packet_count` slices across one frame interval.
    ///
    /// Example: 16 packets at 60 fps (`16.67 ms` interval) span `~14.0 ms` (~`0.93 ms` apart).
    pub fn compute(total_bytes: usize, packet_count: usize, pacing_kbps: u32, fps: u16) -> Self {
        if packet_count <= 1 {
            return Self {
                total_span: Duration::ZERO,
                step: Duration::ZERO,
            };
        }
        let frame_interval_s = 1.0 / f64::from(fps.max(1));
        let min_window_s = frame_interval_s * 0.15;
        let max_window_s = frame_interval_s * 0.78;
        let wire_tx_s = (total_bytes as f64 * 8.0) / (f64::from(pacing_kbps.max(200)) * 1000.0);
        // Spread slices smoothly at wire rate, clamped to [15%, 78%] of the frame interval
        // so high-rate Wi-Fi frames are not artificially stretched while cellular frames
        // still drain ahead of the next encoder tick.
        let total_span_s = wire_tx_s.clamp(min_window_s, max_window_s);
        let total_span = Duration::from_secs_f64(total_span_s);
        let step = Duration::from_secs_f64(total_span_s / ((packet_count - 1) as f64));
        Self { total_span, step }
    }

    /// Compute congestion-aware transmit offsets scaled by link headroom.
    ///
    /// On clean, uncongested links (`qdelay_us <= 1.5 ms`, `loss == 0`), slices
    /// dispatch much faster (`5.0x` headroom, min `8%` of frame interval) because
    /// CBR matches `pacing_kbps` and would otherwise stretch every frame near `78%`.
    /// When queueing delay or packet loss rises, headroom tightens to `1.28x`.
    pub fn compute_adaptive(
        total_bytes: usize,
        packet_count: usize,
        pacing_kbps: u32,
        fps: u16,
        qdelay_us: u32,
        loss_permille: u16,
    ) -> Self {
        if packet_count <= 1 {
            return Self {
                total_span: Duration::ZERO,
                step: Duration::ZERO,
            };
        }
        let headroom = if loss_permille == 0 && qdelay_us <= 1_500 {
            5.0
        } else if loss_permille > 0 || qdelay_us >= 8_000 {
            1.28
        } else {
            let t = (f64::from(qdelay_us - 1_500) / 6_500.0).clamp(0.0, 1.0);
            5.0 - t * (5.0 - 1.28)
        };
        let frame_interval_s = 1.0 / f64::from(fps.max(1));
        let effective_kbps = f64::from(pacing_kbps.max(200)) * headroom;
        let wire_tx_s = (total_bytes as f64 * 8.0) / (effective_kbps * 1000.0);
        let total_span_s = wire_tx_s.clamp(frame_interval_s * 0.08, frame_interval_s * 0.78);
        let total_span = Duration::from_secs_f64(total_span_s);
        let step = Duration::from_secs_f64(total_span_s / ((packet_count - 1) as f64));
        Self { total_span, step }
    }

    /// Congestion-aware pacing schedule accounting for wire framing headers and IDR burst protection.
    ///
    /// On clean links (`loss == 0 && qdelay_us <= 1.5 ms`), delegates directly to [`Self::compute_adaptive`].
    /// Under cellular loss or queueing delay, large recovery IDRs are paced across up to `220 ms` near
    /// wire rate (`1.05x` headroom) instead of dumping `> 20 KB` within a single frame interval and
    /// overflowing shallow cellular TBF queues.
    pub fn compute_adaptive_for_frame(
        total_bytes: usize,
        packet_count: usize,
        pacing_kbps: u32,
        fps: u16,
        qdelay_us: u32,
        loss_permille: u16,
        is_idr: bool,
    ) -> Self {
        if packet_count <= 1 {
            return Self {
                total_span: Duration::ZERO,
                step: Duration::ZERO,
            };
        }
        if loss_permille == 0 && qdelay_us <= 1_500 {
            return Self::compute_adaptive(
                total_bytes,
                packet_count,
                pacing_kbps,
                fps,
                qdelay_us,
                loss_permille,
            );
        }

        let wire_bytes = total_bytes + packet_count * 36;
        let congested = loss_permille > 0 || qdelay_us >= 8_000;
        let min_headroom = if is_idr { 1.05 } else { 1.15 };
        let headroom = if congested {
            min_headroom
        } else {
            let t = (f64::from(qdelay_us - 1_500) / 6_500.0).clamp(0.0, 1.0);
            5.0 - t * (5.0 - min_headroom)
        };

        let frame_interval_s = 1.0 / f64::from(fps.max(1));
        let wire_tx_s =
            (wire_bytes as f64 * 8.0) / (f64::from(pacing_kbps.max(200)) * headroom * 1000.0);
        let max_window_s = if is_idr && congested {
            0.140
        } else {
            frame_interval_s * 0.78
        };

        let total_span_s = wire_tx_s.clamp(frame_interval_s * 0.08, max_window_s);
        let total_span = Duration::from_secs_f64(total_span_s);
        let step = Duration::from_secs_f64(total_span_s / ((packet_count - 1) as f64));
        Self { total_span, step }
    }

    /// Relative offset from frame pacer start for packet `idx`.
    #[inline]
    pub fn offset(&self, idx: usize) -> Duration {
        self.step.saturating_mul(idx as u32)
    }
}

/// Build a [`PacedFrameJob`] from an [`EncodedFrame`] using systematic RS/XOR FEC.
pub fn build_paced_frame_job(
    encoded: &EncodedFrame,
    capture_time: Instant,
    max_payload: usize,
    parity_per_stripe: u16,
    target_fps: u16,
) -> Result<PacedFrameJob, String> {
    let chunk_cap = max_payload.max(128);
    let fec = encode_frame_fec(&encoded.data, chunk_cap, parity_per_stripe)
        .map_err(|e| e.to_string())?;

    let k = u16::try_from(fec.data_slices.len()).map_err(|_| {
        format!(
            "encoded frame {} too large ({} slices)",
            encoded.frame_id,
            fec.data_slices.len()
        )
    })?;
    let total_parity = u16::try_from(fec.parity_slices.len()).map_err(|_| {
        format!(
            "FEC parity slice overflow on frame {} ({} slices)",
            encoded.frame_id,
            fec.parity_slices.len()
        )
    })?;

    let mut base_flags = 0u8;
    if encoded.is_idr {
        base_flags |= VIDEO_FLAG_IDR;
    }
    if encoded.recovery {
        base_flags |= VIDEO_FLAG_RECOVERY;
    }
    if encoded.intra_refresh {
        base_flags |= VIDEO_FLAG_INTRA_REFRESH;
    }

    let mut slices = Vec::with_capacity(fec.data_slices.len() + fec.parity_slices.len());
    let mut total_bytes = 0usize;

    for (idx, payload) in fec.data_slices.into_iter().enumerate() {
        total_bytes += DownlinkVideoSliceHeader::SIZE + payload.len();
        let mut flags = base_flags;
        if idx + 1 == usize::from(k) {
            flags |= VIDEO_FLAG_END_OF_FRAME;
        }
        slices.push(PacedSlice {
            slice_idx: idx as u16,
            total_data_slices: k,
            fec_parity_slices: total_parity,
            flags,
            payload,
        });
    }

    for (p_idx, payload) in fec.parity_slices.into_iter().enumerate() {
        total_bytes += DownlinkVideoSliceHeader::SIZE + payload.len();
        slices.push(PacedSlice {
            slice_idx: p_idx as u16,
            total_data_slices: k,
            fec_parity_slices: total_parity,
            flags: base_flags | VIDEO_FLAG_FEC_PARITY,
            payload,
        });
    }

    Ok(PacedFrameJob {
        frame_id: encoded.frame_id,
        ack_input_seq: encoded.ack_input_seq,
        is_idr: encoded.is_idr,
        capture_time,
        capture_ts_us: 0,
        render_us: 0,
        mailbox_wait_us: 0,
        enqueued_at: Instant::now(),
        encode_us: encoded.encode_duration.as_micros() as u64,
        intra_refresh: encoded.intra_refresh,
        target_bitrate_kbps: 0,
        target_fps,
        qdelay_us: 0,
        loss_permille: 0,
        total_bytes,
        parity_slices_count: u64::from(total_parity),
        slices,
    })
}

/// Statistics accumulated by the host packet pacer thread.
#[derive(Copy, Clone, Debug, Default)]
pub struct PacerStats {
    pub frames_sent: u64,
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

#[inline]
fn precise_wait_until(deadline: Instant, stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let rem = deadline - now;
        if rem > Duration::from_micros(300) {
            thread::sleep(rem - Duration::from_micros(250));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Dedicated pacing worker draining a bounded size-1 post-encode queue over QUIC datagrams.
///
/// Backpressure here propagates cleanly before encoding so already-encoded P-frames
/// are never dropped downstream of the hardware encoder's DPB.
pub struct HostPacketPacer {
    tx: Option<std::sync::mpsc::SyncSender<PacedFrameJob>>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
    thread: Option<JoinHandle<PacerStats>>,
}

impl HostPacketPacer {
    pub fn spawn(
        conn: quinn::Connection,
        pacing_kbps_getter: Arc<dyn Fn() -> u32 + Send + Sync>,
        session_start: Instant,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_trace(conn, pacing_kbps_getter, session_start, None)
    }

    pub fn spawn_with_trace(
        conn: quinn::Connection,
        pacing_kbps_getter: Arc<dyn Fn() -> u32 + Send + Sync>,
        session_start: Instant,
        trace_writer: Option<Arc<TraceWriter<HostFrameTrace>>>,
    ) -> anyhow::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PacedFrameJob>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();
        let in_flight = Arc::new((Mutex::new(0usize), Condvar::new()));
        let in_flight_worker = in_flight.clone();

        let thread = thread::Builder::new()
            .name("cellwarp-video-pacer".to_string())
            .spawn(move || {
                let mut stats = PacerStats::default();
                let mut scratch = Vec::with_capacity(DownlinkVideoSliceHeader::SIZE + 1200);

                while let Ok(job) = rx.recv() {
                    if stop_worker.load(Ordering::Relaxed) {
                        break;
                    }
                    let pacing_kbps = (pacing_kbps_getter)();
                    let schedule = PacingSchedule::compute_adaptive_for_frame(
                        job.total_bytes,
                        job.slices.len(),
                        pacing_kbps,
                        job.target_fps,
                        job.qdelay_us,
                        job.loss_permille,
                        job.is_idr,
                    );
                    let frame_start = Instant::now();
                    let pacer_queue_us =
                        frame_start.saturating_duration_since(job.enqueued_at).as_micros() as u64;
                    let mut c2s_first_us = job.encode_us;
                    let mut preempted = false;
                    let mut aborted_err = false;
                    let mut sent_for_frame = 0u64;

                    for (idx, slice) in job.slices.iter().enumerate() {
                        if idx > 0 {
                            let target_time = frame_start + schedule.offset(idx);
                            precise_wait_until(target_time, &stop_worker);
                            if stop_worker.load(Ordering::Relaxed) {
                                preempted = true;
                                break;
                            }
                        }

                        // Stamp actual wire departure time so client SCReAM OWD tracking
                        // does not mistake host pacing intervals for network queue delay.
                        let host_tx_ts_us = session_start.elapsed().as_micros() as u32;
                        let hdr = DownlinkVideoSliceHeader::new(
                            job.frame_id,
                            job.ack_input_seq,
                            host_tx_ts_us,
                            slice.slice_idx,
                            slice.total_data_slices,
                            slice.fec_parity_slices,
                            slice.flags,
                        );
                        if let Err(e) = hdr.encode_slice(&slice.payload, &mut scratch) {
                            debug!("pacer slice encode failed: {e}");
                            aborted_err = true;
                            break;
                        }
                        if idx == 0 {
                            let first_tx_mono = cellwarp_telemetry::monotonic_us();
                            c2s_first_us = if job.capture_ts_us > 0 {
                                first_tx_mono.saturating_sub(job.capture_ts_us)
                            } else {
                                c2s_first_us.max(job.capture_time.elapsed().as_micros() as u64)
                            };
                        }
                        if let Err(e) = conn.send_datagram(Bytes::copy_from_slice(&scratch)) {
                            debug!("pacer QUIC datagram send stopped: {e}");
                            aborted_err = true;
                            break;
                        }
                        sent_for_frame += 1;
                    }
                    {
                        let (lock, cvar) = &*in_flight_worker;
                        let mut n = lock.lock().expect("pacer in_flight mutex");
                        *n = n.saturating_sub(1);
                        cvar.notify_all();
                    }

                    if aborted_err {
                        break;
                    }

                    stats.slices_sent += sent_for_frame;
                    stats.fec_parity_slices_sent += if preempted {
                        0
                    } else {
                        job.parity_slices_count
                    };
                    if !preempted {
                        let span_us = frame_start.elapsed().as_micros() as u64;
                        stats.frames_sent += 1;
                        if job.is_idr {
                            stats.idr_frames += 1;
                        }
                        if job.intra_refresh {
                            stats.intra_refresh_frames += 1;
                        }
                        stats.total_encoded_bytes += job.total_bytes as u64;
                        stats.total_encode_us += job.encode_us;
                        stats.total_capture_to_socket_us += c2s_first_us;
                        stats.max_capture_to_socket_us =
                            stats.max_capture_to_socket_us.max(c2s_first_us);
                        stats.total_pacing_span_us += span_us;

                        if let Some(ref writer) = trace_writer {
                            writer.try_push(HostFrameTrace {
                                frame_id: job.frame_id,
                                capture_ts_us: job.capture_ts_us,
                                render_us: job.render_us,
                                mailbox_wait_us: job.mailbox_wait_us,
                                encode_us: job.encode_us,
                                slices: job.slices.len().min(usize::from(u16::MAX)) as u16,
                                fec_slices: job.parity_slices_count.min(u64::from(u16::MAX)) as u16,
                                bytes: job.total_bytes.min(u32::MAX as usize) as u32,
                                idr: job.is_idr,
                                rir: job.intra_refresh,
                                pacer_queue_us,
                                send_span_us: span_us,
                                c2s_us: c2s_first_us,
                                target_bitrate_kbps: job.target_bitrate_kbps,
                                target_fps: job.target_fps,
                                qdelay_us: job.qdelay_us,
                            });
                        }
                    }
                }
                {
                    let (lock, cvar) = &*in_flight_worker;
                    let mut n = lock.lock().expect("pacer in_flight exit mutex");
                    *n = 0;
                    cvar.notify_all();
                }
                stats
            })?;

        Ok(Self {
            tx: Some(tx),
            stop,
            in_flight,
            thread: Some(thread),
        })
    }

    pub fn submit(&self, job: PacedFrameJob) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        {
            let (lock, _) = &*self.in_flight;
            let mut n = lock.lock().expect("pacer submit mutex");
            *n = n.saturating_add(1);
        }
        let ok = self.tx.as_ref().is_some_and(|t| t.send(job).is_ok());
        if !ok {
            let (lock, cvar) = &*self.in_flight;
            let mut n = lock.lock().expect("pacer submit rollback mutex");
            *n = n.saturating_sub(1);
            cvar.notify_all();
        }
        ok
    }

    /// Block the caller until queued and active pacer frames finish dispatching.
    pub fn wait_idle(&self) {
        let (lock, cvar) = &*self.in_flight;
        let mut n = lock.lock().expect("pacer idle mutex");
        while *n > 0 && !self.stop.load(Ordering::Acquire) {
            n = cvar.wait(n).expect("pacer idle wait");
        }
    }

    fn finish_and_join(&mut self) -> PacerStats {
        self.stop.store(true, Ordering::Release);
        self.tx.take();
        {
            let _guard = self.in_flight.0.lock().unwrap_or_else(|e| e.into_inner());
            self.in_flight.1.notify_all();
        }
        match self.thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => PacerStats::default(),
        }
    }

    pub fn stop(mut self) -> PacerStats {
        self.finish_and_join()
    }
}

impl Drop for HostPacketPacer {
    fn drop(&mut self) {
        let _ = self.finish_and_join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_schedule_spreads_sixteen_packets_across_60fps_interval() {
        // 16 slices of ~1160B (~18.5 KB) over 60 fps (16.67 ms interval).
        let sched = PacingSchedule::compute(16 * 1160, 16, 4_000, 60);
        let span_ms = sched.total_span.as_secs_f64() * 1000.0;
        // ~13 ms span (between 12 ms and 15 ms).
        assert!((12.0..=15.0).contains(&span_ms), "span_ms={span_ms}");
        assert_eq!(sched.offset(0), Duration::ZERO);
        let last_ms = sched.offset(15).as_secs_f64() * 1000.0;
        assert!((last_ms - span_ms).abs() < 0.05);
    }

    #[test]
    fn pacing_schedule_scales_down_with_wire_rate_for_fast_links() {
        // 8.5 KB frame at 10 Mbps (60 fps) takes ~6.8 ms on the wire, not 13 ms.
        let sched = PacingSchedule::compute(8_500, 8, 10_000, 60);
        let span_ms = sched.total_span.as_secs_f64() * 1000.0;
        assert!((6.0..=7.5).contains(&span_ms), "span_ms={span_ms}");
    }

    #[test]
    fn adaptive_pacing_compresses_clean_wifi_and_spreads_congested_cellular() {
        // 21.2 KB frame @ 10 Mbps / 60 fps on uncongested Wi-Fi (qdelay=30us, loss=0) -> ~3.39 ms.
        let wifi = PacingSchedule::compute_adaptive(21_200, 19, 10_000, 60, 30, 0);
        let wifi_ms = wifi.total_span.as_secs_f64() * 1000.0;
        assert!((3.0..=3.8).contains(&wifi_ms), "wifi_ms={wifi_ms}");

        // Congested cellular (qdelay=12 ms) tightens headroom to 1.28x -> capped at 78% (~13.0 ms).
        let congested = PacingSchedule::compute_adaptive(21_200, 19, 10_000, 60, 12_000, 0);
        let congested_ms = congested.total_span.as_secs_f64() * 1000.0;
        assert!((12.8..=13.2).contains(&congested_ms), "congested_ms={congested_ms}");

        // Lossy cellular (loss=10 permille) also tightens headroom even if qdelay is low.
        let lossy = PacingSchedule::compute_adaptive(21_200, 19, 10_000, 60, 500, 10);
        let lossy_ms = lossy.total_span.as_secs_f64() * 1000.0;
        assert!((12.8..=13.2).contains(&lossy_ms), "lossy_ms={lossy_ms}");
    }

    #[test]
    fn cellular_idr_paces_at_wire_rate_without_tbf_burst() {
        let cell_idr = PacingSchedule::compute_adaptive_for_frame(
            22_000, 22, 950, 30, 500, 20, true,
        );
        let cell_ms = cell_idr.total_span.as_secs_f64() * 1000.0;
        assert!((120.0..=145.0).contains(&cell_ms), "cell_ms={cell_ms}");

        let wifi_idr = PacingSchedule::compute_adaptive_for_frame(
            22_000, 22, 10_000, 60, 30, 0, true,
        );
        let wifi_ms = wifi_idr.total_span.as_secs_f64() * 1000.0;
        assert!(wifi_ms < 5.0, "wifi_ms={wifi_ms}");
    }

    #[test]
    fn paced_frame_job_builds_data_plus_fec_parity_slices() {
        let encoded = EncodedFrame {
            frame_id: 7,
            ack_input_seq: 99,
            host_encode_ts_us: 123_456,
            is_idr: false,
            recovery: false,
            intra_refresh: true,
            data: vec![0x5A; 4_000],
            encode_duration: Duration::from_millis(2),
        };
        let job = build_paced_frame_job(&encoded, Instant::now(), 1140, 2, 60).unwrap();
        assert_eq!(job.slices.len(), 6); // 4 data + 2 parity
        assert_eq!(job.parity_slices_count, 2);
        assert_eq!(job.slices[0].total_data_slices, 4);
        assert_eq!(job.slices[3].flags & VIDEO_FLAG_END_OF_FRAME, VIDEO_FLAG_END_OF_FRAME);
        assert_eq!(job.slices[4].flags & VIDEO_FLAG_FEC_PARITY, VIDEO_FLAG_FEC_PARITY);
    }
}
