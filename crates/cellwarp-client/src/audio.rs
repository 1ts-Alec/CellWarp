//! Cross-platform Opus audio decoder traits and adaptive cellular jitter buffer
//! supporting in-band FEC lookahead recovery, PLC, and silence keepalives.

use std::collections::BTreeMap;

use cellwarp_protocol::control::AudioStreamConfig;
use cellwarp_protocol::input::seq_is_newer;
use cellwarp_protocol::wire::{DownlinkAudioHeader, AUDIO_FLAG_SILENCE};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AudioDecodeError {
    #[error("audio decoder init error: {0}")]
    Init(String),

    #[error("audio decode error: {0}")]
    Decode(String),
}

#[derive(Debug, Error)]
pub enum AudioOutputError {
    #[error("audio device init error: {0}")]
    Init(String),

    #[error("audio playback error: {0}")]
    Playback(String),
}

/// Platform audio decoder abstraction (`libopus` on Linux, Apple `AVAudioConverter`/`libopus` on iOS).
pub trait AudioDecoder: Send {
    fn configure(&mut self, cfg: &AudioStreamConfig) -> Result<(), AudioDecodeError>;

    /// Decode an Opus packet (`decode_fec = true` recovers the immediately preceding lost frame
    /// using Opus in-band LBRR/FEC if present).
    fn decode_packet(
        &mut self,
        payload: &[u8],
        decode_fec: bool,
    ) -> Result<Vec<f32>, AudioDecodeError>;

    /// Generate Packet Loss Concealment samples for a missing frame when no lookahead packet is buffered.
    fn decode_plc(&mut self) -> Result<Vec<f32>, AudioDecodeError>;
}

/// Playout output returned by [`AudioJitterBuffer`] on each 20 ms playout tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioPlayoutAction {
    DecodePacket(Vec<u8>),
    DecodeInBandFec(Vec<u8>),
    PacketLossConcealment { frame_samples: u16 },
    Silence { frame_samples: u16 },
}

/// Cumulative audio transport & recovery telemetry.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioJitterStats {
    pub packets_received: u64,
    pub silence_keepalives: u64,
    pub fec_recovered: u64,
    pub plc_frames: u64,
    pub packets_dropped_late: u64,
    /// Underruns: the next packet hadn't arrived yet, so a concealment frame
    /// was inserted and playout waited for it (adds 20 ms of buffering).
    pub underruns: u64,
    /// Frames skipped to bring an over-full buffer back to its target depth.
    pub frames_skipped: u64,
    /// Current adaptive playout depth target, in frames.
    pub target_depth_frames: u32,
}

#[derive(Clone, Debug)]
struct BufferedAudioPacket {
    flags: u8,
    frame_samples: u16,
    payload: Vec<u8>,
}

/// Pops without an underrun before the target depth steps back down (10 s).
const TARGET_DECAY_POPS: u32 = 500;
/// Pops the queue must stay above target + [`DRAIN_SLACK_FRAMES`] before one
/// frame is skipped to shed the extra latency (1 s).
const DRAIN_AFTER_POPS: u32 = 50;
const DRAIN_SLACK_FRAMES: usize = 2;
/// Consecutive underrun stalls before playout assumes the host went quiet.
const MAX_UNDERRUN_STALLS: u16 = 6;

/// Adaptive cellular audio jitter buffer with in-band FEC lookahead and intentional silence handling.
///
/// A missing packet is treated two ways. If later packets have arrived it was
/// lost: conceal it (or recover it from the next packet) and move on. If
/// nothing newer has arrived the network is just late: conceal one frame but
/// keep waiting for that packet, so a jitter spike costs one concealed frame
/// and adds buffering instead of discarding the late audio. Each underrun
/// raises the target depth; it decays after 10 s without one, and an
/// over-full buffer sheds a frame to give the latency back.
#[derive(Debug)]
pub struct AudioJitterBuffer {
    base_depth_frames: usize,
    target_depth_frames: usize,
    max_depth_frames: usize,
    frame_samples: u16,
    next_play_seq: Option<u32>,
    started_playout: bool,
    in_silence: bool,
    consecutive_missing: u16,
    pops_since_underrun: u32,
    pops_over_target: u32,
    queue: BTreeMap<u32, BufferedAudioPacket>,
    stats: AudioJitterStats,
}

