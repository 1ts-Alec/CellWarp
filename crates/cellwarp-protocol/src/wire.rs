//! Zero-copy binary datagram structs for CellWarp.

use zerocopy::byteorder::little_endian::{I16, I32, U16, U32};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use crate::hid::{HidEvent, MAX_HID_EVENTS};
use crate::input::InputState;
use crate::ProtocolError;

/// Wire protocol version negotiated during the control-stream handshake.
///
/// * `1` — Phases 1–6.
/// * `2` — Phase 7 host: ACK-driven RPS recovery (`VIDEO_FLAG_RECOVERY`,
///   `FEEDBACK_FLAG_REF_CLEAN`), persistent sessions, pairing, and app launching.
///   All v2 additions are new flags/messages, so v1 peers keep working.
pub const PROTOCOL_VERSION: u8 = 3;

/// Oldest peer protocol version this build still interoperates with.
pub const MIN_COMPATIBLE_PROTOCOL_VERSION: u8 = 1;

/// Maximum video slice payload carried after [`DownlinkVideoSliceHeader`] (20 + 1180 = 1200 bytes).
pub const MAX_VIDEO_SLICE_PAYLOAD: usize = 1180;

/// Maximum Opus audio payload carried after [`DownlinkAudioHeader`] (16 + 1184 = 1200 bytes).
pub const MAX_AUDIO_PAYLOAD: usize = 1184;

/// Maximum number of redundant historical input snapshots bundled in every uplink datagram.
pub const MAX_INPUT_HISTORY: usize = 3;

/// Video slice belongs to a rolling intra-refresh pass rather than an IDR frame.
pub const VIDEO_FLAG_INTRA_REFRESH: u8 = 1 << 0;
/// Video slice carries FEC parity data rather than media payload.
pub const VIDEO_FLAG_FEC_PARITY: u8 = 1 << 1;
/// Video slice is the final slice of the video frame.
pub const VIDEO_FLAG_END_OF_FRAME: u8 = 1 << 2;
/// Video slice belongs to an IDR frame (initial connect / recovery).
pub const VIDEO_FLAG_IDR: u8 = 1 << 3;
/// Recovery P-frame: references only a picture the client previously reported
/// with [`FEEDBACK_FLAG_REF_CLEAN`], so the client's reference chain is intact
/// again from this frame on (treat like an IDR for chain-tracking purposes).
pub const VIDEO_FLAG_RECOVERY: u8 = 1 << 4;

/// Client lost its reference chain and asks for recovery. Since protocol v2 the
/// host answers with a [`VIDEO_FLAG_RECOVERY`] P-frame when it has a confirmed
/// anchor and only falls back to an IDR otherwise.
pub const FEEDBACK_FLAG_REQUEST_IDR: u8 = 1 << 0;
/// `ack_frame_id` was decoded with an intact reference chain (complete, and
/// every picture back to the last IDR / recovery frame was complete too). The
/// host may use it as a recovery anchor. Only set this for genuinely clean
/// frames: a false claim makes recovery frames decode against corrupt pixels.
pub const FEEDBACK_FLAG_REF_CLEAN: u8 = 1 << 1;

/// Audio packet is a lightweight silence/keepalive notification (`payload_len == 0`).
pub const AUDIO_FLAG_SILENCE: u8 = 1 << 0;

/// Client acknowledges receiving FEC parity slices on the link.
pub const FEEDBACK_NET_FLAG_FEC_ACTIVE: u8 = 1 << 0;
/// Client lost its reference chain (unrecoverable frame gap / decode error) and
/// asks for recovery (v2: recovery P-frame if possible, else IDR).
pub const FEEDBACK_NET_FLAG_REQUEST_IDR: u8 = 1 << 1;

/// HUD mask datagram indicates masking should be active in client fragment shader.
pub const HUD_MASK_FLAG_ENABLED: u8 = 1 << 0;
/// HUD mask datagram resets/clears existing HUD mask state cleanly.
pub const HUD_MASK_FLAG_CLEAR: u8 = 1 << 1;
/// HUD mask payload uses uncompressed packed bits (1 bit per tile) instead of RLE.
pub const HUD_MASK_FLAG_RAW_BITPACK: u8 = 1 << 2;

/// Host warp telemetry reports active valid camera calibration lock.
pub const WARP_FLAG_LOCKED: u8 = 1 << 0;
/// Host warp telemetry reports active camera panning this frame.
pub const WARP_FLAG_PANNING: u8 = 1 << 1;

/// Leading 1-byte discriminant on every QUIC unreliable datagram.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DatagramType {
    UplinkInput = 0x01,
    DownlinkVideoSlice = 0x02,
    UplinkFeedback = 0x03,
    DownlinkAudio = 0x04,
    DownlinkHudMask = 0x05,
    UplinkNetworkFeedback = 0x06,
    DownlinkWarpTelemetry = 0x07,
    UplinkHid = 0x08,
}

