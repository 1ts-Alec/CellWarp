//! Replay of recorded evdev input macros (`.evemu`) into a headless seat.
//!
//! Used to drive a deterministic in-game menu path without a human: the fixture
//! titles for characterization reach their benchmark/settings screens through
//! menus, and replaying the recorded keystrokes keeps runs comparable.

use std::path::Path;
use std::time::Duration;

use thiserror::Error;

/// Errors produced while reading a recorded macro.
#[derive(Debug, Error)]
pub enum MacroError {
    #[error("macro I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("not an evemu recording (missing '# EVEMU' header)")]
    NotEvemu,

    #[error("macro contains no usable key or relative-axis events")]
    Empty,
}

/// One recorded evdev event, positioned relative to the start of the recording.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MacroEvent {
    /// Offset from the start of the recording.
    pub at: Duration,
    /// Evdev event type (`EV_KEY`, `EV_REL`, `EV_ABS`).
    pub ev_type: u16,
    /// Evdev event code.
    pub code: u16,
    /// Event value (press/release, or a relative delta).
    pub value: i32,
}

/// A parsed `.evemu` recording, ready for timed replay.
#[derive(Clone, Debug, Default)]
pub struct RecordedMacro {
    /// Events in recording order.
    pub events: Vec<MacroEvent>,
    /// Offset of the final event.
    pub duration: Duration,
    /// Device name reported by the recording header, when present.
    pub device: Option<String>,
}

impl RecordedMacro {
    /// Parse `.evemu` text (the format produced by `evemu-record`).
    pub fn parse_evemu(text: &str) -> Result<Self, MacroError> {
        if !text.contains("# EVEMU") {
            return Err(MacroError::NotEvemu);
        }
        let mut events = Vec::new();
        let mut device = None;
        let mut zero = true;
        let mut first_time = 0.0f64;

        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# Input device name: ") {
                device = Some(rest.trim().trim_matches('"').to_string());
                continue;
            }
            // Event lines look like: `E: 12.345678 0001 002d 0001  # EV_KEY / KEY_X 1`
            let Some(rest) = line.strip_prefix("E: ") else {
                continue;
            };
            let mut fields = rest.split_whitespace();
            let (Some(time), Some(kind), Some(code), Some(value)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let (Ok(time), Ok(kind), Ok(code), Ok(value)) = (
                time.parse::<f64>(),
                u16::from_str_radix(kind, 16),
                u16::from_str_radix(code, 16),
                value.parse::<i32>(),
            ) else {
                continue;
            };
            // EV_SYN and EV_MSC carry no input semantics for replay;
            // EV_KEY value == 2 is kernel auto-repeat (handled by XKB/compositor).
            if kind == 0x00 || kind == 0x04 || (kind == 0x01 && value == 2) {
                continue;
            }
            if zero {
                first_time = time;
                zero = false;
            }
            events.push(MacroEvent {
                at: Duration::from_secs_f64((time - first_time).max(0.0)),
                ev_type: kind,
                code,
                value,
            });
        }

        if events.is_empty() {
            return Err(MacroError::Empty);
        }
        let duration = events.last().map(|e| e.at).unwrap_or_default();
        Ok(Self {
            events,
            duration,
            device,
        })
    }

    /// Load and parse a recording from disk.
    pub fn from_path(path: &Path) -> Result<Self, MacroError> {
        let text = std::fs::read_to_string(path)?;
        Self::parse_evemu(&text)
    }

    /// Key press events only, as `(offset, evdev keycode)`.
    pub fn key_presses(&self) -> impl Iterator<Item = (Duration, u16)> + '_ {
        self.events
            .iter()
            .filter(|e| e.ev_type == 0x01 && e.value == 1)
            .map(|e| (e.at, e.code))
    }

    /// Compact human-readable summary for logs (`X, 8xDOWN, ENTER, ...`).
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (_, code) in self.key_presses() {
            let name = match code {
                1 => "ESC".to_string(),
                14 => "BACKSPACE".to_string(),
                15 => "TAB".to_string(),
                28 => "ENTER".to_string(),
                57 => "SPACE".to_string(),
                103 => "UP".to_string(),
                105 => "LEFT".to_string(),
                106 => "RIGHT".to_string(),
                108 => "DOWN".to_string(),
                45 => "X".to_string(),
                21 => "Y".to_string(),
                other => format!("key{other}"),
            };
            // Collapse runs such as 8x DOWN.
            if let Some((count, last)) = parts.last_mut() {
                if *last == name {
                    *count += 1;
                    continue;
                }
            }
            parts.push((1usize, name));
        }
        let mut out = Vec::with_capacity(parts.len());
        for (count, name) in parts {
            if count > 1 {
                out.push(format!("{count}x{name}"));
            } else {
                out.push(name);
            }
        }
        out.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# EVEMU 1.3
# Input device name: \"Test Keyboard\"
# Input device ID: bus 0x03 vendor 0x1 product 0x1 version 0x1
E: 0.000001 0004 0004 458779\t# EV_MSC / MSC_SCAN
E: 0.000001 0001 002d 0001\t# EV_KEY / KEY_X 1
E: 0.000001 0000 0000 0000\t# SYN_REPORT
E: 0.084995 0001 002d 0000\t# EV_KEY / KEY_X 0
E: 11.852954 0001 006c 0001\t# EV_KEY / KEY_DOWN 1
E: 11.927954 0001 006c 0000\t# EV_KEY / KEY_DOWN 0
E: 11.952954 0001 006c 0001\t# EV_KEY / KEY_DOWN 1
E: 12.027954 0001 006c 0000\t# EV_KEY / KEY_DOWN 0
E: 14.718000 0001 001c 0001\t# EV_KEY / KEY_ENTER 1
E: 14.800000 0001 001c 0000\t# EV_KEY / KEY_ENTER 0
";

    #[test]
    fn parses_events_and_normalises_to_first_event() {
        let macro_rec = RecordedMacro::parse_evemu(SAMPLE).unwrap();
        assert_eq!(macro_rec.device.as_deref(), Some("Test Keyboard"));
        // 8 usable events: X down/up, DOWN down/up x2, ENTER down/up.
        assert_eq!(macro_rec.events.len(), 8);
        assert_eq!(macro_rec.events[0].ev_type, 0x01);
        assert_eq!(macro_rec.events[0].code, 45);
        assert_eq!(macro_rec.events[0].at, Duration::ZERO);
        assert_eq!(macro_rec.key_presses().count(), 4);
        assert_eq!(macro_rec.summary(), "X 2xDOWN ENTER");
        assert!(macro_rec.duration > Duration::from_secs(14));
    }

    #[test]
    fn rejects_non_evemu_and_empty_recordings() {
        assert!(matches!(
            RecordedMacro::parse_evemu("hello"),
            Err(MacroError::NotEvemu)
        ));
        assert!(matches!(
            RecordedMacro::parse_evemu("# EVEMU 1.3\n# nothing\n"),
            Err(MacroError::Empty)
        ));
    }

    #[test]
    fn ignores_kernel_auto_repeat_events() {
        let text = "\
# EVEMU 1.3
E: 1.000000 0001 001c 0001
E: 1.400000 0001 001c 0002
E: 1.500000 0001 001c 0000
";
        let macro_rec = RecordedMacro::parse_evemu(text).unwrap();
        assert_eq!(macro_rec.events.len(), 2);
        assert!(macro_rec.events.iter().all(|e| e.value != 2));
    }
}
