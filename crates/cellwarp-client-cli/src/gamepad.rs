//! Linux `evdev` hardware controller reader (USB-C telescopic / Xbox / HID gamepads)
//! preserving full signed 16-bit (`i16`) analog stick resolution at 500–1000 Hz.

use std::io::ErrorKind;
use std::path::Path;

use cellwarp_client::InputSource;
use cellwarp_protocol::input::{buttons, InputState};
use evdev::{AbsoluteAxisCode, Device, EventSummary, KeyCode};
use tracing::{info, warn};

/// Axis range calibration extracted from Linux `input_absinfo`.
#[derive(Copy, Clone, Debug)]
struct AxisCalibration {
    min: i32,
    max: i32,
}

impl AxisCalibration {
    fn normalize_signed(self, raw: i32) -> i16 {
        normalize_axis_to_i16(raw, self.min, self.max)
    }

    fn normalize_trigger(self, raw: i32) -> u8 {
        normalize_trigger_to_u8(raw, self.min, self.max)
    }
}

/// Normalize an arbitrary Linux `evdev` axis range (e.g. `-32768..=32767` or `0..=65535`)
/// cleanly to full signed 16-bit (`-32768..=32767`) without 8-bit quantization.
pub fn normalize_axis_to_i16(val: i32, min: i32, max: i32) -> i16 {
    if max <= min {
        return 0;
    }
    if min == -32768 && max == 32767 {
        return val.clamp(-32768, 32767) as i16;
    }
    let span = f64::from(max) - f64::from(min);
    let center = 0.5 * (f64::from(min) + f64::from(max));
    let norm = ((f64::from(val) - center) / (0.5 * span)).clamp(-1.0, 1.0);
    (norm * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Normalize a Linux `evdev` analog trigger range (e.g. `0..=255` or `0..=1023`) into `0..=255`.
pub fn normalize_trigger_to_u8(val: i32, min: i32, max: i32) -> u8 {
    if max <= min {
        return 0;
    }
    let norm = ((f64::from(val) - f64::from(min)) / (f64::from(max) - f64::from(min))).clamp(0.0, 1.0);
    (norm * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Live non-blocking Linux `evdev` gamepad source (or simulated camera sweep fallback).
pub enum ClientGamepadSource {
    Evdev(Box<EvdevController>),
    SimulatedSweep {
        start: std::time::Instant,
        amplitude: i16,
        freq_hz: f32,
    },
    Idle,
}

impl ClientGamepadSource {
    pub fn open_auto_or_path(spec: &str, simulate_sweep: bool) -> Self {
        if simulate_sweep {
            return Self::SimulatedSweep {
                start: std::time::Instant::now(),
                amplitude: 16_384,
                freq_hz: 0.35,
            };
        }
        let lower = spec.trim().to_ascii_lowercase();
        if lower == "off" || lower == "none" {
            return Self::Idle;
        }
        if lower == "auto" {
            match EvdevController::open_first() {
                Ok(Some(ctrl)) => return Self::Evdev(Box::new(ctrl)),
                Ok(None) => {
                    info!("no Linux evdev gamepad found; running with idle controller input");
                    return Self::Idle;
                }
                Err(e) => {
                    warn!("evdev controller scan failed ({e}); running with idle controller input");
                    return Self::Idle;
                }
            }
        }
        match EvdevController::open_path(Path::new(spec)) {
            Ok(ctrl) => Self::Evdev(Box::new(ctrl)),
            Err(e) => {
                warn!("failed opening gamepad {spec}: {e}; running with idle input");
                Self::Idle
            }
        }
    }
}

impl InputSource for ClientGamepadSource {
    fn poll(&mut self) -> InputState {
        match self {
            Self::Evdev(ctrl) => ctrl.poll_state(),
            Self::SimulatedSweep {
                start,
                amplitude,
                freq_hz,
            } => {
                let t = start.elapsed().as_secs_f32();
                let phase = t * 2.0 * std::f32::consts::PI * *freq_hz;
                let rx = (phase.sin() * f32::from(*amplitude)).round() as i16;
                let ry = ((phase * 0.5).cos() * (f32::from(*amplitude) * 0.45)).round() as i16;
                InputState {
                    rx,
                    ry,
                    ..Default::default()
                }
            }
            Self::Idle => InputState::default(),
        }
    }
}

pub struct EvdevController {
    device: Device,
    state: InputState,
    abs_x: AxisCalibration,
    abs_y: AxisCalibration,
    abs_rx: AxisCalibration,
    abs_ry: AxisCalibration,
    abs_z: AxisCalibration,
    abs_rz: AxisCalibration,
}

impl EvdevController {
    pub fn open_first() -> std::io::Result<Option<Self>> {
        for (path, dev) in evdev::enumerate() {
            let has_gamepad_keys = dev.supported_keys().is_some_and(|k| {
                k.contains(KeyCode::BTN_SOUTH)
            });
            let has_sticks = dev.supported_absolute_axes().is_some_and(|a| {
                a.contains(AbsoluteAxisCode::ABS_X) && a.contains(AbsoluteAxisCode::ABS_RX)
            });
            if has_gamepad_keys && has_sticks {
                let name = dev.name().unwrap_or("evdev gamepad").to_string();
                let ctrl = Self::from_device(dev)?;
                info!(device = %path.display(), %name, "opened live USB/evdev gamepad");
                return Ok(Some(ctrl));
            }
        }
        Ok(None)
    }

    pub fn open_path(path: &Path) -> std::io::Result<Self> {
        let dev = Device::open(path)?;
        let name = dev.name().unwrap_or("evdev gamepad").to_string();
        let ctrl = Self::from_device(dev)?;
        info!(device = %path.display(), %name, "opened explicit USB/evdev gamepad");
        Ok(ctrl)
    }

    fn from_device(device: Device) -> std::io::Result<Self> {
        device.set_nonblocking(true)?;
        let abs_state = device.get_abs_state()?;
        let info_for = |code: AbsoluteAxisCode, fallback_min: i32, fallback_max: i32| {
            let i = abs_state[code.0 as usize];
            if i.maximum > i.minimum {
                AxisCalibration {
                    min: i.minimum,
                    max: i.maximum,
                }
            } else {
                AxisCalibration {
                    min: fallback_min,
                    max: fallback_max,
                }
            }
        };

        let mut ctrl = Self {
            device,
            state: InputState::default(),
            abs_x: info_for(AbsoluteAxisCode::ABS_X, -32768, 32767),
            abs_y: info_for(AbsoluteAxisCode::ABS_Y, -32768, 32767),
            abs_rx: info_for(AbsoluteAxisCode::ABS_RX, -32768, 32767),
            abs_ry: info_for(AbsoluteAxisCode::ABS_RY, -32768, 32767),
            abs_z: info_for(AbsoluteAxisCode::ABS_Z, 0, 255),
            abs_rz: info_for(AbsoluteAxisCode::ABS_RZ, 0, 255),
        };
        ctrl.state.lx = ctrl.abs_x.normalize_signed(abs_state[AbsoluteAxisCode::ABS_X.0 as usize].value);
        ctrl.state.ly = ctrl.abs_y.normalize_signed(abs_state[AbsoluteAxisCode::ABS_Y.0 as usize].value);
        ctrl.state.rx = ctrl.abs_rx.normalize_signed(abs_state[AbsoluteAxisCode::ABS_RX.0 as usize].value);
        ctrl.state.ry = ctrl.abs_ry.normalize_signed(abs_state[AbsoluteAxisCode::ABS_RY.0 as usize].value);
        ctrl.state.lt = ctrl.abs_z.normalize_trigger(abs_state[AbsoluteAxisCode::ABS_Z.0 as usize].value);
        ctrl.state.rt = ctrl.abs_rz.normalize_trigger(abs_state[AbsoluteAxisCode::ABS_RZ.0 as usize].value);
        Ok(ctrl)
    }

    pub fn poll_state(&mut self) -> InputState {
        match self.device.fetch_events() {
            Ok(events) => {
                for ev in events {
                    match ev.destructure() {
                        EventSummary::AbsoluteAxis(_, code, val) => match code {
                            AbsoluteAxisCode::ABS_X => self.state.lx = self.abs_x.normalize_signed(val),
                            AbsoluteAxisCode::ABS_Y => self.state.ly = self.abs_y.normalize_signed(val),
                            AbsoluteAxisCode::ABS_RX => self.state.rx = self.abs_rx.normalize_signed(val),
                            AbsoluteAxisCode::ABS_RY => self.state.ry = self.abs_ry.normalize_signed(val),
                            AbsoluteAxisCode::ABS_Z => self.state.lt = self.abs_z.normalize_trigger(val),
                            AbsoluteAxisCode::ABS_RZ => self.state.rt = self.abs_rz.normalize_trigger(val),
                            AbsoluteAxisCode::ABS_HAT0X => {
                                self.state.buttons &= !(buttons::DPAD_LEFT | buttons::DPAD_RIGHT);
                                if val < 0 {
                                    self.state.buttons |= buttons::DPAD_LEFT;
                                } else if val > 0 {
                                    self.state.buttons |= buttons::DPAD_RIGHT;
                                }
                            }
                            AbsoluteAxisCode::ABS_HAT0Y => {
                                self.state.buttons &= !(buttons::DPAD_UP | buttons::DPAD_DOWN);
                                if val < 0 {
                                    self.state.buttons |= buttons::DPAD_UP;
                                } else if val > 0 {
                                    self.state.buttons |= buttons::DPAD_DOWN;
                                }
                            }
                            _ => {}
                        },
                        EventSummary::Key(_, code, val) => {
                            let mask = match code {
                                KeyCode::BTN_SOUTH => Some(buttons::SOUTH),
                                KeyCode::BTN_EAST => Some(buttons::EAST),
                                // xpad layout (see the host's uinput.rs):
                                // BTN_X is the left button, BTN_Y the top.
                                // (evdev names these codes BTN_NORTH/BTN_WEST.)
                                KeyCode::BTN_NORTH => Some(buttons::WEST),
                                KeyCode::BTN_WEST => Some(buttons::NORTH),
                                KeyCode::BTN_TL => Some(buttons::LB),
                                KeyCode::BTN_TR => Some(buttons::RB),
                                KeyCode::BTN_SELECT => Some(buttons::SELECT),
                                KeyCode::BTN_START => Some(buttons::START),
                                KeyCode::BTN_MODE => Some(buttons::HOME),
                                KeyCode::BTN_THUMBL => Some(buttons::L3),
                                KeyCode::BTN_THUMBR => Some(buttons::R3),
                                _ => None,
                            };
                            if let Some(m) = mask {
                                if val != 0 {
                                    self.state.buttons |= m;
                                } else {
                                    self.state.buttons &= !m;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_full_16bit_xbox_and_unsigned_hid_axes() {
        assert_eq!(normalize_axis_to_i16(-32768, -32768, 32767), -32768);
        assert_eq!(normalize_axis_to_i16(0, -32768, 32767), 0);
        assert_eq!(normalize_axis_to_i16(123, -32768, 32767), 123);
        assert_eq!(normalize_axis_to_i16(32767, -32768, 32767), 32767);

        // Unsigned 16-bit DualSense / HID axis `0..=65535`:
        assert_eq!(normalize_axis_to_i16(0, 0, 65535), -32767);
        assert_eq!(normalize_axis_to_i16(65535, 0, 65535), 32767);
        assert!(normalize_axis_to_i16(32768, 0, 65535).abs() <= 1);

        assert_eq!(normalize_trigger_to_u8(0, 0, 1023), 0);
        assert_eq!(normalize_trigger_to_u8(1023, 0, 1023), 255);
    }
}
