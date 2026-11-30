//! 16-bit controller state, anti-deadzone mapping, and history deduplication.

use crate::wire::UplinkInputDatagram;

/// Standard Xbox-compatible button bitmask constants packed into [`InputState::buttons`].
pub mod buttons {
    pub const SOUTH: u16 = 1 << 0; // A / Cross
    pub const EAST: u16 = 1 << 1; // B / Circle
    pub const WEST: u16 = 1 << 2; // X / Square
    pub const NORTH: u16 = 1 << 3; // Y / Triangle
    pub const LB: u16 = 1 << 4;
    pub const RB: u16 = 1 << 5;
    pub const SELECT: u16 = 1 << 6;
    pub const START: u16 = 1 << 7;
    pub const HOME: u16 = 1 << 8;
    pub const L3: u16 = 1 << 9;
    pub const R3: u16 = 1 << 10;
    pub const DPAD_UP: u16 = 1 << 11;
    pub const DPAD_DOWN: u16 = 1 << 12;
    pub const DPAD_LEFT: u16 = 1 << 13;
    pub const DPAD_RIGHT: u16 = 1 << 14;
}

/// Full-precision 16-bit analog controller snapshot.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct InputState {
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

/// Anti-deadzone and response curve configuration applied on the host before
/// injecting events into `/dev/uinput`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct AntiDeadzoneConfig {
    /// Target game inner deadzone radius in `[0.0, 0.5]`. Non-zero input outside
    /// `input_noise_floor` is mapped into `[inner_deadzone, 1.0]`.
    pub inner_deadzone: f32,
    /// Optional Hall/TMR sensor noise floor in `[0.0, 0.25]` (default `0.0`).
    pub input_noise_floor: f32,
    /// Power curve exponent in `[0.25, 4.0]` (`1.0` = linear).
    pub response_exponent: f32,
    /// If `true`, apply circular radial scaling preserving exact stick angle.
    pub radial: bool,
}

impl Default for AntiDeadzoneConfig {
    fn default() -> Self {
        Self {
            inner_deadzone: 0.0,
            input_noise_floor: 0.0,
            response_exponent: 1.0,
            radial: true,
        }
    }
}

impl AntiDeadzoneConfig {
    /// Returns `true` when this configuration is a lossless identity transform.
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.inner_deadzone <= 0.0
            && self.input_noise_floor <= 0.0
            && (self.response_exponent - 1.0).abs() <= 1e-6
    }
}

#[inline]
fn round_to_i16(v: f64) -> i16 {
    v.round().clamp(-32768.0, 32767.0) as i16
}

fn map_magnitude(mag: f64, noise_floor: f64, inner_deadzone: f64, exponent: f64) -> f64 {
    if mag <= noise_floor || mag == 0.0 {
        return 0.0;
    }
    if mag >= 1.0 {
        // Preserve full outer square-gate travel continuously at mag == 1.0.
        return mag;
    }
    let span = (1.0 - noise_floor).max(1e-9);
    let t = ((mag - noise_floor) / span).clamp(0.0, 1.0);
    let curved = t.powf(exponent);
    inner_deadzone + (1.0 - inner_deadzone) * curved
}

/// Apply anti-deadzone and response shaping to a signed 16-bit `(x, y)` stick pair.
pub fn apply_anti_deadzone_stick(x: i16, y: i16, cfg: &AntiDeadzoneConfig) -> (i16, i16) {
    if cfg.is_identity() {
        return (x, y);
    }

    let inner = (cfg.inner_deadzone as f64).clamp(0.0, 0.5);
    let noise = (cfg.input_noise_floor as f64).clamp(0.0, 0.25);
    let exp = (cfg.response_exponent as f64).clamp(0.25, 4.0);

    if cfg.radial {
        if x == 0 && y == 0 {
            return (0, 0);
        }
        let fx = (x as f64) / 32767.0;
        let fy = (y as f64) / 32767.0;
        let mag = (fx * fx + fy * fy).sqrt();
        let out_mag = map_magnitude(mag, noise, inner, exp);
        if out_mag == 0.0 {
            return (0, 0);
        }
        let scale = out_mag / mag;
        (
            round_to_i16(fx * scale * 32767.0),
            round_to_i16(fy * scale * 32767.0),
        )
    } else {
        let map_axis = |v: i16| -> i16 {
            if v == 0 {
                return 0;
            }
            let fv = (v as f64) / 32767.0;
            let sign = fv.signum();
            let out_mag = map_magnitude(fv.abs(), noise, inner, exp);
            if out_mag == 0.0 {
                0
            } else {
                round_to_i16(sign * out_mag * 32767.0)
            }
        };
        (map_axis(x), map_axis(y))
    }
}