impl TryFrom<u8> for DatagramType {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(Self::UplinkInput),
            0x02 => Ok(Self::DownlinkVideoSlice),
            0x03 => Ok(Self::UplinkFeedback),
            0x04 => Ok(Self::DownlinkAudio),
            0x05 => Ok(Self::DownlinkHudMask),
            0x06 => Ok(Self::UplinkNetworkFeedback),
            0x07 => Ok(Self::DownlinkWarpTelemetry),
            0x08 => Ok(Self::UplinkHid),
            other => Err(ProtocolError::UnexpectedDatagramType(other)),
        }
    }
}

/// Packed little-endian wire representation of a single controller snapshot (12 bytes).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct WireInputState {
    pub buttons: U16,
    pub lt: u8,
    pub rt: u8,
    pub lx: I16,
    pub ly: I16,
    pub rx: I16,
    pub ry: I16,
}

const _: () = assert!(core::mem::size_of::<WireInputState>() == 12);

impl From<InputState> for WireInputState {
    #[inline]
    fn from(s: InputState) -> Self {
        Self {
            buttons: U16::new(s.buttons),
            lt: s.lt,
            rt: s.rt,
            lx: I16::new(s.lx),
            ly: I16::new(s.ly),
            rx: I16::new(s.rx),
            ry: I16::new(s.ry),
        }
    }
}

impl From<WireInputState> for InputState {
    #[inline]
    fn from(w: WireInputState) -> Self {
        Self {
            buttons: w.buttons.get(),
            lt: w.lt,
            rt: w.rt,
            lx: w.lx.get(),
            ly: w.ly.get(),
            rx: w.rx.get(),
            ry: w.ry.get(),
        }
    }
}

/// Fixed 58-byte zero-copy uplink controller input datagram carrying the current
/// 16-bit controller snapshot plus up to 3 previous full snapshots (`seq_id - 1..=3`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct UplinkInputDatagram {
    pub packet_type: u8,
    pub seq_id: U32,
    pub client_time_us: U32,
    pub current: WireInputState,
    pub history_count: u8,
    pub history: [WireInputState; MAX_INPUT_HISTORY],
}

const _: () = assert!(core::mem::size_of::<UplinkInputDatagram>() == 58);

impl UplinkInputDatagram {
    /// Exact serialized size in bytes.
    pub const SIZE: usize = 58;

    /// Construct an uplink input datagram.
    ///
    /// `history` must be ordered most-recent-first (`history[0]` = `seq_id - 1`,
    /// `history[1]` = `seq_id - 2`, `history[2]` = `seq_id - 3`). Up to 3 entries
    /// are stored.
    pub fn new(
        seq_id: u32,
        client_time_us: u32,
        current: InputState,
        history: &[InputState],
    ) -> Self {
        let count = history.len().min(MAX_INPUT_HISTORY);
        let mut packed_history = [WireInputState::default(); MAX_INPUT_HISTORY];
        for (dst, &src) in packed_history.iter_mut().zip(history.iter().take(count)) {
            *dst = WireInputState::from(src);
        }

        Self {
            packet_type: DatagramType::UplinkInput as u8,
            seq_id: U32::new(seq_id),
            client_time_us: U32::new(client_time_us),
            current: WireInputState::from(current),
            history_count: count as u8,
            history: packed_history,
        }
    }

    /// Borrow the packed little-endian wire bytes without copying.
    #[inline]
    pub fn as_wire_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    /// Zero-copy parse and validation from raw datagram bytes.
    pub fn from_wire_bytes(bytes: &[u8]) -> Result<&Self, ProtocolError> {
        if bytes.len() != Self::SIZE {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let datagram = Self::ref_from_bytes(bytes).map_err(|_| ProtocolError::InvalidPacketLength {
            expected: Self::SIZE,
            actual: bytes.len(),
        })?;
        if datagram.packet_type != DatagramType::UplinkInput as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(datagram.packet_type));
        }
        if datagram.history_count as usize > MAX_INPUT_HISTORY {
            return Err(ProtocolError::InvalidHistoryCount(datagram.history_count));
        }
        Ok(datagram)
    }

    /// Number of valid historical snapshots carried (`0..=3`).
    #[inline]
    pub fn clamped_history_count(&self) -> usize {
        (self.history_count as usize).min(MAX_INPUT_HISTORY)
    }

    /// Iterate all snapshots carried in this packet from oldest (`seq_id - history_count`)
    /// to newest (`seq_id`).
    pub fn iter_snapshots_oldest_first(&self) -> impl Iterator<Item = (u32, InputState)> + '_ {
        let seq = self.seq_id.get();
        let count = self.clamped_history_count();
        let hist_iter = (1..=count).rev().map(move |offset| {
            (
                seq.wrapping_sub(offset as u32),
                InputState::from(self.history[offset - 1]),
            )
        });
        hist_iter.chain(core::iter::once((seq, InputState::from(self.current))))
    }
}

