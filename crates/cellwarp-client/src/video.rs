//! Client-side video slice reassembly, platform decoder/renderer traits, and telemetry.

use cellwarp_protocol::fec::decode_frame_fec;
use cellwarp_protocol::input::seq_is_newer;
use cellwarp_protocol::scream::OwdDelayTracker;
use cellwarp_protocol::video::{PixelFormat, VideoStreamConfig};
use cellwarp_protocol::wire::{
    DownlinkVideoSliceHeader, UplinkFeedbackDatagram, UplinkNetworkFeedbackDatagram,
    FEEDBACK_FLAG_REF_CLEAN, FEEDBACK_FLAG_REQUEST_IDR, FEEDBACK_NET_FLAG_REQUEST_IDR,
    VIDEO_FLAG_END_OF_FRAME, VIDEO_FLAG_FEC_PARITY, VIDEO_FLAG_IDR, VIDEO_FLAG_RECOVERY,
};

/// Minimum spacing between client recovery requests. The host additionally
/// absorbs repeats within one RTT, and since protocol v2 a request usually costs
/// only a small recovery P-frame, so this can be much shorter than an IDR cooldown.
const RECOVERY_REQUEST_COOLDOWN_MS: u64 = 200;
/// Upper bound for the adaptive re-request spacing.
const RECOVERY_REQUEST_COOLDOWN_MAX_MS: u64 = 1_000;
/// Recently emitted frames whose chain state `build_feedback` can look up.
const CLEAN_HISTORY: usize = 32;
use thiserror::Error;

/// Errors returned by a platform [`VideoDecoder`] implementation.
#[derive(Debug, Error)]
pub enum VideoDecodeError {
    #[error("decoder initialization failed: {0}")]
    Init(String),

    #[error("decoder rejected frame: {0}")]
    Decode(String),
}

/// Errors returned by a platform [`VideoRenderer`] implementation.
#[derive(Debug, Error)]
pub enum VideoRenderError {
    #[error("renderer initialization failed: {0}")]
    Init(String),

    #[error("renderer presentation failed: {0}")]
    Present(String),
}

/// Complete reassembled compressed video frame ready for hardware decoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    pub frame_id: u32,
    pub ack_input_seq: u32,
    pub host_encode_ts_us: u32,
    pub client_recv_ts_us: u32,
    pub first_slice_mono_us: u64,
    pub last_slice_mono_us: u64,
    pub completed_mono_us: u64,
    pub fec_recovered_slices: u16,
    pub flags: u8,
    /// Every picture this frame depends on (back to the last IDR / recovery
    /// frame) arrived complete. Do not decode frames with `false`: their RPS
    /// names pictures the decoder never got, and decoders such as FFmpeg/VAAPI
    /// then fail the RPS and evict the host's recovery anchor. Keep presenting
    /// the last clean frame until a recovery/IDR frame sets this again.
    pub chain_clean: bool,
    pub data: Vec<u8>,
}

/// Timing and input-correlation metadata attached to a decoded frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DecodedFrameMeta {
    pub frame_id: u32,
    pub ack_input_seq: u32,
    pub host_encode_ts_us: u32,
    pub client_recv_ts_us: u32,
    pub client_decode_ts_us: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
}

/// CPU-accessible decoded pixel buffer produced by Phase 2 reference decoders.
#[derive(Clone, Debug)]
pub enum DecodedFrameData {
    Rgba8(Vec<u8>),
    Nv12 {
        y: Vec<u8>,
        uv: Vec<u8>,
        y_stride: usize,
        uv_stride: usize,
    },
}

/// Decoded video frame and associated latency/input metadata.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub meta: DecodedFrameMeta,
    pub data: DecodedFrameData,
}

/// Platform video decoder abstraction (VideoToolbox on iOS, VAAPI/libavcodec on Linux).
pub trait VideoDecoder: Send {
    fn configure(&mut self, cfg: &VideoStreamConfig) -> Result<(), VideoDecodeError>;

