//! Virtual Xbox 360 gamepad abstraction and Linux `/dev/uinput` backend.

use cellwarp_protocol::input::InputState;
use thiserror::Error;

/// Errors emitted when initializing or driving a virtual gamepad.
#[derive(Debug, Error)]
pub enum GamepadError {
    #[error("uinput I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Sink for individual decoded 16-bit controller snapshots.
///
/// Implementations must flush/sync after each individual call to [`apply_state`]
/// (e.g., emitting an `evdev` `SYN_REPORT`) so fast press+release taps recovered
/// from packet-loss history are never coalesced into a no-op.
pub trait VirtualGamepad: Send {
    fn apply_state(&mut self, state: &InputState) -> Result<(), GamepadError>;
}

/// In-memory test/headless virtual gamepad recording every individual snapshot
/// and sync boundary (`SYN_REPORT` count).
#[derive(Debug, Default)]
pub struct MockVirtualGamepad {
    pub frames: Vec<InputState>,
    pub syn_report_count: usize,
}

impl MockVirtualGamepad {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VirtualGamepad for MockVirtualGamepad {
    fn apply_state(&mut self, state: &InputState) -> Result<(), GamepadError> {
        self.frames.push(*state);
        self.syn_report_count += 1;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use cellwarp_protocol::input::{buttons, InputState};
    use evdev::uinput::VirtualDevice;
    use evdev::{
        AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode,
        UinputAbsSetup,
    };

    use super::{GamepadError, VirtualGamepad};

    /// Linux's `BTN_X` / `BTN_Y` (aliases evdev doesn't name): same codes as
    /// `BTN_NORTH` (0x133) / `BTN_WEST` (0x134).
    const BTN_X: KeyCode = KeyCode::BTN_NORTH;
    const BTN_Y: KeyCode = KeyCode::BTN_WEST;

    // Face buttons follow the Linux xpad driver, which is what SDL, Steam and
    // Proton expect from a pad identifying as an Xbox 360 controller: the left
    // (X) button is BTN_X and the top (Y) button is BTN_Y. Note BTN_X is the
    // same code as BTN_NORTH (0x133) and BTN_Y as BTN_WEST (0x134), so mapping
    // by the compass names would swap X and Y in every game.
    const GAMEPAD_KEYS: [(u16, KeyCode); 11] = [
        (buttons::SOUTH, KeyCode::BTN_SOUTH),
        (buttons::EAST, KeyCode::BTN_EAST),
        (buttons::WEST, BTN_X),
        (buttons::NORTH, BTN_Y),
        (buttons::LB, KeyCode::BTN_TL),
        (buttons::RB, KeyCode::BTN_TR),
        (buttons::SELECT, KeyCode::BTN_SELECT),
        (buttons::START, KeyCode::BTN_START),
        (buttons::HOME, KeyCode::BTN_MODE),
        (buttons::L3, KeyCode::BTN_THUMBL),
        (buttons::R3, KeyCode::BTN_THUMBR),
    ];

    /// Convert a single 16-bit [`InputState`] snapshot into the 19 Linux `evdev` events
    /// representing all Xbox 360 buttons, 16-bit sticks, 8-bit triggers, and D-pad hats.
    pub fn state_to_evdev_events(state: &InputState) -> [InputEvent; 19] {
        let key_ev = |mask: u16, code: KeyCode| {
            let pressed = i32::from((state.buttons & mask) != 0);
            InputEvent::new(EventType::KEY.0, code.0, pressed)
        };
        let abs_ev =
            |code: AbsoluteAxisCode, val: i32| InputEvent::new(EventType::ABSOLUTE.0, code.0, val);

        let hat_x = i32::from((state.buttons & buttons::DPAD_RIGHT) != 0)
            - i32::from((state.buttons & buttons::DPAD_LEFT) != 0);
        let hat_y = i32::from((state.buttons & buttons::DPAD_DOWN) != 0)
            - i32::from((state.buttons & buttons::DPAD_UP) != 0);

        [
            key_ev(buttons::SOUTH, KeyCode::BTN_SOUTH),
            key_ev(buttons::EAST, KeyCode::BTN_EAST),
            key_ev(buttons::WEST, BTN_X),
            key_ev(buttons::NORTH, BTN_Y),
            key_ev(buttons::LB, KeyCode::BTN_TL),
            key_ev(buttons::RB, KeyCode::BTN_TR),
            key_ev(buttons::SELECT, KeyCode::BTN_SELECT),
            key_ev(buttons::START, KeyCode::BTN_START),
            key_ev(buttons::HOME, KeyCode::BTN_MODE),
            key_ev(buttons::L3, KeyCode::BTN_THUMBL),
            key_ev(buttons::R3, KeyCode::BTN_THUMBR),
            abs_ev(AbsoluteAxisCode::ABS_X, state.lx as i32),
            abs_ev(AbsoluteAxisCode::ABS_Y, state.ly as i32),
            abs_ev(AbsoluteAxisCode::ABS_RX, state.rx as i32),
            abs_ev(AbsoluteAxisCode::ABS_RY, state.ry as i32),
            abs_ev(AbsoluteAxisCode::ABS_Z, state.lt as i32),
            abs_ev(AbsoluteAxisCode::ABS_RZ, state.rt as i32),
            abs_ev(AbsoluteAxisCode::ABS_HAT0X, hat_x),
            abs_ev(AbsoluteAxisCode::ABS_HAT0Y, hat_y),
        ]
    }

    /// Virtual `/dev/uinput` Microsoft Xbox 360 gamepad preserving full 16-bit stick resolution
    /// (`fuzz = 0`, `flat = 0` so Linux never applies kernel deadzones).
    #[derive(Debug)]
    pub struct UinputXboxGamepad {
        device: VirtualDevice,
    }

    impl UinputXboxGamepad {
        /// Open `/dev/uinput` and register a virtual Xbox 360 controller device.
        pub fn new() -> Result<Self, GamepadError> {
            let mut keys = AttributeSet::<KeyCode>::new();
            for &(_, code) in &GAMEPAD_KEYS {
                keys.insert(code);
            }

            // fuzz=0, flat=0 preserves full zero-deadzone Hall/TMR micro-adjustments.
            let stick_abs = AbsInfo::new(0, -32768, 32767, 0, 0, 0);
            let trigger_abs = AbsInfo::new(0, 0, 255, 0, 0, 0);
            let hat_abs = AbsInfo::new(0, -1, 1, 0, 0, 0);

            let device = VirtualDevice::builder()?
                .name("CellWarp Virtual Xbox 360 Controller")
                .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0110))
                .with_keys(&keys)?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, stick_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, stick_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RX, stick_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RY, stick_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_Z, trigger_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_RZ, trigger_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_HAT0X, hat_abs))?
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode::ABS_HAT0Y, hat_abs))?
                .build()?;

            Ok(Self { device })
        }
    }

    impl VirtualGamepad for UinputXboxGamepad {
        fn apply_state(&mut self, state: &InputState) -> Result<(), GamepadError> {
            // `VirtualDevice::emit` writes the snapshot events and immediately appends
            // `EV_SYN / SYN_REPORT`. Applying each replayed snapshot one at a time
            // guarantees fast press+release taps inside a lost-packet history window
            // are never coalesced into a no-op.
            let events = state_to_evdev_events(state);
            self.device.emit(&events)?;
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{state_to_evdev_events, UinputXboxGamepad};

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use cellwarp_protocol::input::buttons;
    use evdev::{AbsoluteAxisCode, EventSummary, KeyCode};

    use super::*;

    #[test]
    fn face_buttons_follow_xpad_layout() {
        // X (left) must reach games as 0x133 and Y (top) as 0x134, like a real
        // Xbox 360 pad under the xpad driver; otherwise X and Y are swapped.
        let pressed = |mask: u16| -> Vec<u16> {
            let state = InputState { buttons: mask, ..Default::default() };
            state_to_evdev_events(&state)
                .iter()
                .filter(|e| e.event_type() == evdev::EventType::KEY && e.value() == 1)
                .map(|e| e.code())
                .collect()
        };
        assert_eq!(pressed(buttons::WEST), vec![0x133]);
        assert_eq!(pressed(buttons::NORTH), vec![0x134]);
        assert_eq!(pressed(buttons::SOUTH), vec![0x130]);
        assert_eq!(pressed(buttons::EAST), vec![0x131]);
    }

    #[test]
    fn state_to_evdev_maps_full_16bit_axes_and_buttons() {
        let state = InputState {
            buttons: buttons::SOUTH | buttons::RB | buttons::DPAD_LEFT | buttons::DPAD_DOWN,
            lt: 12,
            rt: 255,
            lx: -32768,
            ly: 1,
            rx: 32767,
            ry: -42,
        };
        let events = state_to_evdev_events(&state);
        assert_eq!(events.len(), 19);

        let mut saw_south = false;
        let mut saw_rb = false;
        let mut saw_lx = false;
        let mut saw_hat_x = false;
        let mut saw_hat_y = false;

        for ev in events {
            match ev.destructure() {
                EventSummary::Key(_, KeyCode::BTN_SOUTH, 1) => saw_south = true,
                EventSummary::Key(_, KeyCode::BTN_TR, 1) => saw_rb = true,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_X, -32768) => saw_lx = true,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0X, -1) => saw_hat_x = true,
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0Y, 1) => saw_hat_y = true,
                _ => {}
            }
        }

        assert!(saw_south && saw_rb && saw_lx && saw_hat_x && saw_hat_y);
    }
}