/// Fixed 44-byte zero-copy uplink HID datagram carrying up to 4 raw
/// keyboard/pointer events for the headless compositor's own seat.
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct UplinkHidDatagram {
    pub packet_type: u8,
    pub count: u8,
    pub _pad: [u8; 2],
    pub seq_id: U32,
    pub client_time_us: U32,
    pub events: [WireHidEvent; MAX_HID_EVENTS],
}

const _: () = assert!(core::mem::size_of::<UplinkHidDatagram>() == 44);

impl UplinkHidDatagram {
    /// Exact serialized size in bytes.
    pub const SIZE: usize = 44;

    /// Construct an uplink HID datagram from at most [`MAX_HID_EVENTS`] events.
    pub fn new(seq_id: u32, client_time_us: u32, events: &[HidEvent]) -> Self {
        let count = events.len().min(MAX_HID_EVENTS);
        let mut packed = [WireHidEvent::default(); MAX_HID_EVENTS];
        for (dst, &src) in packed.iter_mut().zip(events.iter().take(count)) {
            *dst = WireHidEvent::from(src);
        }
        Self {
            packet_type: DatagramType::UplinkHid as u8,
            count: count as u8,
            _pad: [0; 2],
            seq_id: U32::new(seq_id),
            client_time_us: U32::new(client_time_us),
            events: packed,
        }
    }

    /// Borrow the packed little-endian wire bytes without copying.
    #[inline]
    pub fn as_wire_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    /// Zero-copy parse and validation from raw datagram bytes.
    pub fn from_wire_bytes(bytes: &[u8]) -> Result<&Self, ProtocolError> {
        if bytes.len() != Self::SIZE {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let datagram = Self::ref_from_bytes(bytes).map_err(|_| ProtocolError::InvalidPacketLength {
            expected: Self::SIZE,
            actual: bytes.len(),
        })?;
        if datagram.packet_type != DatagramType::UplinkHid as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(datagram.packet_type));
        }
        if datagram.count as usize > MAX_HID_EVENTS {
            return Err(ProtocolError::InvalidHidEventCount(datagram.count));
        }
        Ok(datagram)
    }

    /// Number of valid events carried (`0..=4`).
    #[inline]
    pub fn clamped_event_count(&self) -> usize {
        (self.count as usize).min(MAX_HID_EVENTS)
    }

    /// Iterate the HID events carried by this datagram in order.
    pub fn iter_events(&self) -> impl Iterator<Item = HidEvent> + '_ {
        self.events.iter().take(self.clamped_event_count()).copied().map(HidEvent::from)
    }
}

/// Packed little-endian wire representation of a single raw HID event (8 bytes).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct WireHidEvent {
    pub ev_type: U16,
    pub code: U16,
    pub value: I32,
}

const _: () = assert!(core::mem::size_of::<WireHidEvent>() == 8);

impl From<HidEvent> for WireHidEvent {
    #[inline]
    fn from(e: HidEvent) -> Self {
        Self {
            ev_type: U16::new(e.ev_type),
            code: U16::new(e.code),
            value: I32::new(e.value),
        }
    }
}

impl From<WireHidEvent> for HidEvent {
    #[inline]
    fn from(w: WireHidEvent) -> Self {
        Self {
            ev_type: w.ev_type.get(),
            code: w.code.get(),
            value: w.value.get(),
        }
    }
}

/// Fixed 20-byte zero-copy header preceding video slice payloads (`<= 1180` bytes).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct DownlinkVideoSliceHeader {
    pub packet_type: u8,
    pub flags: u8,
    pub frame_id: U32,
    pub ack_input_seq: U32,
    pub host_encode_ts_us: U32,
    pub slice_idx: U16,
    pub total_data_slices: U16,
    pub fec_parity_slices: U16,
}

const _: () = assert!(core::mem::size_of::<DownlinkVideoSliceHeader>() == 20);

impl DownlinkVideoSliceHeader {
    /// Exact serialized header size in bytes.
    pub const SIZE: usize = 20;

    /// Construct a video slice header in little-endian wire layout.
    pub fn new(
        frame_id: u32,
        ack_input_seq: u32,
        host_encode_ts_us: u32,
        slice_idx: u16,
        total_data_slices: u16,
        fec_parity_slices: u16,
        flags: u8,
    ) -> Self {
        Self {
            packet_type: DatagramType::DownlinkVideoSlice as u8,
            flags,
            frame_id: U32::new(frame_id),
            ack_input_seq: U32::new(ack_input_seq),
            host_encode_ts_us: U32::new(host_encode_ts_us),
            slice_idx: U16::new(slice_idx),
            total_data_slices: U16::new(total_data_slices),
            fec_parity_slices: U16::new(fec_parity_slices),
        }
    }