    fn decode(
        &mut self,
        frame: &EncodedVideoFrame,
        decode_ts_us: u32,
    ) -> Result<Option<DecodedFrame>, VideoDecodeError>;
}

/// Platform video renderer abstraction (Metal on iOS, Vulkan on Linux).
pub trait VideoRenderer: Send {
    fn present(&mut self, frame: &DecodedFrame) -> Result<(), VideoRenderError>;
}

#[derive(Debug)]
struct InFlightFrame {
    frame_id: u32,
    ack_input_seq: u32,
    host_encode_ts_us: u32,
    has_slice_zero_ts: bool,
    first_recv_ts_us: u32,
    last_recv_ts_us: u32,
    first_slice_mono_us: u64,
    last_slice_mono_us: u64,
    flags: u8,
    total_data_slices: usize,
    fec_parity_slices: usize,
    data_received: usize,
    parity_received: usize,
    data_slices: Vec<Option<Vec<u8>>>,
    parity_slices: Vec<Option<Vec<u8>>>,
}

/// Reassembles MTU-safe [`DownlinkVideoSliceHeader`] datagrams into complete
/// frames using RS/XOR FEC reconstruction and feeds [`OwdDelayTracker`].
#[derive(Debug)]
pub struct FrameReassembler {
    max_in_flight: usize,
    stale_timeout_us: u32,
    last_frame_id: Option<u32>,
    in_flight: Vec<InFlightFrame>,
    total_frames_dropped: u64,
    total_fec_recovered_slices: u64,
    fec_observed_active: bool,
    seen_idr: bool,
    idr_needed: bool,
    last_idr_req_ms: Option<u64>,
    /// When the current loss episode's first recovery request went out.
    recovery_episode_start_ms: Option<u64>,
    /// Smoothed request→recovery latency (ms; 0 = not measured yet). On a slow
    /// link a keyframe takes far longer than one RTT to arrive, and re-asking
    /// before it lands only makes the host send another one.
    recovery_latency_ewma_ms: f64,
    /// Reference chain intact through `last_frame_id`.
    chain_clean: bool,
    /// `(frame_id, chain_clean)` of recently emitted frames.
    clean_history: std::collections::VecDeque<(u32, bool)>,
    last_now_us: Option<u32>,
    unwrapped_us: u64,
    owd_tracker: OwdDelayTracker,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new(8, 280_000)
    }
}

impl FrameReassembler {
    pub fn new(max_in_flight: usize, stale_timeout_us: u32) -> Self {
        Self {
            max_in_flight: max_in_flight.max(1),
            stale_timeout_us,
            last_frame_id: None,
            in_flight: Vec::with_capacity(max_in_flight.max(1)),
            total_frames_dropped: 0,
            total_fec_recovered_slices: 0,
            fec_observed_active: false,
            seen_idr: false,
            idr_needed: false,
            last_idr_req_ms: None,
            recovery_episode_start_ms: None,
            recovery_latency_ewma_ms: 0.0,
            chain_clean: false,
            clean_history: std::collections::VecDeque::with_capacity(CLEAN_HISTORY),
            last_now_us: None,
            unwrapped_us: 0,
            owd_tracker: OwdDelayTracker::new(),
        }
    }

    /// Notify the reassembler that the downstream decoder hit a broken RPS/reference
    /// and needs recovery (a recovery P-frame, or an IDR if the host has no anchor).
    pub fn note_decode_error(&mut self) {
        self.idr_needed = true;
        self.chain_clean = false;
        // The failing frame is usually the newest one; never vouch for it.
        if let Some(last) = self.clean_history.back_mut() {
            last.1 = false;
        }
    }

    /// Whether `frame_id` (recently emitted) had an intact reference chain.
    pub fn frame_chain_clean(&self, frame_id: u32) -> bool {
        self.clean_history
            .iter()
            .rev()
            .find(|(id, _)| *id == frame_id)
            .is_some_and(|(_, clean)| *clean)
    }