/// Apply anti-deadzone shaping to both analog sticks of an [`InputState`].
pub fn apply_anti_deadzone_state(state: &InputState, cfg: &AntiDeadzoneConfig) -> InputState {
    if cfg.is_identity() {
        return *state;
    }
    let (lx, ly) = apply_anti_deadzone_stick(state.lx, state.ly, cfg);
    let (rx, ry) = apply_anti_deadzone_stick(state.rx, state.ry, cfg);
    InputState {
        lx,
        ly,
        rx,
        ry,
        ..*state
    }
}

/// Serial number arithmetic comparison (`a > b` modulo `2^32`, RFC 1982).
#[inline]
pub fn seq_is_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// A chronologically ordered controller snapshot extracted by [`InputHistoryDeduplicator`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AppliedInput {
    pub seq_id: u32,
    pub state: InputState,
    /// `true` when this state was reconstructed from a later packet's history buffer.
    pub recovered: bool,
}

/// Cumulative statistics reported by [`InputHistoryDeduplicator`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct InputDeduplicatorStats {
    pub received_datagrams: u64,
    pub applied_snapshots: u64,
    pub recovered_from_history: u64,
    pub duplicates_ignored: u64,
    pub unrecoverable_gaps: u64,
    pub last_applied_seq: u32,
}

/// Reconstructs and deduplicates ordered 16-bit controller snapshots from
/// unreliable datagrams carrying 3-snapshot redundant history.
#[derive(Debug, Default)]
pub struct InputHistoryDeduplicator {
    initialized: bool,
    last_applied_seq: u32,
    stats: InputDeduplicatorStats,
}