    /// Encode this header followed by `payload` into `out`.
    pub fn encode_slice(&self, payload: &[u8], out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        if payload.len() > MAX_VIDEO_SLICE_PAYLOAD {
            return Err(ProtocolError::SlicePayloadTooLarge {
                size: payload.len(),
                max: MAX_VIDEO_SLICE_PAYLOAD,
            });
        }
        out.clear();
        out.reserve(Self::SIZE + payload.len());
        out.extend_from_slice(self.as_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }

    /// Zero-copy split of a received video slice datagram into header and payload slice.
    pub fn split_from_wire_bytes(bytes: &[u8]) -> Result<(&Self, &[u8]), ProtocolError> {
        if bytes.len() < Self::SIZE {
            return Err(ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let (header, payload) =
            Self::ref_from_prefix(bytes).map_err(|_| ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            })?;
        if header.packet_type != DatagramType::DownlinkVideoSlice as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(header.packet_type));
        }
        if payload.len() > MAX_VIDEO_SLICE_PAYLOAD {
            return Err(ProtocolError::SlicePayloadTooLarge {
                size: payload.len(),
                max: MAX_VIDEO_SLICE_PAYLOAD,
            });
        }
        Ok((header, payload))
    }
}

/// Fixed 24-byte zero-copy client telemetry and recovery feedback datagram (`0x03`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct UplinkFeedbackDatagram {
    pub packet_type: u8,
    pub flags: u8,
    pub frames_dropped: U16,
    pub ack_frame_id: U32,
    pub ack_input_seq: U32,
    pub host_encode_ts_us: U32,
    pub client_recv_ts_us: U32,
    pub client_decode_ts_us: U32,
}

const _: () = assert!(core::mem::size_of::<UplinkFeedbackDatagram>() == 24);

impl UplinkFeedbackDatagram {
    /// Exact serialized size in bytes.
    pub const SIZE: usize = 24;

    pub fn new(
        ack_frame_id: u32,
        ack_input_seq: u32,
        host_encode_ts_us: u32,
        client_recv_ts_us: u32,
        client_decode_ts_us: u32,
        frames_dropped: u16,
        flags: u8,
    ) -> Self {
        Self {
            packet_type: DatagramType::UplinkFeedback as u8,
            flags,
            frames_dropped: U16::new(frames_dropped),
            ack_frame_id: U32::new(ack_frame_id),
            ack_input_seq: U32::new(ack_input_seq),
            host_encode_ts_us: U32::new(host_encode_ts_us),
            client_recv_ts_us: U32::new(client_recv_ts_us),
            client_decode_ts_us: U32::new(client_decode_ts_us),
        }
    }

    #[inline]
    pub fn as_wire_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<&Self, ProtocolError> {
        if bytes.len() != Self::SIZE {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let dgram = Self::ref_from_bytes(bytes).map_err(|_| ProtocolError::InvalidPacketLength {
            expected: Self::SIZE,
            actual: bytes.len(),
        })?;
        if dgram.packet_type != DatagramType::UplinkFeedback as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(dgram.packet_type));
        }
        Ok(dgram)
    }
}

/// Fixed 16-byte zero-copy header preceding encoded Opus audio frames (`0x04`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct DownlinkAudioHeader {
    pub packet_type: u8,
    pub flags: u8,
    pub sample_rate_khz: u8,
    pub channels: u8,
    pub seq_id: U32,
    pub host_ts_us: U32,
    pub frame_samples: U16,
    pub payload_len: U16,
}

const _: () = assert!(core::mem::size_of::<DownlinkAudioHeader>() == 16);

impl DownlinkAudioHeader {
    pub const SIZE: usize = 16;

    pub fn new(
        seq_id: u32,
        host_ts_us: u32,
        sample_rate_khz: u8,
        channels: u8,
        frame_samples: u16,
        payload_len: u16,
        flags: u8,
    ) -> Self {
        Self {
            packet_type: DatagramType::DownlinkAudio as u8,
            flags,
            sample_rate_khz,
            channels,
            seq_id: U32::new(seq_id),
            host_ts_us: U32::new(host_ts_us),
            frame_samples: U16::new(frame_samples),
            payload_len: U16::new(payload_len),
        }
    }

    pub fn encode_packet(&self, payload: &[u8], out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        if payload.len() > MAX_AUDIO_PAYLOAD || payload.len() != self.payload_len.get() as usize {
            return Err(ProtocolError::SlicePayloadTooLarge {
                size: payload.len(),
                max: MAX_AUDIO_PAYLOAD,
            });
        }
        out.clear();
        out.reserve(Self::SIZE + payload.len());
        out.extend_from_slice(self.as_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }

    pub fn split_from_wire_bytes(bytes: &[u8]) -> Result<(&Self, &[u8]), ProtocolError> {
        if bytes.len() < Self::SIZE {
            return Err(ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let (hdr, payload) =
            Self::ref_from_prefix(bytes).map_err(|_| ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            })?;
        if hdr.packet_type != DatagramType::DownlinkAudio as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(hdr.packet_type));
        }
        let expected_len = usize::from(hdr.payload_len.get());
        if expected_len > MAX_AUDIO_PAYLOAD || payload.len() != expected_len {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE + expected_len,
                actual: bytes.len(),
            });
        }
        Ok((hdr, payload))
    }
}