    pub fn total_frames_dropped(&self) -> u64 {
        self.total_frames_dropped
    }

    pub fn total_fec_recovered_slices(&self) -> u64 {
        self.total_fec_recovered_slices
    }

    pub fn last_completed_frame_id(&self) -> Option<u32> {
        self.last_frame_id
    }

    pub fn owd_qdelay_us(&self) -> u32 {
        self.owd_tracker.current_qdelay_us()
    }

    pub fn owd_trend_us_per_s(&self) -> i32 {
        self.owd_tracker.qdelay_trend_us_per_s()
    }

    pub fn loss_permille(&self) -> u16 {
        self.owd_tracker.slice_loss_permille()
    }

    pub fn build_network_feedback(&mut self) -> UplinkNetworkFeedbackDatagram {
        let mut fb = self
            .owd_tracker
            .build_network_feedback(self.fec_observed_active);
        let now_ms = self.unwrapped_us / 1_000;
        if self.idr_needed {
            let cooldown = self.recovery_request_cooldown_ms();
            let cooldown_ok = self
                .last_idr_req_ms
                .is_none_or(|prev| now_ms.saturating_sub(prev) >= cooldown);
            if cooldown_ok && !self.recovery_frame_arriving() {
                fb.flags |= FEEDBACK_NET_FLAG_REQUEST_IDR;
                self.last_idr_req_ms = Some(now_ms);
                self.recovery_episode_start_ms.get_or_insert(now_ms);
            }
        }
        fb
    }

    /// Re-request spacing: the measured time a recovery takes to land (plus
    /// margin), never below the fixed minimum.
    pub fn recovery_request_cooldown_ms(&self) -> u64 {
        if self.recovery_latency_ewma_ms <= 0.0 {
            return RECOVERY_REQUEST_COOLDOWN_MS;
        }
        ((self.recovery_latency_ewma_ms * 1.25) as u64)
            .clamp(RECOVERY_REQUEST_COOLDOWN_MS, RECOVERY_REQUEST_COOLDOWN_MAX_MS)
    }

    /// Slices of an IDR / recovery frame newer than the last completed frame
    /// are already arriving: the answer is on its way, don't ask again.
    fn recovery_frame_arriving(&self) -> bool {
        self.in_flight.iter().any(|f| {
            (f.flags & (VIDEO_FLAG_IDR | VIDEO_FLAG_RECOVERY)) != 0
                && self.last_frame_id.is_none_or(|last| seq_is_newer(f.frame_id, last))
        })
    }

    fn record_abandoned_frame(&mut self, abandoned_id: u32) {
        if let Some(prev) = self.last_frame_id {
            if seq_is_newer(abandoned_id, prev) {
                self.total_frames_dropped += u64::from(abandoned_id.wrapping_sub(prev));
                self.last_frame_id = Some(abandoned_id);
                self.idr_needed = true;
                self.chain_clean = false;
            }
        } else {
            self.total_frames_dropped += 1;
            self.last_frame_id = Some(abandoned_id);
            self.idr_needed = true;
            self.chain_clean = false;
        }
    }

    fn evict_stale(&mut self, now_us: u32) {
        let timeout = self.stale_timeout_us;
        let mut idx = 0;
        while idx < self.in_flight.len() {
            if now_us.wrapping_sub(self.in_flight[idx].first_recv_ts_us) > timeout {
                let evicted = self.in_flight.remove(idx);
                self.record_abandoned_frame(evicted.frame_id);
            } else {
                idx += 1;
            }
        }
    }

