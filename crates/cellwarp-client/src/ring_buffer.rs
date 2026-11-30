//! Bounded local input ring buffer storing 500–1000 Hz controller samples
//! indexed by local sample counter and stamped uplink `seq_id`.

use std::collections::VecDeque;

use cellwarp_protocol::input::InputState;

/// Default ring buffer capacity (~2 seconds at 1000 Hz).
pub const DEFAULT_RING_CAPACITY: usize = 2048;

/// Single local controller snapshot stored in [`InputRingBuffer`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LocalInputSample {
    pub sample_idx: u64,
    pub uplink_seq_id: Option<u32>,
    pub timestamp_us: u32,
    pub state: InputState,
}

/// Bounded circular buffer of high-rate local controller samples.
#[derive(Debug)]
pub struct InputRingBuffer {
    slots: Vec<Option<LocalInputSample>>,
    capacity: usize,
    next_sample_idx: u64,
    seq_map: VecDeque<(u32, u64)>,
}

impl Default for InputRingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_RING_CAPACITY)
    }
}

impl InputRingBuffer {
    /// Allocate a ring buffer holding up to `capacity` recent local samples.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(16);
        Self {
            slots: vec![None; cap],
            capacity: cap,
            next_sample_idx: 0,
            seq_map: VecDeque::with_capacity(cap),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Record a new local sample (called at 500–1000 Hz).
    pub fn push_local(&mut self, timestamp_us: u32, state: InputState) -> u64 {
        let sample_idx = self.next_sample_idx;
        let slot_idx = (sample_idx as usize) % self.capacity;
        self.slots[slot_idx] = Some(LocalInputSample {
            sample_idx,
            uplink_seq_id: None,
            timestamp_us,
            state,
        });
        self.next_sample_idx += 1;
        sample_idx
    }

    /// Return the most recently pushed local sample, if any.
    pub fn latest(&self) -> Option<LocalInputSample> {
        let last_idx = self.next_sample_idx.checked_sub(1)?;
        self.slots[(last_idx as usize) % self.capacity]
    }

    /// Stamp the latest local sample with an uplink `seq_id` and return it for transmission.
    pub fn stamp_uplink_seq(&mut self, uplink_seq_id: u32) -> Option<LocalInputSample> {
        let last_idx = self.next_sample_idx.checked_sub(1)?;
        let slot_idx = (last_idx as usize) % self.capacity;
        let sample = self.slots[slot_idx].as_mut()?;
        if sample.uplink_seq_id.is_none() {
            sample.uplink_seq_id = Some(uplink_seq_id);
        }
        let stamped = *sample;

        if self.seq_map.len() == self.capacity {
            self.seq_map.pop_front();
        }
        self.seq_map.push_back((uplink_seq_id, stamped.sample_idx));
        Some(stamped)
    }

    /// Look up the local sample associated with `uplink_seq_id`, if still in the ring.
    pub fn get_by_uplink_seq(&self, uplink_seq_id: u32) -> Option<LocalInputSample> {
        let &(_, sample_idx) = self
            .seq_map
            .iter()
            .rev()
            .find(|&&(seq, _)| seq == uplink_seq_id)?;
        let slot = self.slots[(sample_idx as usize) % self.capacity]?;
        if slot.sample_idx == sample_idx {
            Some(slot)
        } else {
            None
        }
    }

    /// Return all resident local samples captured strictly after `ack_input_seq`,
    /// ordered from oldest to newest (used for client-side right-stick integration).
    pub fn samples_since_ack(&self, ack_input_seq: u32) -> Vec<LocalInputSample> {
        let Some(anchor) = self.get_by_uplink_seq(ack_input_seq) else {
            return Vec::new();
        };
        let newest_idx = match self.next_sample_idx.checked_sub(1) {
            Some(idx) => idx,
            None => return Vec::new(),
        };
        if newest_idx <= anchor.sample_idx {
            return Vec::new();
        }

        let earliest_resident = self.next_sample_idx.saturating_sub(self.capacity as u64);
        let start = (anchor.sample_idx + 1).max(earliest_resident);
        let mut out = Vec::with_capacity((newest_idx - start + 1) as usize);
        for idx in start..=newest_idx {
            if let Some(sample) = self.slots[(idx as usize) % self.capacity] {
                if sample.sample_idx == idx {
                    out.push(sample);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_stamps_and_queries_since_ack() {
        let mut ring = InputRingBuffer::new(32);
        assert!(ring.latest().is_none());

        for i in 0..10 {
            let state = InputState {
                rx: i as i16 * 100,
                ..Default::default()
            };
            ring.push_local(i * 1000, state);
            if i == 3 {
                let s = ring.stamp_uplink_seq(1).unwrap();
                assert_eq!(s.sample_idx, 3);
            }
            if i == 7 {
                ring.stamp_uplink_seq(2).unwrap();
            }
        }

        assert_eq!(ring.get_by_uplink_seq(1).unwrap().state.rx, 300);
        let since_ack = ring.samples_since_ack(1);
        let rx_vals: Vec<i16> = since_ack.iter().map(|s| s.state.rx).collect();
        assert_eq!(rx_vals, vec![400, 500, 600, 700, 800, 900]);
    }

    #[test]
    fn ring_buffer_evicts_cleanly_past_capacity() {
        let mut ring = InputRingBuffer::new(16);
        for i in 0..40 {
            ring.push_local(
                i * 1000,
                InputState {
                    lx: i as i16,
                    ..Default::default()
                },
            );
            if i == 2 {
                ring.stamp_uplink_seq(10).unwrap();
            }
            if i == 35 {
                ring.stamp_uplink_seq(20).unwrap();
            }
        }

        assert!(ring.get_by_uplink_seq(10).is_none());
        let s20 = ring.get_by_uplink_seq(20).unwrap();
        assert_eq!(s20.state.lx, 35);
        assert_eq!(ring.samples_since_ack(20).len(), 4); // 36, 37, 38, 39
    }
}