/// Fixed 28-byte zero-copy SCReAM OWD-gradient and packet-loss feedback datagram (`0x06`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct UplinkNetworkFeedbackDatagram {
    pub packet_type: u8,
    pub flags: u8,
    pub loss_permille: U16,
    pub fec_recovered_slices: U16,
    pub reserved: U16,
    pub ack_seq: U32,
    pub highest_frame_id: U32,
    pub owd_qdelay_us: U32,
    pub owd_trend_us_per_s: I32,
    pub rx_bitrate_kbps: U32,
}

const _: () = assert!(core::mem::size_of::<UplinkNetworkFeedbackDatagram>() == 28);

impl UplinkNetworkFeedbackDatagram {
    pub const SIZE: usize = 28;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ack_seq: u32,
        highest_frame_id: u32,
        owd_qdelay_us: u32,
        owd_trend_us_per_s: i32,
        rx_bitrate_kbps: u32,
        loss_permille: u16,
        fec_recovered_slices: u16,
        flags: u8,
    ) -> Self {
        Self {
            packet_type: DatagramType::UplinkNetworkFeedback as u8,
            flags,
            loss_permille: U16::new(loss_permille),
            fec_recovered_slices: U16::new(fec_recovered_slices),
            reserved: U16::new(0),
            ack_seq: U32::new(ack_seq),
            highest_frame_id: U32::new(highest_frame_id),
            owd_qdelay_us: U32::new(owd_qdelay_us),
            owd_trend_us_per_s: I32::new(owd_trend_us_per_s),
            rx_bitrate_kbps: U32::new(rx_bitrate_kbps),
        }
    }

    #[inline]
    pub fn as_wire_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<&Self, ProtocolError> {
        if bytes.len() != Self::SIZE {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let dgram = Self::ref_from_bytes(bytes).map_err(|_| ProtocolError::InvalidPacketLength {
            expected: Self::SIZE,
            actual: bytes.len(),
        })?;
        if dgram.packet_type != DatagramType::UplinkNetworkFeedback as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(dgram.packet_type));
        }
        Ok(dgram)
    }
}

/// Fixed 12-byte zero-copy header preceding compressed HUD mask updates (`0x05`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct DownlinkHudMaskHeader {
    pub packet_type: u8,
    pub flags: u8,
    pub grid_w: u8,
    pub grid_h: u8,
    pub mask_seq: U32,
    pub payload_len: U16,
    pub active_tiles: U16,
}

const _: () = assert!(core::mem::size_of::<DownlinkHudMaskHeader>() == 12);

impl DownlinkHudMaskHeader {
    pub const SIZE: usize = 12;

    pub fn new(
        mask_seq: u32,
        grid_w: u8,
        grid_h: u8,
        payload_len: u16,
        active_tiles: u16,
        flags: u8,
    ) -> Self {
        Self {
            packet_type: DatagramType::DownlinkHudMask as u8,
            flags,
            grid_w,
            grid_h,
            mask_seq: U32::new(mask_seq),
            payload_len: U16::new(payload_len),
            active_tiles: U16::new(active_tiles),
        }
    }

    pub fn encode_packet(&self, payload: &[u8], out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        if payload.len() > crate::hud_mask::MAX_HUD_MASK_PAYLOAD
            || payload.len() != usize::from(self.payload_len.get())
        {
            return Err(ProtocolError::SlicePayloadTooLarge {
                size: payload.len(),
                max: crate::hud_mask::MAX_HUD_MASK_PAYLOAD,
            });
        }
        out.clear();
        out.reserve(Self::SIZE + payload.len());
        out.extend_from_slice(self.as_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }

    pub fn split_from_wire_bytes(bytes: &[u8]) -> Result<(&Self, &[u8]), ProtocolError> {
        if bytes.len() < Self::SIZE {
            return Err(ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let (hdr, payload) =
            Self::ref_from_prefix(bytes).map_err(|_| ProtocolError::PacketTooShort {
                minimum: Self::SIZE,
                actual: bytes.len(),
            })?;
        if hdr.packet_type != DatagramType::DownlinkHudMask as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(hdr.packet_type));
        }
        let expected_len = usize::from(hdr.payload_len.get());
        if expected_len > crate::hud_mask::MAX_HUD_MASK_PAYLOAD || payload.len() != expected_len {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE + expected_len,
                actual: bytes.len(),
            });
        }
        Ok((hdr, payload))
    }
}

/// Fixed 24-byte zero-copy host optical-flow camera-gain & confidence update (`0x07`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct DownlinkWarpTelemetryDatagram {
    pub packet_type: u8,
    pub flags: u8,
    pub confidence_permille: U16,
    pub seq_id: U32,
    /// Calibrated X UV sample velocity per unit normalized stick, in `1e-3 UV/s` (milli-UV/s).
    pub gain_x_milli_uv_per_s: I32,
    /// Calibrated Y UV sample velocity per unit normalized stick, in `1e-3 UV/s` (milli-UV/s).
    pub gain_y_milli_uv_per_s: I32,
    pub est_lag_us: U32,
    pub median_flow_x_px_x100: I16,
    pub median_flow_y_px_x100: I16,
}