    /// Ingest a single video slice (data or FEC parity) datagram.
    ///
    /// Returns `Some(EncodedVideoFrame)` as soon as all `k` data slices are present
    /// directly or reconstructed cleanly via RS/XOR FEC without NACK round-trips.
    pub fn push_slice(
        &mut self,
        header: &DownlinkVideoSliceHeader,
        payload: &[u8],
        now_us: u32,
    ) -> Option<EncodedVideoFrame> {
        let is_parity = (header.flags & VIDEO_FLAG_FEC_PARITY) != 0;
        let total_data = header.total_data_slices.get() as usize;
        let total_parity = header.fec_parity_slices.get() as usize;
        let slice_idx = header.slice_idx.get() as usize;
        if total_data == 0 {
            return None;
        }
        if is_parity {
            if total_parity == 0 || slice_idx >= total_parity {
                return None;
            }
            self.fec_observed_active = true;
        } else if slice_idx >= total_data {
            return None;
        }

        // Update monotonic unwrapped microsecond/millisecond clock for SCReAM OWD tracking.
        let mono_us = cellwarp_telemetry::monotonic_us();
        if let Some(prev) = self.last_now_us {
            let dt_us = now_us.wrapping_sub(prev);
            if dt_us < 60_000_000 {
                self.unwrapped_us += u64::from(dt_us);
            }
        }
        self.last_now_us = Some(now_us);

        let frame_id = header.frame_id.get();
        self.owd_tracker.on_slice_arrival(
            frame_id,
            header.slice_idx.get(),
            header.total_data_slices.get(),
            is_parity,
            header.host_encode_ts_us.get(),
            now_us,
            self.unwrapped_us / 1_000,
            DownlinkVideoSliceHeader::SIZE + payload.len(),
        );

        if let Some(last) = self.last_frame_id {
            if !seq_is_newer(frame_id, last) {
                return None;
            }
        }

        self.evict_stale(now_us);

        let pos = if let Some(pos) = self.in_flight.iter().position(|f| f.frame_id == frame_id) {
            pos
        } else {
            if self.in_flight.len() >= self.max_in_flight {
                // Evict oldest frame in flight to bound memory and latency.
                let oldest_pos = self
                    .in_flight
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        if a.frame_id == b.frame_id {
                            std::cmp::Ordering::Equal
                        } else if seq_is_newer(b.frame_id, a.frame_id) {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Greater
                        }
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let evicted = self.in_flight.remove(oldest_pos);
                self.record_abandoned_frame(evicted.frame_id);
            }
            self.in_flight.push(InFlightFrame {
                frame_id,
                ack_input_seq: header.ack_input_seq.get(),
                host_encode_ts_us: header.host_encode_ts_us.get(),
                has_slice_zero_ts: !is_parity && slice_idx == 0,
                first_recv_ts_us: now_us,
                last_recv_ts_us: now_us,
                first_slice_mono_us: mono_us,
                last_slice_mono_us: mono_us,
                flags: 0,
                total_data_slices: total_data,
                fec_parity_slices: total_parity,
                data_received: 0,
                parity_received: 0,
                data_slices: vec![None; total_data],
                parity_slices: vec![None; total_parity],
            });
            self.in_flight.len() - 1
        };

        let entry = &mut self.in_flight[pos];
        if entry.total_data_slices != total_data || entry.fec_parity_slices != total_parity {
            return None;
        }
        entry.last_recv_ts_us = now_us;
        entry.last_slice_mono_us = mono_us;
        entry.flags |= header.flags & !(VIDEO_FLAG_END_OF_FRAME | VIDEO_FLAG_FEC_PARITY);
        if !is_parity && slice_idx == 0 && !entry.has_slice_zero_ts {
            entry.host_encode_ts_us = header.host_encode_ts_us.get();
            entry.has_slice_zero_ts = true;
        }

        if is_parity {
            if entry.parity_slices[slice_idx].is_none() {
                entry.parity_slices[slice_idx] = Some(payload.to_vec());
                entry.parity_received += 1;
            }
        } else if entry.data_slices[slice_idx].is_none() {
            entry.data_slices[slice_idx] = Some(payload.to_vec());
            entry.data_received += 1;
        }

        let (data, fec_recovered) = if entry.data_received == entry.total_data_slices {
            let total_bytes: usize = entry
                .data_slices
                .iter()
                .filter_map(|s| s.as_ref().map(Vec::len))
                .sum();
            let mut out = Vec::with_capacity(total_bytes);
            for s in entry.data_slices.iter().flatten() {
                out.extend_from_slice(s);
            }
            (out, 0u16)
        } else if entry.fec_parity_slices > 0
            && entry.data_received + entry.parity_received >= entry.total_data_slices
        {
            let (out, rec) = decode_frame_fec(&mut entry.data_slices, &entry.parity_slices)?;
            (out, rec)
        } else {
            return None;
        };

        let completed = self.in_flight.remove(pos);
        if fec_recovered > 0 {
            self.total_fec_recovered_slices += u64::from(fec_recovered);
            self.owd_tracker.record_fec_recovered(fec_recovered);
        }
        let mut contiguous = self.last_frame_id.is_some();
        if let Some(prev) = self.last_frame_id {
            let gap = frame_id.wrapping_sub(prev).saturating_sub(1);
            if gap > 0 {
                self.total_frames_dropped += u64::from(gap);
                self.idr_needed = true;
                contiguous = false;
            }
        }
        let is_idr = (completed.flags & VIDEO_FLAG_IDR) != 0;
        let is_recovery = (completed.flags & VIDEO_FLAG_RECOVERY) != 0;
        // IDR and recovery frames reference nothing / only a host-confirmed clean
        // anchor; every other frame references its immediate predecessor.
        self.chain_clean = if is_idr || (is_recovery && self.seen_idr) {
            true
        } else {
            self.chain_clean && contiguous
        };
        if self.clean_history.len() >= CLEAN_HISTORY {
            self.clean_history.pop_front();
        }
        self.clean_history.push_back((frame_id, self.chain_clean));
        if is_idr || (is_recovery && self.seen_idr) {
            if is_idr {
                self.seen_idr = true;
            }
            self.idr_needed = false;
            self.last_idr_req_ms = None;
            if let Some(start) = self.recovery_episode_start_ms.take() {
                let latency = (self.unwrapped_us / 1_000).saturating_sub(start) as f64;
                self.recovery_latency_ewma_ms = if self.recovery_latency_ewma_ms <= 0.0 {
                    latency
                } else {
                    0.7 * self.recovery_latency_ewma_ms + 0.3 * latency
                };
            }
        } else if !self.seen_idr {
            // Missed the initial IDR (e.g. Frame 0 dropped on cellular startup):
            // request an immediate recovery IDR instead of discarding P-frames until a later drop.
            self.idr_needed = true;
        }
        self.last_frame_id = Some(frame_id);
        self.in_flight.retain(|f| seq_is_newer(f.frame_id, frame_id));

        let completed_mono_us = cellwarp_telemetry::monotonic_us();
        Some(EncodedVideoFrame {
            frame_id: completed.frame_id,
            ack_input_seq: completed.ack_input_seq,
            host_encode_ts_us: completed.host_encode_ts_us,
            client_recv_ts_us: completed.last_recv_ts_us,
            first_slice_mono_us: completed.first_slice_mono_us,
            last_slice_mono_us: completed.last_slice_mono_us,
            completed_mono_us,
            fec_recovered_slices: fec_recovered,
            flags: completed.flags | VIDEO_FLAG_END_OF_FRAME,
            chain_clean: self.chain_clean,
            data,
        })
    }