impl InputHistoryDeduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> InputDeduplicatorStats {
        self.stats
    }

    /// Process an incoming datagram and return any new snapshots strictly newer
    /// than the previously applied sequence ID, ordered oldest to newest.
    pub fn process(&mut self, datagram: &UplinkInputDatagram) -> Vec<AppliedInput> {
        self.stats.received_datagrams += 1;
        let pkt_seq = datagram.seq_id.get();

        if self.initialized && !seq_is_newer(pkt_seq, self.last_applied_seq) {
            self.stats.duplicates_ignored += 1;
            return Vec::new();
        }

        if self.initialized {
            let oldest_seq = pkt_seq.wrapping_sub(datagram.clamped_history_count() as u32);
            let step = oldest_seq.wrapping_sub(self.last_applied_seq) as i32;
            if step > 1 {
                self.stats.unrecoverable_gaps += 1;
            }
        }

        let mut out = Vec::with_capacity(datagram.clamped_history_count() + 1);
        for (seq_id, state) in datagram.iter_snapshots_oldest_first() {
            if !self.initialized || seq_is_newer(seq_id, self.last_applied_seq) {
                let recovered = seq_id != pkt_seq;
                self.initialized = true;
                self.last_applied_seq = seq_id;
                self.stats.last_applied_seq = seq_id;
                self.stats.applied_snapshots += 1;
                if recovered {
                    self.stats.recovered_from_history += 1;
                }
                out.push(AppliedInput {
                    seq_id,
                    state,
                    recovered,
                });
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_state(seq: u32) -> InputState {
        InputState {
            buttons: (seq & 0x0f) as u16,
            lt: (seq & 0xff) as u8,
            rt: ((seq >> 1) & 0xff) as u8,
            lx: (seq as i16).wrapping_mul(17),
            ly: -(seq as i16).wrapping_mul(13),
            rx: seq as i16,
            ry: -(seq as i16),
        }
    }

    fn mk_datagram(seq: u32, all: &[InputState]) -> UplinkInputDatagram {
        let idx = seq as usize;
        let mut hist = Vec::new();
        for back in 1..=3usize {
            if idx >= back {
                hist.push(all[idx - back]);
            }
        }
        UplinkInputDatagram::new(seq, seq * 4000, all[idx], &hist)
    }

    #[test]
    fn anti_deadzone_identity_and_radial_behavior() {
        let id = AntiDeadzoneConfig::default();
        assert_eq!(apply_anti_deadzone_stick(-32768, 32767, &id), (-32768, 32767));
        assert_eq!(apply_anti_deadzone_stick(0, 0, &id), (0, 0));

        let cfg = AntiDeadzoneConfig {
            inner_deadzone: 0.15,
            input_noise_floor: 0.0,
            response_exponent: 1.0,
            radial: true,
        };
        assert_eq!(apply_anti_deadzone_stick(0, 0, &cfg), (0, 0));

        // 1-LSB micro-adjustment jumps just past the 15% game deadzone while preserving direction.
        let (ox, oy) = apply_anti_deadzone_stick(1, 0, &cfg);
        assert!((4900..=4950).contains(&ox), "unexpected ox={ox}");
        assert_eq!(oy, 0);

        // Angle preservation on a 45-degree diagonal.
        let (dx, dy) = apply_anti_deadzone_stick(2000, 2000, &cfg);
        assert!((dx - dy).abs() <= 1, "dx={dx}, dy={dy}");
        assert!(dx > 2000);

        // Monotonicity along X axis.
        let mut prev = 0;
        for x in [1, 100, 1000, 10_000, 25_000, 32_767] {
            let (ax, _) = apply_anti_deadzone_stick(x, 0, &cfg);
            assert!(ax >= prev, "non-monotonic at {x}: {ax} < {prev}");
            prev = ax;
        }
        assert_eq!(prev, 32767);
    }

    #[test]
    fn deduplicator_recovers_up_to_three_consecutive_drops() {
        let states: Vec<InputState> = (0..=20).map(mk_state).collect();
        let mut dedup = InputHistoryDeduplicator::new();

        // Deliver 1, drop 2..=4, deliver 5 -> recovers 2, 3, 4 cleanly.
        let out1 = dedup.process(&mk_datagram(1, &states));
        assert_eq!(out1.len(), 2); // 0 and 1
        assert_eq!(out1[0].seq_id, 0);
        assert_eq!(out1[1].seq_id, 1);

        let out5 = dedup.process(&mk_datagram(5, &states));
        let seqs: Vec<u32> = out5.iter().map(|i| i.seq_id).collect();
        assert_eq!(seqs, vec![2, 3, 4, 5]);
        assert!(out5[0].recovered && out5[1].recovered && out5[2].recovered);
        assert!(!out5[3].recovered);
        for item in &out5 {
            assert_eq!(item.state, states[item.seq_id as usize]);
        }
        assert_eq!(dedup.stats().unrecoverable_gaps, 0);
        assert_eq!(dedup.stats().recovered_from_history, 4); // seq 0 from pkt 1 + seq 2,3,4
    }

    #[test]
    fn deduplicator_flags_four_packet_gap_and_ignores_reordered_duplicates() {
        let states: Vec<InputState> = (0..=20).map(mk_state).collect();
        let mut dedup = InputHistoryDeduplicator::new();

        dedup.process(&mk_datagram(1, &states));

        // Drop 2, 3, 4, 5 (4 consecutive) -> 6 carries [3, 4, 5, 6], leaving seq 2 unrecoverable.
        let out6 = dedup.process(&mk_datagram(6, &states));
        let seqs: Vec<u32> = out6.iter().map(|i| i.seq_id).collect();
        assert_eq!(seqs, vec![3, 4, 5, 6]);
        assert_eq!(dedup.stats().unrecoverable_gaps, 1);

        // Late arrival of seq 4 and duplicate seq 6 are ignored.
        assert!(dedup.process(&mk_datagram(4, &states)).is_empty());
        assert!(dedup.process(&mk_datagram(6, &states)).is_empty());
        assert_eq!(dedup.stats().duplicates_ignored, 2);
    }

    #[test]
    fn deduplicator_handles_u32_wraparound() {
        let mut dedup = InputHistoryDeduplicator::new();
        let base = u32::MAX - 2;
        let s = |offset: u32| mk_state(offset);

        let p0 = UplinkInputDatagram::new(base, 0, s(0), &[]);
        assert_eq!(dedup.process(&p0).len(), 1);

        // Drop base+1 (MAX-1), base+2 (MAX), base+3 (0); deliver base+4 (1).
        let p4 = UplinkInputDatagram::new(
            base.wrapping_add(4),
            16_000,
            s(4),
            &[s(3), s(2), s(1)],
        );
        let out = dedup.process(&p4);
        let seqs: Vec<u32> = out.iter().map(|x| x.seq_id).collect();
        assert_eq!(
            seqs,
            vec![u32::MAX - 1, u32::MAX, 0, 1],
        );
        assert_eq!(dedup.stats().unrecoverable_gaps, 0);
    }
}