const _: () = assert!(core::mem::size_of::<DownlinkWarpTelemetryDatagram>() == 24);

impl DownlinkWarpTelemetryDatagram {
    pub const SIZE: usize = 24;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        seq_id: u32,
        gain_x_uv_per_s: f32,
        gain_y_uv_per_s: f32,
        est_lag_us: u32,
        confidence: f32,
        median_flow_x_px: f32,
        median_flow_y_px: f32,
        flags: u8,
    ) -> Self {
        let gx = (gain_x_uv_per_s.clamp(-10.0, 10.0) * 1000.0).round() as i32;
        let gy = (gain_y_uv_per_s.clamp(-10.0, 10.0) * 1000.0).round() as i32;
        let conf = (confidence.clamp(0.0, 1.0) * 1000.0).round() as u16;
        let fx = (median_flow_x_px.clamp(-300.0, 300.0) * 100.0).round() as i16;
        let fy = (median_flow_y_px.clamp(-300.0, 300.0) * 100.0).round() as i16;
        Self {
            packet_type: DatagramType::DownlinkWarpTelemetry as u8,
            flags,
            confidence_permille: U16::new(conf),
            seq_id: U32::new(seq_id),
            gain_x_milli_uv_per_s: I32::new(gx),
            gain_y_milli_uv_per_s: I32::new(gy),
            est_lag_us: U32::new(est_lag_us),
            median_flow_x_px_x100: I16::new(fx),
            median_flow_y_px_x100: I16::new(fy),
        }
    }

    #[inline]
    pub fn gain_x_uv_per_s(&self) -> f32 {
        self.gain_x_milli_uv_per_s.get() as f32 / 1000.0
    }

    #[inline]
    pub fn gain_y_uv_per_s(&self) -> f32 {
        self.gain_y_milli_uv_per_s.get() as f32 / 1000.0
    }

    #[inline]
    pub fn confidence(&self) -> f32 {
        f32::from(self.confidence_permille.get()) / 1000.0
    }

    #[inline]
    pub fn as_wire_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<&Self, ProtocolError> {
        if bytes.len() != Self::SIZE {
            return Err(ProtocolError::InvalidPacketLength {
                expected: Self::SIZE,
                actual: bytes.len(),
            });
        }
        let dgram = Self::ref_from_bytes(bytes).map_err(|_| ProtocolError::InvalidPacketLength {
            expected: Self::SIZE,
            actual: bytes.len(),
        })?;
        if dgram.packet_type != DatagramType::DownlinkWarpTelemetry as u8 {
            return Err(ProtocolError::UnexpectedDatagramType(dgram.packet_type));
        }
        Ok(dgram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_struct_sizes_match_spec() {
        assert_eq!(core::mem::size_of::<WireInputState>(), 12);
        assert_eq!(core::mem::size_of::<UplinkInputDatagram>(), 58);
        assert_eq!(core::mem::size_of::<DownlinkVideoSliceHeader>(), 20);
        assert_eq!(core::mem::size_of::<WireHidEvent>(), 8);
        assert_eq!(core::mem::size_of::<UplinkHidDatagram>(), 44);
        assert_eq!(UplinkHidDatagram::SIZE, 44);
        assert_eq!(UplinkInputDatagram::SIZE, 58);
        assert_eq!(DownlinkVideoSliceHeader::SIZE + MAX_VIDEO_SLICE_PAYLOAD, 1200);
    }

    #[test]
    fn uplink_input_roundtrip_and_oldest_first_iteration() {
        let s1 = InputState {
            buttons: 0x0001,
            lx: -32768,
            ly: 123,
            ..Default::default()
        };
        let s2 = InputState {
            buttons: 0x0000,
            lx: -1024,
            ly: 456,
            ..Default::default()
        };
        let s3 = InputState {
            buttons: 0x0004,
            lx: 1,
            ry: -2,
            ..Default::default()
        };
        let s4 = InputState {
            buttons: 0x0008,
            lt: 255,
            rt: 128,
            lx: 32767,
            ly: -32768,
            rx: 42,
            ry: -42,
        };

        let pkt = UplinkInputDatagram::new(104, 999_001, s4, &[s3, s2, s1]);
        let bytes = pkt.as_wire_bytes();
        assert_eq!(bytes.len(), 58);
        assert_eq!(bytes[0], DatagramType::UplinkInput as u8);
        assert_eq!(&bytes[1..5], &104u32.to_le_bytes());

        let decoded = UplinkInputDatagram::from_wire_bytes(bytes).unwrap();
        assert_eq!(decoded.seq_id.get(), 104);
        assert_eq!(decoded.client_time_us.get(), 999_001);
        assert_eq!(decoded.history_count, 3);

        let ordered: Vec<(u32, InputState)> = decoded.iter_snapshots_oldest_first().collect();
        assert_eq!(ordered, vec![(101, s1), (102, s2), (103, s3), (104, s4)]);
    }

    #[test]
    fn uplink_input_rejects_malformed_packets() {
        assert_eq!(
            UplinkInputDatagram::from_wire_bytes(&[0u8; 57]),
            Err(ProtocolError::InvalidPacketLength {
                expected: 58,
                actual: 57
            })
        );

        let mut bad_type = [0u8; 58];
        bad_type[0] = 0x7f;
        assert_eq!(
            UplinkInputDatagram::from_wire_bytes(&bad_type),
            Err(ProtocolError::UnexpectedDatagramType(0x7f))
        );

        let pkt = UplinkInputDatagram::new(1, 0, InputState::default(), &[]);
        let mut bad_hist = pkt.as_wire_bytes().to_vec();
        bad_hist[21] = 4;
        assert_eq!(
            UplinkInputDatagram::from_wire_bytes(&bad_hist),
            Err(ProtocolError::InvalidHistoryCount(4))
        );
    }

    #[test]
    fn downlink_video_slice_roundtrip_and_limits() {
        let hdr = DownlinkVideoSliceHeader::new(
            77,
            104,
            123_456,
            2,
            16,
            3,
            VIDEO_FLAG_INTRA_REFRESH | VIDEO_FLAG_END_OF_FRAME,
        );
        let payload = vec![0xAB; MAX_VIDEO_SLICE_PAYLOAD];
        let mut buf = Vec::new();
        hdr.encode_slice(&payload, &mut buf).unwrap();
        assert_eq!(buf.len(), 1200);

        let (parsed_hdr, parsed_payload) =
            DownlinkVideoSliceHeader::split_from_wire_bytes(&buf).unwrap();
        assert_eq!(parsed_hdr.frame_id.get(), 77);
        assert_eq!(parsed_hdr.ack_input_seq.get(), 104);
        assert_eq!(parsed_hdr.host_encode_ts_us.get(), 123_456);
        assert_eq!(parsed_hdr.slice_idx.get(), 2);
        assert_eq!(parsed_hdr.total_data_slices.get(), 16);
        assert_eq!(parsed_hdr.fec_parity_slices.get(), 3);
        assert_eq!(
            parsed_hdr.flags,
            VIDEO_FLAG_INTRA_REFRESH | VIDEO_FLAG_END_OF_FRAME
        );
        assert_eq!(parsed_payload, payload.as_slice());

        let too_big = vec![0u8; MAX_VIDEO_SLICE_PAYLOAD + 1];
        assert_eq!(
            hdr.encode_slice(&too_big, &mut buf),
            Err(ProtocolError::SlicePayloadTooLarge {
                size: MAX_VIDEO_SLICE_PAYLOAD + 1,
                max: MAX_VIDEO_SLICE_PAYLOAD,
            })
        );
    }

    #[test]
    fn uplink_feedback_roundtrip_and_size() {
        assert_eq!(core::mem::size_of::<UplinkFeedbackDatagram>(), 24);
        let fb = UplinkFeedbackDatagram::new(
            42,
            1009,
            10_000,
            25_000,
            27_500,
            3,
            FEEDBACK_FLAG_REQUEST_IDR,
        );
        let bytes = fb.as_wire_bytes();
        assert_eq!(bytes.len(), UplinkFeedbackDatagram::SIZE);
        let decoded = UplinkFeedbackDatagram::from_wire_bytes(bytes).unwrap();
        assert_eq!(decoded.ack_frame_id.get(), 42);
        assert_eq!(decoded.ack_input_seq.get(), 1009);
        assert_eq!(decoded.host_encode_ts_us.get(), 10_000);
        assert_eq!(decoded.client_recv_ts_us.get(), 25_000);
        assert_eq!(decoded.client_decode_ts_us.get(), 27_500);
        assert_eq!(decoded.frames_dropped.get(), 3);
        assert_eq!(decoded.flags, FEEDBACK_FLAG_REQUEST_IDR);
    }

    #[test]
    fn downlink_audio_and_network_feedback_roundtrip() {
        assert_eq!(core::mem::size_of::<DownlinkAudioHeader>(), 16);
        assert_eq!(core::mem::size_of::<UplinkNetworkFeedbackDatagram>(), 28);

        let opus_pkt = vec![0xFC, 0x11, 0x22, 0x33, 0x44];
        let hdr = DownlinkAudioHeader::new(9, 44_000, 48, 2, 960, opus_pkt.len() as u16, 0);
        let mut wire = Vec::new();
        hdr.encode_packet(&opus_pkt, &mut wire).unwrap();
        let (parsed_hdr, parsed_payload) = DownlinkAudioHeader::split_from_wire_bytes(&wire).unwrap();
        assert_eq!(parsed_hdr.seq_id.get(), 9);
        assert_eq!(parsed_hdr.frame_samples.get(), 960);
        assert_eq!(parsed_payload, opus_pkt.as_slice());

        let silence = DownlinkAudioHeader::new(10, 240_000, 48, 2, 960, 0, AUDIO_FLAG_SILENCE);
        silence.encode_packet(&[], &mut wire).unwrap();
        let (sil_hdr, sil_pl) = DownlinkAudioHeader::split_from_wire_bytes(&wire).unwrap();
        assert_eq!(sil_hdr.flags, AUDIO_FLAG_SILENCE);
        assert!(sil_pl.is_empty());

        let net = UplinkNetworkFeedbackDatagram::new(
            5,
            120,
            18_500,
            -4_200,
            3_100,
            25,
            3,
            FEEDBACK_NET_FLAG_FEC_ACTIVE,
        );
        let parsed_net = UplinkNetworkFeedbackDatagram::from_wire_bytes(net.as_wire_bytes()).unwrap();
        assert_eq!(parsed_net.ack_seq.get(), 5);
        assert_eq!(parsed_net.owd_trend_us_per_s.get(), -4_200);
        assert_eq!(parsed_net.fec_recovered_slices.get(), 3);
    }

    #[test]
    fn downlink_hud_mask_and_warp_telemetry_roundtrip() {
        assert_eq!(core::mem::size_of::<DownlinkHudMaskHeader>(), 12);
        assert_eq!(core::mem::size_of::<DownlinkWarpTelemetryDatagram>(), 24);

        let payload = vec![0x84, 0x0A, 0x82];
        let hdr = DownlinkHudMaskHeader::new(11, 128, 72, payload.len() as u16, 6, HUD_MASK_FLAG_ENABLED);
        let mut wire = Vec::new();
        hdr.encode_packet(&payload, &mut wire).unwrap();
        let (ph, pp) = DownlinkHudMaskHeader::split_from_wire_bytes(&wire).unwrap();
        assert_eq!(ph.mask_seq.get(), 11);
        assert_eq!(ph.grid_w, 128);
        assert_eq!(ph.grid_h, 72);
        assert_eq!(ph.active_tiles.get(), 6);
        assert_eq!(pp, payload.as_slice());

        let wt = DownlinkWarpTelemetryDatagram::new(
            77,
            0.845,
            -0.412,
            34_000,
            0.91,
            -3.25,
            1.5,
            WARP_FLAG_LOCKED | WARP_FLAG_PANNING,
        );
        let dec = DownlinkWarpTelemetryDatagram::from_wire_bytes(wt.as_wire_bytes()).unwrap();
        assert_eq!(dec.seq_id.get(), 77);
        assert!((dec.gain_x_uv_per_s() - 0.845).abs() < 0.002);
        assert!((dec.gain_y_uv_per_s() - (-0.412)).abs() < 0.002);
        assert_eq!(dec.est_lag_us.get(), 34_000);
        assert!((dec.confidence() - 0.91).abs() < 0.002);
        assert_eq!(dec.flags, WARP_FLAG_LOCKED | WARP_FLAG_PANNING);
    }

    #[test]
    fn uplink_hid_datagram_roundtrip_preserves_signed_deltas_and_limits() {
        use crate::hid::{btn, key, rel, HidEvent};

        let events = [
            HidEvent::rel(rel::X, -37),
            HidEvent::rel(rel::Y, 12),
            HidEvent::key(btn::LEFT, true),
            HidEvent::key(key::ENTER, false),
        ];
        let dg = UplinkHidDatagram::new(7, 1_234_567, &events);
        assert_eq!(dg.count, 4);
        assert_eq!(dg.as_wire_bytes().len(), UplinkHidDatagram::SIZE);

        let parsed = UplinkHidDatagram::from_wire_bytes(dg.as_wire_bytes()).unwrap();
        assert_eq!(parsed.seq_id.get(), 7);
        assert_eq!(parsed.client_time_us.get(), 1_234_567);
        let decoded: Vec<HidEvent> = parsed.iter_events().collect();
        assert_eq!(decoded, events.to_vec());
        assert_eq!(decoded[0].value, -37);

        // Oversized event slices are truncated to the wire capacity.
        let many = [HidEvent::default(); 9];
        let dg = UplinkHidDatagram::new(0, 0, &many);
        assert_eq!(dg.count as usize, crate::hid::MAX_HID_EVENTS);

        // Wrong length and wrong discriminant are rejected.
        assert!(UplinkHidDatagram::from_wire_bytes(&[0u8; 10]).is_err());
        let mut bytes = dg.as_wire_bytes().to_vec();
        bytes[0] = crate::wire::DatagramType::UplinkInput as u8;
        assert!(UplinkHidDatagram::from_wire_bytes(&bytes).is_err());
    }

    #[test]
    fn uplink_hid_datagram_rejects_excessive_event_count() {
        let dg = UplinkHidDatagram::new(1, 2, &[]);
        let mut bytes = dg.as_wire_bytes().to_vec();
        // count field is the second byte.
        bytes[1] = 9;
        let err = UplinkHidDatagram::from_wire_bytes(&bytes).unwrap_err();
        assert!(matches!(err, ProtocolError::InvalidHidEventCount(9)));
    }
}