    /// Build the per-frame feedback datagram for a *successfully decoded* frame.
    ///
    /// Sets [`FEEDBACK_FLAG_REF_CLEAN`] when the frame's reference chain was
    /// intact, which lets the host use it as a recovery anchor. Send one for
    /// every decoded frame (it is 24 bytes); call [`Self::note_decode_error`]
    /// instead when the decoder rejects a frame.
    pub fn build_feedback(
        &self,
        meta: &DecodedFrameMeta,
        request_idr: bool,
    ) -> UplinkFeedbackDatagram {
        let mut flags = if request_idr {
            FEEDBACK_FLAG_REQUEST_IDR
        } else {
            0
        };
        if !request_idr && self.frame_chain_clean(meta.frame_id) {
            flags |= FEEDBACK_FLAG_REF_CLEAN;
        }
        let dropped = self.total_frames_dropped.min(u64::from(u16::MAX)) as u16;
        UplinkFeedbackDatagram::new(
            meta.frame_id,
            meta.ack_input_seq,
            meta.host_encode_ts_us,
            meta.client_recv_ts_us,
            meta.client_decode_ts_us,
            dropped,
            flags,
        )
    }
}

#[cfg(test)]
mod tests {
    use cellwarp_protocol::wire::{VIDEO_FLAG_IDR, VIDEO_FLAG_INTRA_REFRESH};

