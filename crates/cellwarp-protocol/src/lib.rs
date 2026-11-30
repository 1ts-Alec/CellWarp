//! Core wire protocol, zero-copy datagram layouts, control framing, and
//! 16-bit controller input processing for CellWarp.

pub mod camera_cal;
pub mod control;
pub mod fec;
pub mod hid;
pub mod hud_mask;
pub mod input;
pub mod scream;
pub mod video;
pub mod wire;

use thiserror::Error;

/// Errors produced when encoding, decoding, or validating CellWarp protocol data.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid packet length: expected {expected} bytes, got {actual}")]
    InvalidPacketLength { expected: usize, actual: usize },

    #[error("packet too short: expected at least {minimum} bytes, got {actual}")]
    PacketTooShort { minimum: usize, actual: usize },

    #[error("unexpected datagram type: 0x{0:02x}")]
    UnexpectedDatagramType(u8),

    #[error("invalid input history count: {0} (max {max})", max = wire::MAX_INPUT_HISTORY)]
    InvalidHistoryCount(u8),

    #[error("invalid HID event count: {0} (max {max})", max = hid::MAX_HID_EVENTS)]
    InvalidHidEventCount(u8),

    #[error("invalid virtual output mode: {width}x{height}@{refresh_mhz}mHz")]
    InvalidVirtualOutputMode {
        width: u16,
        height: u16,
        refresh_mhz: u32,
    },

    #[error("video slice payload too large: {size} bytes (max {max})")]
    SlicePayloadTooLarge { size: usize, max: usize },

    #[error("invalid control frame: {0}")]
    InvalidControlFrame(&'static str),

    #[error("unknown control message type: 0x{0:02x}")]
    UnknownControlType(u8),

    #[error("invalid UTF-8 string in control frame")]
    InvalidUtf8,
}