impl Default for AudioJitterBuffer {
    fn default() -> Self {
        Self::new(2, 12, 960)
    }
}

impl AudioJitterBuffer {
    pub fn new(target_depth_frames: usize, max_depth_frames: usize, frame_samples: u16) -> Self {
        let max_depth_frames = max_depth_frames.max(4);
        let target = target_depth_frames.clamp(1, max_depth_frames / 2);
        Self {
            base_depth_frames: target,
            target_depth_frames: target,
            max_depth_frames,
            frame_samples: frame_samples.max(120),
            next_play_seq: None,
            started_playout: false,
            in_silence: false,
            consecutive_missing: 0,
            pops_since_underrun: 0,
            pops_over_target: 0,
            queue: BTreeMap::new(),
            stats: AudioJitterStats::default(),
        }
    }

    pub fn stats(&self) -> AudioJitterStats {
        AudioJitterStats {
            target_depth_frames: self.target_depth_frames as u32,
            ..self.stats
        }
    }

    /// Raise the target after an underrun; decay it, and shed latency the
    /// buffer no longer needs, once the link has been steady.
    fn adapt_depth(&mut self, underrun: bool) {
        if underrun {
            self.pops_since_underrun = 0;
            self.target_depth_frames = (self.target_depth_frames + 1).min(self.max_depth_frames / 2);
            return;
        }
        self.pops_since_underrun = self.pops_since_underrun.saturating_add(1);
        if self.pops_since_underrun >= TARGET_DECAY_POPS && self.target_depth_frames > self.base_depth_frames {
            self.target_depth_frames -= 1;
            self.pops_since_underrun = 0;
        }
    }

    /// Skip one buffered frame when the queue has sat well above target for a
    /// while (a burst after a stall); prefers dropping a silent frame.
    fn maybe_drain(&mut self) {
        if self.queue.len() > self.target_depth_frames + DRAIN_SLACK_FRAMES {
            self.pops_over_target += 1;
        } else {
            self.pops_over_target = 0;
            return;
        }
        if self.pops_over_target < DRAIN_AFTER_POPS {
            return;
        }
        self.pops_over_target = 0;
        let Some(next) = self.next_play_seq else { return };
        if self.queue.remove(&next).is_some() {
            self.next_play_seq = Some(next.wrapping_add(1));
            self.stats.frames_skipped += 1;
        }
    }

    /// Samples per channel in one playout step.
    pub fn frame_samples(&self) -> u16 {
        self.frame_samples
    }

    /// Enqueue an incoming [`DownlinkAudioHeader`] + payload datagram.
    pub fn push_packet(&mut self, hdr: &DownlinkAudioHeader, payload: &[u8]) {
        let seq = hdr.seq_id.get();
        if let Some(next_seq) = self.next_play_seq {
            if self.started_playout && seq != next_seq && !seq_is_newer(seq, next_seq) {
                self.stats.packets_dropped_late += 1;
                return;
            }
        } else {
            self.next_play_seq = Some(seq);
        }

        if (hdr.flags & AUDIO_FLAG_SILENCE) != 0 {
            self.stats.silence_keepalives += 1;
        } else {
            self.stats.packets_received += 1;
        }

        self.queue.insert(
            seq,
            BufferedAudioPacket {
                flags: hdr.flags,
                frame_samples: hdr.frame_samples.get().max(120),
                payload: payload.to_vec(),
            },
        );

        while self.queue.len() > self.max_depth_frames {
            if let Some((&oldest_seq, _)) = self.queue.iter().next() {
                self.queue.remove(&oldest_seq);
                if self
                    .next_play_seq
                    .is_some_and(|n| oldest_seq == n || seq_is_newer(oldest_seq, n))
                {
                    self.next_play_seq = Some(oldest_seq.wrapping_add(1));
                }
            }
        }
    }