    use super::*;

    fn mk_hdr(frame_id: u32, slice_idx: u16, total: u16, flags: u8) -> DownlinkVideoSliceHeader {
        DownlinkVideoSliceHeader::new(frame_id, 900 + frame_id, 50_000 + frame_id, slice_idx, total, 0, flags)
    }

    #[test]
    fn reassembles_out_of_order_and_ignores_duplicates() {
        let mut r = FrameReassembler::default();
        assert!(r.push_slice(&mk_hdr(1, 2, 3, VIDEO_FLAG_IDR), b"CCC", 100).is_none());
        // Duplicate slice 2 ignored.
        assert!(r.push_slice(&mk_hdr(1, 2, 3, VIDEO_FLAG_IDR), b"CCC", 105).is_none());
        assert!(r.push_slice(&mk_hdr(1, 0, 3, VIDEO_FLAG_IDR), b"AAA", 110).is_none());

        let frame = r
            .push_slice(&mk_hdr(1, 1, 3, VIDEO_FLAG_IDR), b"BBB", 120)
            .expect("frame 1 complete");
        assert_eq!(frame.frame_id, 1);
        assert_eq!(frame.ack_input_seq, 901);
        assert_eq!(frame.data, b"AAABBBCCC");
        assert_eq!(r.total_frames_dropped(), 0);
    }

    #[test]
    fn newer_frame_completion_evicts_incomplete_older_frame() {
        let mut r = FrameReassembler::default();
        assert!(r.push_slice(&mk_hdr(1, 0, 1, VIDEO_FLAG_IDR), b"F1", 100).is_some());
        // Frame 2 arrives only partially.
        assert!(r
            .push_slice(&mk_hdr(2, 0, 2, VIDEO_FLAG_INTRA_REFRESH), b"F2A", 200)
            .is_none());
        // Frame 3 arrives completely, dropping frame 2.
        let f3 = r
            .push_slice(&mk_hdr(3, 0, 1, VIDEO_FLAG_INTRA_REFRESH), b"F3", 300)
            .unwrap();
        assert_eq!(f3.frame_id, 3);
        assert_eq!(r.total_frames_dropped(), 1);

        // Late slice for dropped frame 2 is ignored.
        assert!(r
            .push_slice(&mk_hdr(2, 1, 2, VIDEO_FLAG_INTRA_REFRESH), b"F2B", 350)
            .is_none());
        assert_eq!(r.total_frames_dropped(), 1);
    }

    #[test]
    fn builds_feedback_datagram_with_drop_count_and_idr_flag() {
        let mut r = FrameReassembler::default();
        let _ = r.push_slice(&mk_hdr(1, 0, 1, 0), b"1", 100);
        let _ = r.push_slice(&mk_hdr(4, 0, 1, 0), b"4", 400); // dropped 2 and 3
        let meta = DecodedFrameMeta {
            frame_id: 4,
            ack_input_seq: 904,
            host_encode_ts_us: 50_004,
            client_recv_ts_us: 400,
            client_decode_ts_us: 450,
            width: 1280,
            height: 720,
            pixel_format: PixelFormat::Nv12,
        };
        let fb = r.build_feedback(&meta, true);
        assert_eq!(fb.frames_dropped.get(), 2);
        assert_eq!(fb.flags, FEEDBACK_FLAG_REQUEST_IDR);
        assert_eq!(fb.ack_frame_id.get(), 4);
    }

