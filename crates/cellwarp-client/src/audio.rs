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
}

#[derive(Clone, Debug)]
struct BufferedAudioPacket {
    flags: u8,
    frame_samples: u16,
    payload: Vec<u8>,
}

/// Adaptive cellular audio jitter buffer with in-band FEC lookahead and intentional silence handling.
#[derive(Debug)]
pub struct AudioJitterBuffer {
    target_depth_frames: usize,
    max_depth_frames: usize,
    frame_samples: u16,
    next_play_seq: Option<u32>,
    started_playout: bool,
    in_silence: bool,
    consecutive_missing: u16,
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
        Self {
            target_depth_frames: target_depth_frames.max(1),
            max_depth_frames: max_depth_frames.max(4),
            frame_samples: frame_samples.max(120),
            next_play_seq: None,
            started_playout: false,
            in_silence: false,
            consecutive_missing: 0,
            queue: BTreeMap::new(),
            stats: AudioJitterStats::default(),
        }
    }

    pub fn stats(&self) -> AudioJitterStats {
        self.stats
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
        let mut next_seq = self.next_play_seq?;
        if !self.started_playout {
            if self.queue.len() < self.target_depth_frames {
                return None;
            }
            self.started_playout = true;
        }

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

        // Neither `next_seq` nor `next_seq + 1` has arrived yet -> run PLC up to a small streak,
        // or snap if queue stalled on an idle gap / late sequence jump.
        self.consecutive_missing = self.consecutive_missing.saturating_add(1);
        if self.consecutive_missing > 6 && self.queue.is_empty() {
            self.in_silence = true;
            return Some(AudioPlayoutAction::Silence {
                frame_samples: self.frame_samples,
            });
        }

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
}
