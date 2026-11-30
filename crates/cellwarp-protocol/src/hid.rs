//! Raw HID (keyboard / pointer) event types for the isolated headless seat.
//!
//! CellWarp deliberately keeps controller input on the dedicated 16-bit
//! [`crate::input::InputState`] path that drives the virtual `/dev/uinput`
//! gamepad, and carries *only* menu-navigation HID traffic (keyboard keys,
//! pointer motion/buttons/wheel) on this secondary channel. These events are
//! injected exclusively into the headless compositor's own `wl_seat` and are
//! never written to the host's physical `seat0` devices.

/// Event type: synchronization (unused on the wire, reserved).
pub const EV_SYN: u16 = 0x00;
/// Event type: key or button press/release (`value` is `0` or `1`).
pub const EV_KEY: u16 = 0x01;
/// Event type: relative pointer motion (`value` is a signed delta).
pub const EV_REL: u16 = 0x02;
/// Event type: absolute axis (unused for now, reserved for tablets/touch).
pub const EV_ABS: u16 = 0x03;

/// Linux evdev keycodes used by launcher / Big-Picture style menus.
pub mod key {
    pub const ESC: u16 = 1;
    pub const ENTER: u16 = 28;
    pub const TAB: u16 = 15;
    pub const SPACE: u16 = 57;
    pub const LEFTSHIFT: u16 = 42;
    pub const LEFTCTRL: u16 = 29;
    pub const LEFTMETA: u16 = 125;
    pub const LEFT: u16 = 105;
    pub const RIGHT: u16 = 106;
    pub const UP: u16 = 103;
    pub const DOWN: u16 = 108;
    pub const F11: u16 = 87;
}

/// Pointer button codes (`EV_KEY` domain).
pub mod btn {
    pub const LEFT: u16 = 0x110;
    pub const RIGHT: u16 = 0x111;
    pub const MIDDLE: u16 = 0x112;
    pub const SIDE: u16 = 0x113;
    pub const EXTRA: u16 = 0x114;
}

/// Relative axis codes (`EV_REL` domain).
pub mod rel {
    pub const X: u16 = 0;
    pub const Y: u16 = 1;
    pub const HWHEEL: u16 = 6;
    pub const WHEEL: u16 = 8;
}

/// Maximum number of HID events bundled into a single uplink datagram.
pub const MAX_HID_EVENTS: usize = 4;

/// A single raw input event forwarded from client to the headless seat.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HidEvent {
    /// Evdev event type (`EV_KEY`, `EV_REL`, ...).
    pub ev_type: u16,
    /// Evdev event code (keycode, button code, or relative axis).
    pub code: u16,
    /// Event value (1/0 for press/release, signed delta for relative axes).
    pub value: i32,
}

impl HidEvent {
    /// Key or pointer-button state change.
    pub const fn key(code: u16, pressed: bool) -> Self {
        Self {
            ev_type: EV_KEY,
            code,
            value: if pressed { 1 } else { 0 },
        }
    }

    /// Relative pointer motion along a single axis.
    pub const fn rel(code: u16, delta: i32) -> Self {
        Self {
            ev_type: EV_REL,
            code,
            value: delta,
        }
    }

    /// Convenience: relative pointer motion on both axes (`(0, 0)` deltas omitted).
    pub fn pointer_motion(dx: i32, dy: i32) -> impl Iterator<Item = HidEvent> {
        let mut events = [HidEvent::default(); 2];
        let mut count = 0usize;
        if dx != 0 {
            events[count] = HidEvent::rel(rel::X, dx);
            count += 1;
        }
        if dy != 0 {
            events[count] = HidEvent::rel(rel::Y, dy);
            count += 1;
        }
        events.into_iter().take(count)
    }
}