    #[test]
    fn reassembler_recovers_lost_slices_using_rs_fec_without_nack() {
        let payload: Vec<u8> = (0..5_123u32).map(|i| (i * 19 % 251) as u8).collect();
        let enc = cellwarp_protocol::fec::encode_frame_fec(&payload, 1140, 2).unwrap();
        let k = enc.data_slices.len() as u16;
        let m = enc.parity_slices.len() as u16;

        let mut r = FrameReassembler::default();
        // Drop data slice 1 and trailing data slice k-1 cleanly!
        for (idx, slice) in enc.data_slices.iter().enumerate() {
            if idx == 1 || idx + 1 == enc.data_slices.len() {
                continue;
            }
            let h = DownlinkVideoSliceHeader::new(10, 50, 1000 + idx as u32 * 500, idx as u16, k, m, VIDEO_FLAG_INTRA_REFRESH);
            assert!(r.push_slice(&h, slice, 20_000 + idx as u32 * 500).is_none());
        }
        // Receive parity slice 0 -> not quite enough yet (2 missing).
        let p0 = DownlinkVideoSliceHeader::new(10, 50, 5000, 0, k, m, VIDEO_FLAG_INTRA_REFRESH | VIDEO_FLAG_FEC_PARITY);
        assert!(r.push_slice(&p0, &enc.parity_slices[0], 25_000).is_none());
        // Receive parity slice 1 -> immediately reconstructs exact original bytes!
        let p1 = DownlinkVideoSliceHeader::new(10, 50, 5500, 1, k, m, VIDEO_FLAG_INTRA_REFRESH | VIDEO_FLAG_FEC_PARITY);
        let recovered = r.push_slice(&p1, &enc.parity_slices[1], 25_500).expect("FEC should complete frame");

        assert_eq!(recovered.data, payload);
        assert_eq!(recovered.fec_recovered_slices, 2);
        assert!(recovered.first_slice_mono_us > 0);
        assert!(recovered.completed_mono_us >= recovered.last_slice_mono_us);
        assert_eq!(r.total_fec_recovered_slices(), 2);
        assert_eq!(r.total_frames_dropped(), 0);
        let net_fb = r.build_network_feedback();
        assert_eq!(net_fb.fec_recovered_slices.get(), 2);
    }

    #[test]
    fn missing_initial_idr_requests_recovery_immediately() {
        let mut r = FrameReassembler::default();
        // Initial Frame 0 is lost and Frame 1 (non-IDR) completes first.
        assert!(r
            .push_slice(&mk_hdr(1, 0, 1, VIDEO_FLAG_INTRA_REFRESH), b"P1", 10_000)
            .is_some());
        let fb1 = r.build_network_feedback();
        assert_ne!(
            fb1.flags & FEEDBACK_NET_FLAG_REQUEST_IDR,
            0,
            "missing initial IDR must request recovery on first feedback"
        );

        // Once a recovery IDR arrives, the request clears cleanly.
        assert!(r
            .push_slice(&mk_hdr(2, 0, 1, VIDEO_FLAG_IDR), b"IDR", 20_000)
            .is_some());
        let fb2 = r.build_network_feedback();
        assert_eq!(fb2.flags & FEEDBACK_NET_FLAG_REQUEST_IDR, 0);
    }

