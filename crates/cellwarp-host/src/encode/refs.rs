//! ACK-driven HEVC reference picture management (Phase 7 "resilient RPS").
//!
//! Without this, every P-frame references only `curr_poc - 1`, so a single
//! unrecoverable slice loss on the client breaks the reference chain until a
//! full IDR (~19 KB on cellular, plus `RTT + IDR cooldown` ≈ 400 ms of stall)
//! arrives. Instead the host keeps a small DPB of:
//!
//! * `prev`      — the frame just encoded (normal P-frames reference it),
//! * `confirmed` — the newest frame the client reported as decoded with an
//!   intact reference chain (`FEEDBACK_FLAG_REF_CLEAN`),
//! * `pending`   — a few periodically designated *anchor candidates* awaiting
//!   that confirmation.
//!
//! Every frame's short-term RPS lists all retained pictures (only the chosen
//! reference with `used_by_curr_pic = 1`), so the client decoder keeps the
//! anchors alive even across frames it received broken. When the client asks
//! for recovery the host emits a small *recovery P-frame* that references the
//! confirmed anchor instead of an IDR, flagged `VIDEO_FLAG_RECOVERY` so the
//! client knows its chain is clean again.
//!
//! The manager is pure bookkeeping (no VAAPI) so it can be unit-tested.

/// What the pipeline asks of the next encoded frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum RefreshRequest {
    /// Normal P-frame (or IDR if the encoder has no references yet).
    #[default]
    None,
    /// Client lost its chain: reference the confirmed anchor if one is usable,
    /// otherwise fall back to an IDR.
    Recover,
    /// Unconditional IDR (resize, explicit `RequestIdr`, new session).
    Idr,
}

/// Maximum pictures kept for reference (`prev` + `confirmed` + pending).
pub const MAX_REF_PICTURES: usize = 5;
/// Reconstructed surfaces the encoder must allocate (refs + the current picture).
pub const DPB_SURFACES: usize = MAX_REF_PICTURES + 1;
/// `sps_max_dec_pic_buffering_minus1` matching [`DPB_SURFACES`].
pub const SPS_MAX_DEC_PIC_BUFFERING_MINUS1: u32 = (DPB_SURFACES - 1) as u32;
/// Pending anchor candidates awaiting client confirmation.
const MAX_PENDING: usize = MAX_REF_PICTURES - 2;
/// Anchors older than this many POCs are not used for recovery (IDR instead).
///
/// Also keeps every RPS delta well inside half of `MaxPicOrderCntLsb` (256) so
/// decoders that skipped many frames still derive the POC MSB correctly.
pub const MAX_ANCHOR_AGE_POC: i32 = 100;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct RefEntry {
    slot: usize,
    poc: i32,
    frame_id: u32,
    is_prev: bool,
    is_pending: bool,
    is_confirmed: bool,
}

impl RefEntry {
    fn retained(&self) -> bool {
        self.is_prev || self.is_pending || self.is_confirmed
    }
}

/// One picture listed in the current frame's short-term RPS.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RpsPicture {
    /// Reconstructed surface slot (`0..DPB_SURFACES`).
    pub slot: usize,
    /// Full (non-wrapped) picture order count.
    pub poc: i32,
    /// `used_by_curr_pic_s0_flag`.
    pub used: bool,
}

/// Encoding plan for the next picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramePlan {
    pub is_idr: bool,
    /// P-frame that references the confirmed anchor after a client-side loss.
    pub is_recovery: bool,
    /// Surface slot that receives this picture's reconstruction.
    pub cur_slot: usize,
    /// Full POC of this picture.
    pub cur_poc: i32,
    /// RPS entries sorted by POC descending (closest first). Exactly one entry
    /// is `used` for P-frames; empty for IDR.
    pub rps: Vec<RpsPicture>,
}

impl FramePlan {
    /// The single picture referenced in `RefPicList0[0]` (P-frames only).
    pub fn reference(&self) -> Option<RpsPicture> {
        self.rps.iter().copied().find(|p| p.used)
    }
}

