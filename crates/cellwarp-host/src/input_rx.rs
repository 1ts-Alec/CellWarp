//! Host-side input datagram receiver, history deduplication, anti-deadzone
//! shaping, and snapshot-by-snapshot virtual gamepad injection.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cellwarp_protocol::input::{
    apply_anti_deadzone_state, AntiDeadzoneConfig, InputDeduplicatorStats, InputHistoryDeduplicator,
};
use cellwarp_protocol::wire::UplinkInputDatagram;
use cellwarp_protocol::ProtocolError;
use thiserror::Error;

use crate::uinput::{GamepadError, VirtualGamepad};

#[derive(Debug, Error)]
pub enum HostInputError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("virtual gamepad error: {0}")]
    Gamepad(#[from] GamepadError),
}

/// Shared lock-free + bounded timestamped right-stick state fed to host optical flow calibration.
#[derive(Debug)]
pub struct HostRightStickShared {
    latest_raw_xy: AtomicU32,
    events: Mutex<VecDeque<(u64, i16, i16)>>,
    start: Instant,
}

impl HostRightStickShared {
    pub fn new(start: Instant) -> Self {
        Self {
            latest_raw_xy: AtomicU32::new(0),
            events: Mutex::new(VecDeque::with_capacity(256)),
            start,
        }
    }

    pub fn record(&self, rx: i16, ry: i16) {
        let packed = (u32::from(rx as u16)) | (u32::from(ry as u16) << 16);
        self.latest_raw_xy.store(packed, Ordering::Release);
        let ts_ms = self.start.elapsed().as_millis() as u64;
        if let Ok(mut guard) = self.events.lock() {
            if guard.len() >= 512 {
                guard.pop_front();
            }
            guard.push_back((ts_ms, rx, ry));
        }
    }

    pub fn latest_raw_xy(&self) -> (i16, i16) {
        let packed = self.latest_raw_xy.load(Ordering::Acquire);
        ((packed & 0xFFFF) as i16, ((packed >> 16) & 0xFFFF) as i16)
    }

    pub fn drain_events(&self) -> Vec<(u64, i16, i16)> {
        if let Ok(mut guard) = self.events.lock() {
            guard.drain(..).collect()
        } else {
            Vec::new()
        }
    }
}

/// Receives [`UplinkInputDatagram`] packets, deduplicates/recovers historical
/// snapshots, applies anti-deadzone shaping, and emits each individual snapshot
/// to [`VirtualGamepad`].
#[derive(Debug)]
pub struct HostInputReceiver<G: VirtualGamepad> {
    dedup: InputHistoryDeduplicator,
    anti_deadzone: AntiDeadzoneConfig,
    gamepad: G,
    latest_seq: Arc<AtomicU32>,
    stick_shared: Option<Arc<HostRightStickShared>>,
}

impl<G: VirtualGamepad> HostInputReceiver<G> {
    pub fn new(gamepad: G, anti_deadzone: AntiDeadzoneConfig) -> Self {
        Self::with_shared_seq(gamepad, anti_deadzone, Arc::new(AtomicU32::new(0)))
    }

    pub fn with_shared_seq(
        gamepad: G,
        anti_deadzone: AntiDeadzoneConfig,
        latest_seq: Arc<AtomicU32>,
    ) -> Self {
        Self {
            dedup: InputHistoryDeduplicator::new(),
            anti_deadzone,
            gamepad,
            latest_seq,
            stick_shared: None,
        }
    }

    pub fn with_shared_state(
        gamepad: G,
        anti_deadzone: AntiDeadzoneConfig,
        latest_seq: Arc<AtomicU32>,
        stick_shared: Arc<HostRightStickShared>,
    ) -> Self {
        Self {
            dedup: InputHistoryDeduplicator::new(),
            anti_deadzone,
            gamepad,
            latest_seq,
            stick_shared: Some(stick_shared),
        }
    }

    /// Parse an incoming uplink input datagram, recover any missed snapshots
    /// from its 3-entry history window, and inject each individual snapshot
    /// into the virtual gamepad (one `SYN_REPORT` per replayed snapshot).
    pub fn handle_datagram(&mut self, bytes: &[u8]) -> Result<usize, HostInputError> {
        let datagram = UplinkInputDatagram::from_wire_bytes(bytes)?;
        let applied = self.dedup.process(datagram);
        let count = applied.len();

        for snapshot in applied {
            let shaped = apply_anti_deadzone_state(&snapshot.state, &self.anti_deadzone);
            self.gamepad.apply_state(&shaped)?;
            if let Some(ref stick) = self.stick_shared {
                stick.record(snapshot.state.rx, snapshot.state.ry);
            }
            self.latest_seq.store(snapshot.seq_id, Ordering::Release);
        }

        Ok(count)
    }

    pub fn stats(&self) -> InputDeduplicatorStats {
        self.dedup.stats()
    }

    pub fn gamepad(&self) -> &G {
        &self.gamepad
    }

    pub fn gamepad_mut(&mut self) -> &mut G {
        &mut self.gamepad
    }

    pub fn into_gamepad(self) -> G {
        self.gamepad
    }
}

#[cfg(test)]
mod tests {
    use cellwarp_protocol::input::{buttons, InputState};

    use super::*;
    use crate::uinput::MockVirtualGamepad;

    #[test]
    fn replayed_fast_button_tap_is_not_coalesced() {
        let mut rx = HostInputReceiver::new(
            MockVirtualGamepad::new(),
            AntiDeadzoneConfig::default(),
        );

        let idle = InputState::default();
        let pressed = InputState {
            buttons: buttons::SOUTH,
            lx: 120,
            ..Default::default()
        };
        let released = InputState {
            buttons: 0,
            lx: 121,
            ..Default::default()
        };
        let post = InputState {
            buttons: 0,
            lx: 122,
            ..Default::default()
        };

        // Deliver seq 1 (idle).
        let d1 = UplinkInputDatagram::new(1, 4_000, idle, &[]);
        assert_eq!(rx.handle_datagram(d1.as_wire_bytes()).unwrap(), 1);

        // Drop seq 2 (pressed) and seq 3 (released); deliver seq 4 carrying [3, 2, 1].
        let d4 = UplinkInputDatagram::new(4, 16_000, post, &[released, pressed, idle]);
        assert_eq!(rx.handle_datagram(d4.as_wire_bytes()).unwrap(), 3);

        let gp = rx.gamepad();
        assert_eq!(gp.frames, vec![idle, pressed, released, post]);
        // Every individual snapshot triggers its own SYN_REPORT boundary.
        assert_eq!(gp.syn_report_count, 4);
        assert_eq!(rx.stats().unrecoverable_gaps, 0);
        assert_eq!(rx.stats().recovered_from_history, 2);
    }
}