    /// Pop the next 20 ms playout action, returning `None` until initial jitter buffer
    /// fill (`target_depth_frames`) is reached.
    pub fn pop_next_action(&mut self) -> Option<AudioPlayoutAction> {
        self.next_play_seq?;
        if !self.started_playout {
            if self.queue.len() < self.target_depth_frames {
                return None;
            }
            self.started_playout = true;
        }
        self.maybe_drain();
        let mut next_seq = self.next_play_seq?;

        // Handle intentional silence intervals cleanly: skip PLC noise when queue momentarily drains
        // during host silence suppression, and snap forward cleanly to the next buffered sequence.
        if let Some(pkt) = self.queue.remove(&next_seq) {
            self.next_play_seq = Some(next_seq.wrapping_add(1));
            self.consecutive_missing = 0;
            if (pkt.flags & AUDIO_FLAG_SILENCE) != 0 || pkt.payload.is_empty() {
                self.in_silence = true;
                return Some(AudioPlayoutAction::Silence {
                    frame_samples: pkt.frame_samples,
                });
            }
            self.in_silence = false;
            self.adapt_depth(false);
            return Some(AudioPlayoutAction::DecodePacket(pkt.payload));
        }

        // Exact `next_seq` is missing. Check if silence mode explains the pause cleanly.
        if self.in_silence {
            if let Some((&avail_seq, pkt)) = self.queue.iter().next() {
                if (pkt.flags & AUDIO_FLAG_SILENCE) != 0 {
                    // Consume silence keepalive cleanly without PLC.
                    let pkt = self.queue.remove(&avail_seq).unwrap();
                    self.next_play_seq = Some(avail_seq.wrapping_add(1));
                    return Some(AudioPlayoutAction::Silence {
                        frame_samples: pkt.frame_samples,
                    });
                }
                // Sound resumed cleanly right after silence gap -> snap playout pointer!
                let pkt = self.queue.remove(&avail_seq).unwrap();
                self.next_play_seq = Some(avail_seq.wrapping_add(1));
                self.in_silence = false;
                return Some(AudioPlayoutAction::DecodePacket(pkt.payload));
            }
            return Some(AudioPlayoutAction::Silence {
                frame_samples: self.frame_samples,
            });
        }

        // Active audio packet loss! Look ahead to `next_seq + 1` for Opus in-band FEC recovery.
        let lookahead_seq = next_seq.wrapping_add(1);
        if let Some(next_pkt) = self.queue.get(&lookahead_seq) {
            if (next_pkt.flags & AUDIO_FLAG_SILENCE) == 0 && !next_pkt.payload.is_empty() {
                let payload = next_pkt.payload.clone();
                self.next_play_seq = Some(lookahead_seq);
                self.stats.fec_recovered += 1;
                self.consecutive_missing = 0;
                return Some(AudioPlayoutAction::DecodeInBandFec(payload));
            } else {
                // Next packet is intentional silence; switch directly to silence mode cleanly.
                let pkt = self.queue.remove(&lookahead_seq).unwrap();
                self.next_play_seq = Some(lookahead_seq.wrapping_add(1));
                self.in_silence = true;
                return Some(AudioPlayoutAction::Silence {
                    frame_samples: pkt.frame_samples,
                });
            }
        }

        // Neither `next_seq` nor `next_seq + 1` has arrived yet.
        self.consecutive_missing = self.consecutive_missing.saturating_add(1);
        if self.queue.is_empty() {
            // Nothing newer either: the link is late, not lossy. Conceal one
            // frame and keep waiting for `next_seq` (it still plays when it
            // lands), unless the stall runs long enough to mean the host
            // stopped sending.
            if self.consecutive_missing > MAX_UNDERRUN_STALLS {
                self.in_silence = true;
                return Some(AudioPlayoutAction::Silence {
                    frame_samples: self.frame_samples,
                });
            }
            self.stats.underruns += 1;
            self.stats.plc_frames += 1;
            self.adapt_depth(true);
            return Some(AudioPlayoutAction::PacketLossConcealment {
                frame_samples: self.frame_samples,
            });
        }

        // Newer packets are queued, so `next_seq` was lost: conceal and advance.
        next_seq = next_seq.wrapping_add(1);
        self.next_play_seq = Some(next_seq);
        self.stats.plc_frames += 1;
        Some(AudioPlayoutAction::PacketLossConcealment {
            frame_samples: self.frame_samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_buffer_uses_inband_fec_and_silence_keepalive() {
        let mut jb = AudioJitterBuffer::new(2, 12, 960);

        // Enqueue seq 1 and seq 3 (skip seq 2 -> dropped).
        let h1 = DownlinkAudioHeader::new(1, 1000, 48, 2, 960, 3, 0);
        let h3 = DownlinkAudioHeader::new(3, 41_000, 48, 2, 960, 3, 0);
        jb.push_packet(&h1, b"AA1");
        assert!(jb.pop_next_action().is_none()); // waiting to reach target_depth=2
        jb.push_packet(&h3, b"CC3");

        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(b"AA1".to_vec())));
        // Missing seq 2 triggers in-band FEC using seq 3 payload, while leaving seq 3 for next tick.
        assert_eq!(
            jb.pop_next_action(),
            Some(AudioPlayoutAction::DecodeInBandFec(b"CC3".to_vec()))
        );
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(b"CC3".to_vec())));