    #[test]
    fn chain_cleanliness_follows_gaps_idr_and_recovery_frames() {
        use cellwarp_protocol::wire::{FEEDBACK_FLAG_REF_CLEAN, VIDEO_FLAG_RECOVERY};
        let meta = |id: u32| DecodedFrameMeta {
            frame_id: id,
            ack_input_seq: 0,
            host_encode_ts_us: 0,
            client_recv_ts_us: 0,
            client_decode_ts_us: 0,
            width: 64,
            height: 64,
            pixel_format: PixelFormat::Nv12,
        };
        let mut r = FrameReassembler::default();
        let f0 = r.push_slice(&mk_hdr(0, 0, 1, VIDEO_FLAG_IDR), b"I", 100).unwrap();
        assert!(f0.chain_clean);
        assert!(r.push_slice(&mk_hdr(1, 0, 1, 0), b"P", 200).unwrap().chain_clean);
        assert_ne!(r.build_feedback(&meta(1), false).flags & FEEDBACK_FLAG_REF_CLEAN, 0);

        // Frame 2 lost: 3 completes after a gap -> dirty, recovery requested.
        let f3 = r.push_slice(&mk_hdr(3, 0, 1, 0), b"P", 300).unwrap();
        assert!(!f3.chain_clean);
        assert_eq!(r.build_feedback(&meta(3), false).flags & FEEDBACK_FLAG_REF_CLEAN, 0);
        assert_ne!(r.build_network_feedback().flags & FEEDBACK_NET_FLAG_REQUEST_IDR, 0);
        assert!(!r.push_slice(&mk_hdr(4, 0, 1, 0), b"P", 400).unwrap().chain_clean);

        // Recovery frame restores the chain and stops further requests.
        let f5 = r.push_slice(&mk_hdr(5, 0, 1, VIDEO_FLAG_RECOVERY), b"R", 500).unwrap();
        assert!(f5.chain_clean);
        assert!(r.push_slice(&mk_hdr(6, 0, 1, 0), b"P", 600).unwrap().chain_clean);
        assert_eq!(r.build_network_feedback().flags & FEEDBACK_NET_FLAG_REQUEST_IDR, 0);
        // Older frame 1 is still remembered as clean; decode errors un-vouch the newest.
        assert!(r.frame_chain_clean(1));
        r.note_decode_error();
        assert!(!r.frame_chain_clean(6));
        assert!(!r.push_slice(&mk_hdr(7, 0, 1, 0), b"P", 700).unwrap().chain_clean);
    }

    #[test]
    fn recovery_requests_wait_for_arriving_keyframe_and_learn_latency() {
        let mut r = FrameReassembler::default();
        let t0 = 1_000_000u32;
        assert!(r.push_slice(&mk_hdr(0, 0, 1, VIDEO_FLAG_IDR), b"I", t0).is_some());
        // Frame 1 lost; frame 2 completes dirty and the first request goes out.
        assert!(!r.push_slice(&mk_hdr(2, 0, 1, 0), b"P", t0 + 33_000).unwrap().chain_clean);
        assert_ne!(r.build_network_feedback().flags & FEEDBACK_NET_FLAG_REQUEST_IDR, 0);
        assert_eq!(r.recovery_request_cooldown_ms(), RECOVERY_REQUEST_COOLDOWN_MS);

        // 300 ms later the first slice of a 3-slice IDR has arrived: don't ask again.
        assert!(r.push_slice(&mk_hdr(3, 0, 3, VIDEO_FLAG_IDR), b"I0", t0 + 333_000).is_none());
        assert_eq!(r.build_network_feedback().flags & FEEDBACK_NET_FLAG_REQUEST_IDR, 0);

        // It completes ~480 ms after the request: the cooldown learns that.
        assert!(r.push_slice(&mk_hdr(3, 1, 3, VIDEO_FLAG_IDR), b"I1", t0 + 420_000).is_none());
        assert!(r.push_slice(&mk_hdr(3, 2, 3, VIDEO_FLAG_IDR), b"I2", t0 + 513_000).unwrap().chain_clean);
        let cd = r.recovery_request_cooldown_ms();
        assert!((560..=640).contains(&cd), "cooldown {cd}");
    }
}