/// Host-side DPB / anchor bookkeeping. See module docs.
#[derive(Clone, Debug)]
pub struct RefManager {
    entries: Vec<RefEntry>,
    next_poc: i32,
    anchor_interval: i32,
    last_pending_poc: Option<i32>,
    stats: RefStats,
}

/// Counters for diagnostics/traces.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RefStats {
    pub recoveries: u64,
    pub recovery_idr_fallbacks: u64,
    pub anchors_confirmed: u64,
}

impl Default for RefManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RefManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::with_capacity(MAX_REF_PICTURES),
            next_poc: 0,
            anchor_interval: 8,
            last_pending_poc: None,
            stats: RefStats::default(),
        }
    }

    pub fn stats(&self) -> RefStats {
        self.stats
    }

    /// Space anchor candidates so that `MAX_PENDING` of them cover the client
    /// ACK round trip (`ack_latency_frames` ≈ RTT × fps + feedback delay).
    pub fn set_ack_latency_frames(&mut self, ack_latency_frames: u32) {
        let lat = ack_latency_frames.min(240) as i32;
        let pending = MAX_PENDING as i32;
        // `pending - 1` intervals must span the latency so the oldest candidate
        // is still retained when its ACK arrives.
        self.anchor_interval = ((lat + 4) / (pending - 1).max(1)).clamp(3, 30);
    }

    pub fn anchor_interval(&self) -> i32 {
        self.anchor_interval
    }

    /// Whether a recovery request could be served without an IDR right now.
    pub fn has_usable_anchor(&self) -> bool {
        self.usable_anchor().is_some()
    }

    fn usable_anchor(&self) -> Option<RefEntry> {
        let cur = self.next_poc;
        self.entries
            .iter()
            .filter(|e| e.is_confirmed && cur - e.poc <= MAX_ANCHOR_AGE_POC)
            .max_by_key(|e| e.poc)
            .copied()
    }

    fn free_slot(&self) -> usize {
        (0..DPB_SURFACES)
            .find(|s| !self.entries.iter().any(|e| e.slot == *s))
            .expect("DPB invariant: at most MAX_REF_PICTURES retained entries")
    }

    /// Plan the next picture. Must be followed by [`Self::commit`] once the
    /// picture was encoded (or [`Self::abort`] on failure).
    pub fn plan(&mut self, request: RefreshRequest) -> FramePlan {
        let have_prev = self.entries.iter().any(|e| e.is_prev);
        let mut is_idr = !have_prev || request == RefreshRequest::Idr;
        let mut is_recovery = false;
        let mut anchor = None;

        if !is_idr && request == RefreshRequest::Recover {
            match self.usable_anchor() {
                Some(a) => {
                    anchor = Some(a);
                    is_recovery = true;
                }
                None => {
                    self.stats.recovery_idr_fallbacks += 1;
                    is_idr = true;
                }
            }
        }

        if is_idr {
            self.entries.clear();
            self.next_poc = 0;
            self.last_pending_poc = None;
            return FramePlan {
                is_idr: true,
                is_recovery: false,
                cur_slot: 0,
                cur_poc: 0,
                rps: Vec::new(),
            };
        }

        if let Some(a) = anchor {
            // Everything newer than the anchor (prev + pending candidates) may be
            // corrupt on the client; drop it so the RPS only holds clean pictures.
            self.entries.retain(|e| e.frame_id == a.frame_id);
            if let Some(e) = self.entries.first_mut() {
                e.is_prev = false;
                e.is_pending = false;
            }
            self.last_pending_poc = None;
            self.stats.recoveries += 1;
        }

        // Drop anchors that aged out of usefulness to free slots.
        let cur = self.next_poc;
        for e in &mut self.entries {
            if cur - e.poc > MAX_ANCHOR_AGE_POC {
                e.is_pending = false;
                e.is_confirmed = false;
            }
        }
        self.entries.retain(RefEntry::retained);

        let ref_poc = match anchor {
            Some(a) => a.poc,
            None => self
                .entries
                .iter()
                .find(|e| e.is_prev)
                .map(|e| e.poc)
                .expect("have_prev checked"),
        };
        let mut rps: Vec<RpsPicture> = self
            .entries
            .iter()
            .map(|e| RpsPicture {
                slot: e.slot,
                poc: e.poc,
                used: e.poc == ref_poc,
            })
            .collect();
        rps.sort_by_key(|p| std::cmp::Reverse(p.poc));

        FramePlan {
            is_idr: false,
            is_recovery,
            cur_slot: self.free_slot(),
            cur_poc: cur,
            rps,
        }
    }

    /// Record the encoded picture `plan` under client-visible `frame_id`.
    pub fn commit(&mut self, plan: &FramePlan, frame_id: u32) {
        for e in &mut self.entries {
            e.is_prev = false;
        }
        self.entries.retain(RefEntry::retained);

        let designate = plan.is_idr
            || plan.is_recovery
            || self
                .last_pending_poc
                .is_none_or(|p| plan.cur_poc - p >= self.anchor_interval);
        let mut entry = RefEntry {
            slot: plan.cur_slot,
            poc: plan.cur_poc,
            frame_id,
            is_prev: true,
            is_pending: false,
            is_confirmed: false,
        };
        if designate {
            let pending = self.entries.iter().filter(|e| e.is_pending).count();
            if pending >= MAX_PENDING {
                // Evict the oldest candidate that was never confirmed.
                if let Some(oldest) = self
                    .entries
                    .iter_mut()
                    .filter(|e| e.is_pending)
                    .min_by_key(|e| e.poc)
                {
                    oldest.is_pending = false;
                }
                self.entries.retain(RefEntry::retained);
            }
            entry.is_pending = true;
            self.last_pending_poc = Some(plan.cur_poc);
        }
        self.entries.push(entry);
        debug_assert!(self.entries.len() <= MAX_REF_PICTURES);
        self.next_poc = plan.cur_poc + 1;
    }

    /// Encoding failed: nothing changes (the planned slot stays free).
    pub fn abort(&mut self, _plan: &FramePlan) {}

    /// The client decoded `frame_id` with an intact reference chain.
    pub fn on_clean_ack(&mut self, frame_id: u32) {
        let Some(acked_poc) = self
            .entries
            .iter()
            .find(|e| e.frame_id == frame_id && e.is_pending)
            .map(|e| e.poc)
        else {
            return;
        };
        let newest_confirmed = self
            .entries
            .iter()
            .filter(|e| e.is_confirmed)
            .map(|e| e.poc)
            .max();
        if newest_confirmed.is_some_and(|p| p >= acked_poc) {
            return;
        }
        for e in &mut self.entries {
            if e.poc == acked_poc {
                e.is_pending = false;
                e.is_confirmed = true;
            } else if e.poc < acked_poc {
                // Older anchors and candidates are superseded.
                e.is_pending = false;
                e.is_confirmed = false;
            }
        }
        self.entries.retain(RefEntry::retained);
        self.stats.anchors_confirmed += 1;
    }

    /// Number of retained reference pictures (for tests/diagnostics).
    pub fn retained_len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(m: &mut RefManager, req: RefreshRequest, fid: u32) -> FramePlan {
        let p = m.plan(req);
        m.commit(&p, fid);
        p
    }

    fn assert_valid(p: &FramePlan) {
        let slots: std::collections::HashSet<_> = p.rps.iter().map(|r| r.slot).collect();
        assert_eq!(slots.len(), p.rps.len(), "duplicate slot in RPS");
        assert!(!slots.contains(&p.cur_slot), "current slot aliases a reference");
        assert!(p.rps.len() <= MAX_REF_PICTURES);
        for w in p.rps.windows(2) {
            assert!(w[0].poc > w[1].poc, "RPS must be POC-descending");
        }
        for r in &p.rps {
            assert!(r.poc < p.cur_poc);
        }
        if p.is_idr {
            assert!(p.rps.is_empty());
        } else {
            assert_eq!(p.rps.iter().filter(|r| r.used).count(), 1);
        }
    }

    #[test]
    fn first_frame_is_idr_then_p_frames_reference_prev() {
        let mut m = RefManager::new();
        let p0 = encode(&mut m, RefreshRequest::None, 100);
        assert!(p0.is_idr);
        for fid in 101..140 {
            let p = encode(&mut m, RefreshRequest::None, fid);
            assert_valid(&p);
            assert!(!p.is_idr && !p.is_recovery);
            assert_eq!(p.reference().unwrap().poc, p.cur_poc - 1);
        }
    }

    #[test]
    fn recovery_without_confirmed_anchor_falls_back_to_idr() {
        let mut m = RefManager::new();
        for fid in 0..10 {
            encode(&mut m, RefreshRequest::None, fid);
        }
        let p = encode(&mut m, RefreshRequest::Recover, 10);
        assert!(p.is_idr);
        assert_eq!(m.stats().recovery_idr_fallbacks, 1);
    }

    #[test]
    fn recovery_references_newest_confirmed_anchor() {
        let mut m = RefManager::new();
        m.set_ack_latency_frames(14);
        let mut anchors = Vec::new();
        for fid in 0..40u32 {
            let p = encode(&mut m, RefreshRequest::None, fid);
            assert_valid(&p);
            // Simulate ACKs arriving 14 frames late for every frame (client acks all clean frames).
            if fid >= 14 {
                m.on_clean_ack(fid - 14);
            }
            if p.is_idr || fid % m.anchor_interval() as u32 == 0 {
                anchors.push(fid);
            }
        }
        assert!(m.stats().anchors_confirmed >= 2, "{:?}", m.stats());
        let p = encode(&mut m, RefreshRequest::Recover, 40);
        assert_valid(&p);
        assert!(p.is_recovery && !p.is_idr);
        let r = p.reference().unwrap();
        assert!(p.cur_poc - r.poc <= 14 + m.anchor_interval(), "anchor too old: {}", p.cur_poc - r.poc);
        // After recovery only the anchor remains in the RPS.
        assert_eq!(p.rps.len(), 1);
        // Next frame references the recovery frame normally.
        let n = encode(&mut m, RefreshRequest::None, 41);
        assert_valid(&n);
        assert_eq!(n.reference().unwrap().poc, p.cur_poc);
    }

    #[test]
    fn candidates_survive_ack_latency_at_cellular_rtt() {
        // 230 ms RTT at 60 fps + ~3 frames of feedback cadence.
        for latency in [2u32, 8, 17, 30, 60] {
            let mut m = RefManager::new();
            m.set_ack_latency_frames(latency);
            for fid in 0..200u32 {
                let p = encode(&mut m, RefreshRequest::None, fid);
                assert_valid(&p);
                if fid >= latency {
                    m.on_clean_ack(fid - latency);
                }
            }
            assert!(m.has_usable_anchor(), "no anchor confirmed at latency {latency}");
        }
    }

    #[test]
    fn acks_for_unknown_or_old_frames_are_ignored() {
        let mut m = RefManager::new();
        for fid in 0..30 {
            encode(&mut m, RefreshRequest::None, fid);
        }
        m.on_clean_ack(9999);
        m.on_clean_ack(3);
        assert!(m.retained_len() <= MAX_REF_PICTURES);
    }

    #[test]
    fn stale_anchor_is_not_used() {
        let mut m = RefManager::new();
        encode(&mut m, RefreshRequest::None, 0);
        m.on_clean_ack(0);
        assert!(m.has_usable_anchor());
        for fid in 1..=(MAX_ANCHOR_AGE_POC as u32 + 2) {
            let p = encode(&mut m, RefreshRequest::None, fid);
            assert_valid(&p);
        }
        let p = encode(&mut m, RefreshRequest::Recover, 500);
        assert!(p.is_idr);
    }

    #[test]
    fn repeated_recoveries_and_losses_keep_invariants() {
        let mut m = RefManager::new();
        m.set_ack_latency_frames(10);
        let mut lost_until = 0u32;
        for fid in 0..600u32 {
            let req = if fid % 37 == 0 && fid > 0 {
                lost_until = fid + 12;
                RefreshRequest::Recover
            } else {
                RefreshRequest::None
            };
            let p = encode(&mut m, req, fid);
            assert_valid(&p);
            if fid >= 10 && !(fid - 10 > lost_until.saturating_sub(12) && fid - 10 < lost_until) {
                m.on_clean_ack(fid - 10);
            }
        }
        assert!(m.stats().recoveries > 5, "{:?}", m.stats());
    }
}
