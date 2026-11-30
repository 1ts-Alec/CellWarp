//! 125/250 Hz uplink input transmitter bundling the current 16-bit snapshot
//! plus the previous 3 snapshots in every datagram.

use bytes::Bytes;
use cellwarp_protocol::input::InputState;
use cellwarp_protocol::wire::{UplinkInputDatagram, MAX_INPUT_HISTORY};

/// Builds sequential [`UplinkInputDatagram`] packets with rolling 3-snapshot history.
#[derive(Debug)]
pub struct InputTransmitter {
    next_seq_id: u32,
    history: [InputState; MAX_INPUT_HISTORY],
    history_len: usize,
}

impl Default for InputTransmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputTransmitter {
    pub fn new() -> Self {
        Self {
            next_seq_id: 1,
            history: [InputState::default(); MAX_INPUT_HISTORY],
            history_len: 0,
        }
    }

    /// Sequence ID that will be assigned to the next outgoing datagram.
    pub fn next_seq_id(&self) -> u32 {
        self.next_seq_id
    }

    /// Construct the next [`UplinkInputDatagram`] and advance the rolling history window.
    pub fn build_datagram(&mut self, client_time_us: u32, state: InputState) -> UplinkInputDatagram {
        let seq_id = self.next_seq_id;
        self.next_seq_id = self.next_seq_id.wrapping_add(1);

        let datagram = UplinkInputDatagram::new(
            seq_id,
            client_time_us,
            state,
            &self.history[..self.history_len],
        );

        // Shift history so history[0] is always the most recent previous snapshot.
        self.history[2] = self.history[1];
        self.history[1] = self.history[0];
        self.history[0] = state;
        self.history_len = (self.history_len + 1).min(MAX_INPUT_HISTORY);

        datagram
    }

    /// Build and copy into [`Bytes`] ready for `quinn::Connection::send_datagram`.
    pub fn build_datagram_bytes(&mut self, client_time_us: u32, state: InputState) -> Bytes {
        let datagram = self.build_datagram(client_time_us, state);
        Bytes::copy_from_slice(datagram.as_wire_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmitter_bundles_three_previous_snapshots() {
        let mut tx = InputTransmitter::new();
        let mk = |lx: i16| InputState {
            lx,
            ..Default::default()
        };

        let d1 = tx.build_datagram(100, mk(10));
        assert_eq!(d1.seq_id.get(), 1);
        assert_eq!(d1.history_count, 0);

        let d2 = tx.build_datagram(200, mk(20));
        assert_eq!(d2.history_count, 1);
        assert_eq!(InputState::from(d2.history[0]), mk(10));

        let d3 = tx.build_datagram(300, mk(30));
        assert_eq!(d3.history_count, 2);

        let d4 = tx.build_datagram(400, mk(40));
        assert_eq!(d4.seq_id.get(), 4);
        assert_eq!(d4.history_count, 3);
        let ordered: Vec<(u32, InputState)> = d4.iter_snapshots_oldest_first().collect();
        assert_eq!(
            ordered,
            vec![(1, mk(10)), (2, mk(20)), (3, mk(30)), (4, mk(40))]
        );
    }
}