        // Silence keepalive transitions cleanly without triggering PLC.
        let h4 = DownlinkAudioHeader::new(4, 240_000, 48, 2, 960, 0, AUDIO_FLAG_SILENCE);
        jb.push_packet(&h4, &[]);
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::Silence { frame_samples: 960 }));
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::Silence { frame_samples: 960 }));
        assert_eq!(jb.stats().plc_frames, 0);
        assert_eq!(jb.stats().fec_recovered, 1);
    }

    fn audio(seq: u32) -> (DownlinkAudioHeader, Vec<u8>) {
        (DownlinkAudioHeader::new(seq, seq * 20_000, 48, 2, 960, 3, 0), vec![seq as u8; 3])
    }

    #[test]
    fn late_packet_after_underrun_still_plays_and_raises_target() {
        let mut jb = AudioJitterBuffer::new(2, 12, 960);
        for seq in 1..=2 {
            let (h, p) = audio(seq);
            jb.push_packet(&h, &p);
        }
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(vec![1; 3])));
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(vec![2; 3])));
        // Seq 3 is late: one concealed frame, and playout keeps waiting for it.
        assert_eq!(
            jb.pop_next_action(),
            Some(AudioPlayoutAction::PacketLossConcealment { frame_samples: 960 })
        );
        let (h, p) = audio(3);
        jb.push_packet(&h, &p);
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(vec![3; 3])));
        let st = jb.stats();
        assert_eq!((st.underruns, st.packets_dropped_late, st.target_depth_frames), (1, 0, 3));
    }

    #[test]
    fn lost_packet_with_newer_queued_is_skipped() {
        let mut jb = AudioJitterBuffer::new(1, 12, 960);
        for seq in [1, 4] {
            let (h, p) = audio(seq);
            jb.push_packet(&h, &p);
        }
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(vec![1; 3])));
        // 2 and 3 lost, 4 queued: conceal 2 and move on, then FEC-recover 3 from 4.
        assert_eq!(
            jb.pop_next_action(),
            Some(AudioPlayoutAction::PacketLossConcealment { frame_samples: 960 })
        );
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodeInBandFec(vec![4; 3])));
        assert_eq!(jb.pop_next_action(), Some(AudioPlayoutAction::DecodePacket(vec![4; 3])));
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn target_decays_and_overfull_buffer_sheds_a_frame() {
        let mut jb = AudioJitterBuffer::new(2, 12, 960);
        let mut seq = 1;
        let push = |jb: &mut AudioJitterBuffer, seq: u32| {
            let (h, p) = audio(seq);
            jb.push_packet(&h, &p);
        };
        // Fill to 8 frames (target 2 + slack 2 exceeded) and keep it there.
        for _ in 0..8 {
            push(&mut jb, seq);
            seq += 1;
        }
        for _ in 0..(DRAIN_AFTER_POPS + 2) {
            push(&mut jb, seq);
            seq += 1;
            jb.pop_next_action();
        }
        assert_eq!(jb.stats().frames_skipped, 1);

        // An underrun raises the target; 10 s of clean playout lowers it again.
        while jb.pop_next_action() != Some(AudioPlayoutAction::PacketLossConcealment { frame_samples: 960 }) {}
        assert_eq!(jb.stats().target_depth_frames, 3);
        for _ in 0..TARGET_DECAY_POPS + 1 {
            push(&mut jb, seq);
            seq += 1;
            jb.pop_next_action();
        }
        assert_eq!(jb.stats().target_depth_frames, 2);
    }
}
