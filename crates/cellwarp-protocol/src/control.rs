//! Length-prefixed binary control messages sent over the reliable QUIC control stream.

use crate::input::InputDeduplicatorStats;
use crate::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig};
use crate::ProtocolError;

/// Maximum serialized payload bytes for a single control message.
pub const MAX_CONTROL_PAYLOAD: usize = 4096;

/// Negotiated Opus stereo audio stream parameters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AudioStreamConfig {
    pub enabled: bool,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u8,
    pub bitrate_kbps: u16,
    pub inband_fec: bool,
    pub silence_suppression: bool,
}

impl Default for AudioStreamConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_ms: 20,
            bitrate_kbps: 48,
            inband_fec: true,
            silence_suppression: true,
        }
    }
}

/// Requested virtual display mode for the host's headless Wayland compositor.
///
/// `width`/`height` describe the client's *nominal* viewport; the host expands it
/// by `overscan_pct` per edge via [`crate::video::overscan_dimensions`] so Phase 4
/// client-side reprojection always has real pixel data at screen edges. The
/// compositor output (and therefore the encoded stream) uses the expanded size.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VirtualOutputMode {
    /// Nominal client viewport width in pixels.
    pub width: u16,
    /// Nominal client viewport height in pixels.
    pub height: u16,
    /// Requested virtual output refresh rate in millihertz (`60000` = 60 Hz).
    pub refresh_mhz: u32,
    /// Extra overscan border percentage per edge (`0..=10`).
    pub overscan_pct: u8,
}

impl Default for VirtualOutputMode {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            refresh_mhz: 60_000,
            overscan_pct: 0,
        }
    }
}

impl VirtualOutputMode {
    /// Bounds-check a requested mode before it reaches the compositor.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !(320..=3840).contains(&self.width) || !(200..=2160).contains(&self.height) {
            return Err(ProtocolError::InvalidVirtualOutputMode {
                width: self.width,
                height: self.height,
                refresh_mhz: self.refresh_mhz,
            });
        }
        // 24 Hz .. 240 Hz, must be a whole number of millihertz.
        if !(24_000..=240_000).contains(&self.refresh_mhz) || !self.refresh_mhz.is_multiple_of(1_000) {
            return Err(ProtocolError::InvalidVirtualOutputMode {
                width: self.width,
                height: self.height,
                refresh_mhz: self.refresh_mhz,
            });
        }
        if self.overscan_pct > 10 {
            return Err(ProtocolError::InvalidControlFrame("overscan_pct exceeds 10"));
        }
        Ok(())
    }

    /// Compositor output size after overscan expansion (`16`-aligned).
    pub fn encoded_dimensions(&self) -> (u16, u16) {
        crate::video::overscan_dimensions(self.width, self.height, self.overscan_pct)
    }

    /// Refresh rate in whole hertz (rounded to nearest).
    pub fn refresh_hz(&self) -> u16 {
        ((self.refresh_mhz + 500) / 1_000) as u16
    }
}

/// QUIC application close code: the client certificate is not paired with this
/// host. Only the pairing exchange (`PairRequest` …) is allowed for such peers.
pub const CLOSE_NOT_PAIRED: u32 = 0x4E50;
/// QUIC application close code: another connection attached to the session
/// (e.g. the phone reconnected after an interface change).
pub const CLOSE_SUPERSEDED: u32 = 0x5355;
/// QUIC application close code: the session was ended (`EndSession`) or the
/// host is shutting down.
pub const CLOSE_SESSION_ENDED: u32 = 0x5345;
/// QUIC application close code: pairing finished (accepted or rejected).
pub const CLOSE_PAIRING_DONE: u32 = 0x5044;

/// Maximum UTF-8 bytes for ids, names, and messages in control payloads.
pub const MAX_CONTROL_STRING: usize = 512;

/// A launchable application from the host's app catalog (`apps.toml`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    /// Stable identifier used in [`ControlMessage::LaunchApp`].
    pub id: String,
    /// Human-readable title for the client UI.
    pub name: String,
    /// Content fingerprint of the app's cover image (`0` = no cover). Clients
    /// cache covers by `(id, cover_etag)` and only fetch on a change.
    pub cover_etag: u64,
}

/// Image encoding of a cover served by [`ControlMessage::AppCoverChunk`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ImageFormat {
    /// No image (the app has no cover).
    #[default]
    None = 0,
    Jpeg = 1,
    Png = 2,
    Webp = 3,
}

impl ImageFormat {
    /// Detect from magic bytes.
    pub fn sniff(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Self::Jpeg
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Self::Png
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Self::Webp
        } else {
            Self::None
        }
    }

    /// File extension (without dot).
    pub fn extension(self) -> &'static str {
        match self {
            Self::None => "bin",
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }
}

impl TryFrom<u8> for ImageFormat {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Jpeg),
            2 => Ok(Self::Png),
            3 => Ok(Self::Webp),
            _ => Err(ProtocolError::InvalidControlFrame("unknown image format")),
        }
    }
}

/// Cover bytes carried per [`ControlMessage::AppCoverChunk`] (fits one control frame).
pub const MAX_COVER_CHUNK: usize = 3_584;

/// Lifecycle state of the session's application.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AppRunState {
    /// No application has been launched in this session.
    #[default]
    Idle = 0,
    Running = 1,
    /// The application exited (`exit_code` is valid).
    Exited = 2,
    /// Launch or stop failed, or the request was refused (`message` explains).
    Failed = 3,
}

impl TryFrom<u8> for AppRunState {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Idle),
            1 => Ok(Self::Running),
            2 => Ok(Self::Exited),
            3 => Ok(Self::Failed),
            _ => Err(ProtocolError::InvalidControlFrame("unknown app run state")),
        }
    }
}

/// Application status inside the host session.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AppStatus {
    /// Catalog id of the app this status describes (empty when none).
    pub app_id: String,
    pub state: AppRunState,
    /// Process id while running (`0` otherwise).
    pub pid: u32,
    /// Exit code when [`AppRunState::Exited`].
    pub exit_code: i32,
    /// Human-readable detail for [`AppRunState::Failed`] (empty otherwise).
    pub message: String,
}

/// Host session summary returned for [`ControlMessage::SessionQuery`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SessionInfo {
    /// `true` when this connection attached to a session that already existed
    /// (the game kept running while the client was away).
    pub resumed: bool,
    /// `true` when the host runs an isolated headless desktop, so apps can be
    /// launched; `false` for desktop capture modes.
    pub can_launch_apps: bool,
    /// Seconds the host keeps the session (and game) alive after a disconnect:
    /// `0` = it ends on disconnect, `u32::MAX` = until `EndSession` / host shutdown.
    pub linger_secs: u32,
    pub app: AppStatus,
    /// v3: whether the host can stream HDR10 ([`crate::video::PixelFormat::Hdr10`]).
    /// `None` is encoded as an absent trailing byte, which is what the host
    /// sends to v1/v2 clients (their decoders reject trailing bytes); decoders
    /// read an absent byte as `None`.
    pub hdr_capable: Option<bool>,
}

/// First protocol version whose [`SessionInfo`] may carry `hdr_capable`.
pub const SESSION_INFO_HDR_MIN_VERSION: u8 = 3;

/// Control messages exchanged over the reliable bidirectional QUIC control stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlMessage {
    ClientHello {
        protocol_version: u8,
        input_rate_hz: u16,
        client_name: String,
    },
    ServerHello {
        protocol_version: u8,
        max_datagram_payload: u16,
        negotiated_input_rate_hz: u16,
    },
    InputStatsRequest,
    InputStatsResponse(InputDeduplicatorStats),
    Ping {
        nonce: u64,
        client_time_us: u64,
    },
    Pong {
        nonce: u64,
        client_time_us: u64,
        host_time_us: u64,
    },
    VideoOffer(VideoStreamConfig),
    VideoAccept(VideoStreamConfig),
    RequestIdr {
        reason_code: u8,
    },
    AudioOffer(AudioStreamConfig),
    AudioAccept(AudioStreamConfig),
    StreamAdaptation {
        target_fps: u16,
        target_bitrate_kbps: u32,
        fec_ratio_permille: u16,
    },
    WarpOffer(WarpStreamConfig),
    WarpAccept(WarpStreamConfig),
    /// Client asks the host to (re)size its headless virtual output.
    VirtualOutputOffer(VirtualOutputMode),
    /// Host confirms the compositor output size it actually applied.
    VirtualOutputAccept {
        width: u16,
        height: u16,
        refresh_mhz: u32,
    },
    /// v2: ask for the current [`SessionInfo`] (resume state + running app).
    SessionQuery,
    /// v2: reply to [`Self::SessionQuery`].
    SessionInfo(SessionInfo),
    /// v2: ask for the host's app catalog.
    ListApps,
    /// v2: reply to [`Self::ListApps`].
    AppList(Vec<AppEntry>),
    /// v2: launch a catalog app in the session. Refused (`Failed`) while a
    /// different app is running; send [`Self::StopApp`] first.
    LaunchApp { app_id: String },
    /// v2: stop the session's running app (the session itself stays up).
    StopApp,
    /// v2: reply to `LaunchApp`/`StopApp`, and pushed unsolicited by the host
    /// whenever the app exits.
    AppStatus(AppStatus),
    /// v2: stop the app and tear the host session down now instead of letting
    /// it linger. The host replies [`Self::SessionEnded`] and closes the
    /// connection with [`CLOSE_SESSION_ENDED`].
    EndSession,
    /// v2: the host ended the session.
    SessionEnded,
    /// v2 pairing step 1 (client → host, first message of an unpaired
    /// connection): the client shows a PIN to the user and starts SPAKE2 with it.
    PairRequest {
        client_name: String,
        /// SPAKE2 (Ed25519 group) message of side A.
        spake_msg: Vec<u8>,
    },
    /// v2 pairing step 2 (host → client), sent once the host user has entered
    /// the PIN: SPAKE2 side-B message plus the host's key confirmation.
    PairChallenge { spake_msg: Vec<u8>, confirm: [u8; 32] },
    /// v2 pairing step 3 (client → host): client key confirmation.
    PairConfirm { confirm: [u8; 32] },
    /// v2 pairing outcome. On success the host has persisted the client
    /// certificate; the client should pin the host fingerprint it saw.
    PairResult { accepted: bool, reason: String },
    /// v2: request an app's cover image. The host replies with one or more
    /// [`Self::AppCoverChunk`]s back-to-back (no per-chunk round trip).
    GetAppCover { app_id: String },
    /// v2: a slice of a cover image. Complete when `offset + data.len() ==
    /// total_len`; `total_len == 0` (with `format == None`) means "no cover".
    AppCoverChunk {
        app_id: String,
        cover_etag: u64,
        format: ImageFormat,
        total_len: u32,
        offset: u32,
        data: Vec<u8>,
    },
}

impl ControlMessage {
    /// Messages the host may send at any time (not as a reply). Clients waiting
    /// for a specific reply should process and skip these.
    pub fn is_async_notification(&self) -> bool {
        matches!(
            self,
            Self::StreamAdaptation { .. } | Self::AppStatus(_) | Self::SessionEnded
        )
    }
}

const TYPE_CLIENT_HELLO: u8 = 0x01;
const TYPE_SERVER_HELLO: u8 = 0x02;
const TYPE_INPUT_STATS_REQUEST: u8 = 0x03;
const TYPE_INPUT_STATS_RESPONSE: u8 = 0x04;
const TYPE_PING: u8 = 0x05;
const TYPE_PONG: u8 = 0x06;
const TYPE_VIDEO_OFFER: u8 = 0x07;
const TYPE_VIDEO_ACCEPT: u8 = 0x08;
const TYPE_REQUEST_IDR: u8 = 0x09;
const TYPE_AUDIO_OFFER: u8 = 0x0A;
const TYPE_AUDIO_ACCEPT: u8 = 0x0B;
const TYPE_STREAM_ADAPTATION: u8 = 0x0C;
const TYPE_WARP_OFFER: u8 = 0x0D;
const TYPE_WARP_ACCEPT: u8 = 0x0E;
const TYPE_VIRTUAL_OUTPUT_OFFER: u8 = 0x0F;
const TYPE_VIRTUAL_OUTPUT_ACCEPT: u8 = 0x10;
const TYPE_SESSION_QUERY: u8 = 0x11;
const TYPE_SESSION_INFO: u8 = 0x12;
const TYPE_LIST_APPS: u8 = 0x13;
const TYPE_APP_LIST: u8 = 0x14;
const TYPE_LAUNCH_APP: u8 = 0x15;
const TYPE_STOP_APP: u8 = 0x16;
const TYPE_APP_STATUS: u8 = 0x17;
const TYPE_END_SESSION: u8 = 0x18;
const TYPE_SESSION_ENDED: u8 = 0x19;
const TYPE_PAIR_REQUEST: u8 = 0x1A;
const TYPE_PAIR_CHALLENGE: u8 = 0x1B;
const TYPE_PAIR_CONFIRM: u8 = 0x1C;
const TYPE_PAIR_RESULT: u8 = 0x1D;
const TYPE_GET_APP_COVER: u8 = 0x1E;
const TYPE_APP_COVER_CHUNK: u8 = 0x1F;

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
    encode_bytes(s.as_bytes(), MAX_CONTROL_STRING, out)
}

fn encode_bytes(b: &[u8], max: usize, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
    if b.len() > max {
        return Err(ProtocolError::InvalidControlFrame("string/bytes field too long"));
    }
    out.extend_from_slice(&(b.len() as u16).to_le_bytes());
    out.extend_from_slice(b);
    Ok(())
}

fn read_bytes(buf: &[u8], off: &mut usize, max: usize) -> Result<Vec<u8>, ProtocolError> {
    let len = read_u16(buf, off)? as usize;
    if len > max {
        return Err(ProtocolError::InvalidControlFrame("string/bytes field too long"));
    }
    let slice = buf
        .get(*off..*off + len)
        .ok_or(ProtocolError::InvalidControlFrame("truncated string/bytes"))?;
    *off += len;
    Ok(slice.to_vec())
}

fn read_str(buf: &[u8], off: &mut usize) -> Result<String, ProtocolError> {
    String::from_utf8(read_bytes(buf, off, MAX_CONTROL_STRING)?).map_err(|_| ProtocolError::InvalidUtf8)
}

fn read_arr32(buf: &[u8], off: &mut usize) -> Result<[u8; 32], ProtocolError> {
    let slice = buf
        .get(*off..*off + 32)
        .ok_or(ProtocolError::InvalidControlFrame("truncated 32-byte field"))?;
    *off += 32;
    Ok(slice.try_into().expect("32-byte slice"))
}

fn encode_app_status(st: &AppStatus, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
    encode_str(&st.app_id, out)?;
    out.push(st.state as u8);
    out.extend_from_slice(&st.pid.to_le_bytes());
    out.extend_from_slice(&st.exit_code.to_le_bytes());
    encode_str(&st.message, out)
}

fn decode_app_status(buf: &[u8], off: &mut usize) -> Result<AppStatus, ProtocolError> {
    Ok(AppStatus {
        app_id: read_str(buf, off)?,
        state: AppRunState::try_from(read_u8(buf, off)?)?,
        pid: read_u32(buf, off)?,
        exit_code: read_u32(buf, off)? as i32,
        message: read_str(buf, off)?,
    })
}

/// SPAKE2 messages are 33 bytes; leave headroom for other groups.
const MAX_SPAKE_MSG: usize = 128;

fn encode_video_config(cfg: &VideoStreamConfig, out: &mut Vec<u8>) {
    out.push(cfg.codec as u8);
    out.push(cfg.pixel_format as u8);
    out.extend_from_slice(&cfg.width.to_le_bytes());
    out.extend_from_slice(&cfg.height.to_le_bytes());
    out.extend_from_slice(&cfg.fps.to_le_bytes());
    out.extend_from_slice(&cfg.bitrate_kbps.to_le_bytes());
    out.extend_from_slice(&cfg.intra_refresh_frames.to_le_bytes());
    out.push(cfg.roi_preset as u8);
}

fn decode_video_config(buf: &[u8], off: &mut usize) -> Result<VideoStreamConfig, ProtocolError> {
    let codec = VideoCodec::try_from(read_u8(buf, off)?)?;
    let pixel_format = PixelFormat::try_from(read_u8(buf, off)?)?;
    let width = read_u16(buf, off)?;
    let height = read_u16(buf, off)?;
    let fps = read_u16(buf, off)?;
    let bitrate_kbps = read_u32(buf, off)?;
    let intra_refresh_frames = read_u16(buf, off)?;
    let roi_preset = RoiPreset::try_from(read_u8(buf, off)?)?;
    Ok(VideoStreamConfig {
        codec,
        pixel_format,
        width,
        height,
        fps,
        bitrate_kbps,
        intra_refresh_frames,
        roi_preset,
    })
}

fn encode_audio_config(cfg: &AudioStreamConfig, out: &mut Vec<u8>) {
    out.push(u8::from(cfg.enabled));
    out.extend_from_slice(&cfg.sample_rate_hz.to_le_bytes());
    out.push(cfg.channels);
    out.push(cfg.frame_duration_ms);
    out.extend_from_slice(&cfg.bitrate_kbps.to_le_bytes());
    out.push(u8::from(cfg.inband_fec));
    out.push(u8::from(cfg.silence_suppression));
}

fn decode_audio_config(buf: &[u8], off: &mut usize) -> Result<AudioStreamConfig, ProtocolError> {
    Ok(AudioStreamConfig {
        enabled: read_u8(buf, off)? != 0,
        sample_rate_hz: read_u32(buf, off)?,
        channels: read_u8(buf, off)?,
        frame_duration_ms: read_u8(buf, off)?,
        bitrate_kbps: read_u16(buf, off)?,
        inband_fec: read_u8(buf, off)? != 0,
        silence_suppression: read_u8(buf, off)? != 0,
    })
}

fn encode_warp_config(cfg: &WarpStreamConfig, out: &mut Vec<u8>) {
    out.push(u8::from(cfg.enabled));
    out.push(cfg.overscan_pct);
    out.extend_from_slice(&cfg.fov_deg.to_le_bytes());
    out.push(u8::from(cfg.hud_mask_enabled));
    out.push(cfg.hud_grid_w);
    out.push(cfg.hud_grid_h);
    out.extend_from_slice(&cfg.nominal_width.to_le_bytes());
    out.extend_from_slice(&cfg.nominal_height.to_le_bytes());
}

fn decode_warp_config(buf: &[u8], off: &mut usize) -> Result<WarpStreamConfig, ProtocolError> {
    Ok(WarpStreamConfig {
        enabled: read_u8(buf, off)? != 0,
        overscan_pct: read_u8(buf, off)?,
        fov_deg: read_u16(buf, off)?,
        hud_mask_enabled: read_u8(buf, off)? != 0,
        hud_grid_w: read_u8(buf, off)?,
        hud_grid_h: read_u8(buf, off)?,
        nominal_width: read_u16(buf, off)?,
        nominal_height: read_u16(buf, off)?,
    })
}

fn encode_virtual_output_mode(mode: &VirtualOutputMode, out: &mut Vec<u8>) {
    out.extend_from_slice(&mode.width.to_le_bytes());
    out.extend_from_slice(&mode.height.to_le_bytes());
    out.extend_from_slice(&mode.refresh_mhz.to_le_bytes());
    out.push(mode.overscan_pct);
}

fn decode_virtual_output_mode(buf: &[u8], off: &mut usize) -> Result<VirtualOutputMode, ProtocolError> {
    Ok(VirtualOutputMode {
        width: read_u16(buf, off)?,
        height: read_u16(buf, off)?,
        refresh_mhz: read_u32(buf, off)?,
        overscan_pct: read_u8(buf, off)?,
    })
}

fn read_u8(buf: &[u8], off: &mut usize) -> Result<u8, ProtocolError> {
    let b = *buf
        .get(*off)
        .ok_or(ProtocolError::InvalidControlFrame("truncated u8"))?;
    *off += 1;
    Ok(b)
}

fn read_u16(buf: &[u8], off: &mut usize) -> Result<u16, ProtocolError> {
    let slice = buf
        .get(*off..*off + 2)
        .ok_or(ProtocolError::InvalidControlFrame("truncated u16"))?;
    *off += 2;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(buf: &[u8], off: &mut usize) -> Result<u32, ProtocolError> {
    let slice = buf
        .get(*off..*off + 4)
        .ok_or(ProtocolError::InvalidControlFrame("truncated u32"))?;
    *off += 4;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(buf: &[u8], off: &mut usize) -> Result<u64, ProtocolError> {
    let slice = buf
        .get(*off..*off + 8)
        .ok_or(ProtocolError::InvalidControlFrame("truncated u64"))?;
    *off += 8;
    Ok(u64::from_le_bytes(slice.try_into().unwrap()))
}

impl ControlMessage {
    /// Encode as `[msg_type: u8][payload_len: u16 LE][payload]`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut payload = Vec::with_capacity(64);
        let msg_type = match self {
            Self::ClientHello {
                protocol_version,
                input_rate_hz,
                client_name,
            } => {
                let name_bytes = client_name.as_bytes();
                let name_len = u16::try_from(name_bytes.len())
                    .map_err(|_| ProtocolError::InvalidControlFrame("client_name too long"))?;
                payload.push(*protocol_version);
                payload.extend_from_slice(&input_rate_hz.to_le_bytes());
                payload.extend_from_slice(&name_len.to_le_bytes());
                payload.extend_from_slice(name_bytes);
                TYPE_CLIENT_HELLO
            }
            Self::ServerHello {
                protocol_version,
                max_datagram_payload,
                negotiated_input_rate_hz,
            } => {
                payload.push(*protocol_version);
                payload.extend_from_slice(&max_datagram_payload.to_le_bytes());
                payload.extend_from_slice(&negotiated_input_rate_hz.to_le_bytes());
                TYPE_SERVER_HELLO
            }
            Self::InputStatsRequest => TYPE_INPUT_STATS_REQUEST,
            Self::InputStatsResponse(stats) => {
                payload.extend_from_slice(&stats.received_datagrams.to_le_bytes());
                payload.extend_from_slice(&stats.applied_snapshots.to_le_bytes());
                payload.extend_from_slice(&stats.recovered_from_history.to_le_bytes());
                payload.extend_from_slice(&stats.duplicates_ignored.to_le_bytes());
                payload.extend_from_slice(&stats.unrecoverable_gaps.to_le_bytes());
                payload.extend_from_slice(&stats.last_applied_seq.to_le_bytes());
                TYPE_INPUT_STATS_RESPONSE
            }
            Self::Ping {
                nonce,
                client_time_us,
            } => {
                payload.extend_from_slice(&nonce.to_le_bytes());
                payload.extend_from_slice(&client_time_us.to_le_bytes());
                TYPE_PING
            }
            Self::Pong {
                nonce,
                client_time_us,
                host_time_us,
            } => {
                payload.extend_from_slice(&nonce.to_le_bytes());
                payload.extend_from_slice(&client_time_us.to_le_bytes());
                payload.extend_from_slice(&host_time_us.to_le_bytes());
                TYPE_PONG
            }
            Self::VideoOffer(cfg) => {
                encode_video_config(cfg, &mut payload);
                TYPE_VIDEO_OFFER
            }
            Self::VideoAccept(cfg) => {
                encode_video_config(cfg, &mut payload);
                TYPE_VIDEO_ACCEPT
            }
            Self::RequestIdr { reason_code } => {
                payload.push(*reason_code);
                TYPE_REQUEST_IDR
            }
            Self::AudioOffer(cfg) => {
                encode_audio_config(cfg, &mut payload);
                TYPE_AUDIO_OFFER
            }
            Self::AudioAccept(cfg) => {
                encode_audio_config(cfg, &mut payload);
                TYPE_AUDIO_ACCEPT
            }
            Self::StreamAdaptation {
                target_fps,
                target_bitrate_kbps,
                fec_ratio_permille,
            } => {
                payload.extend_from_slice(&target_fps.to_le_bytes());
                payload.extend_from_slice(&target_bitrate_kbps.to_le_bytes());
                payload.extend_from_slice(&fec_ratio_permille.to_le_bytes());
                TYPE_STREAM_ADAPTATION
            }
            Self::WarpOffer(cfg) => {
                encode_warp_config(cfg, &mut payload);
                TYPE_WARP_OFFER
            }
            Self::WarpAccept(cfg) => {
                encode_warp_config(cfg, &mut payload);
                TYPE_WARP_ACCEPT
            }
            Self::VirtualOutputOffer(mode) => {
                mode.validate()?;
                encode_virtual_output_mode(mode, &mut payload);
                TYPE_VIRTUAL_OUTPUT_OFFER
            }
            Self::VirtualOutputAccept {
                width,
                height,
                refresh_mhz,
            } => {
                payload.extend_from_slice(&width.to_le_bytes());
                payload.extend_from_slice(&height.to_le_bytes());
                payload.extend_from_slice(&refresh_mhz.to_le_bytes());
                TYPE_VIRTUAL_OUTPUT_ACCEPT
            }
            Self::SessionQuery => TYPE_SESSION_QUERY,
            Self::SessionInfo(info) => {
                payload.push(u8::from(info.resumed));
                payload.push(u8::from(info.can_launch_apps));
                payload.extend_from_slice(&info.linger_secs.to_le_bytes());
                encode_app_status(&info.app, &mut payload)?;
                if let Some(hdr) = info.hdr_capable {
                    payload.push(u8::from(hdr));
                }
                TYPE_SESSION_INFO
            }
            Self::ListApps => TYPE_LIST_APPS,
            Self::AppList(apps) => {
                let count = u16::try_from(apps.len())
                    .map_err(|_| ProtocolError::InvalidControlFrame("too many apps"))?;
                payload.extend_from_slice(&count.to_le_bytes());
                for app in apps {
                    encode_str(&app.id, &mut payload)?;
                    encode_str(&app.name, &mut payload)?;
                    payload.extend_from_slice(&app.cover_etag.to_le_bytes());
                }
                TYPE_APP_LIST
            }
            Self::LaunchApp { app_id } => {
                encode_str(app_id, &mut payload)?;
                TYPE_LAUNCH_APP
            }
            Self::StopApp => TYPE_STOP_APP,
            Self::AppStatus(st) => {
                encode_app_status(st, &mut payload)?;
                TYPE_APP_STATUS
            }
            Self::EndSession => TYPE_END_SESSION,
            Self::SessionEnded => TYPE_SESSION_ENDED,
            Self::PairRequest {
                client_name,
                spake_msg,
            } => {
                encode_str(client_name, &mut payload)?;
                encode_bytes(spake_msg, MAX_SPAKE_MSG, &mut payload)?;
                TYPE_PAIR_REQUEST
            }
            Self::PairChallenge { spake_msg, confirm } => {
                encode_bytes(spake_msg, MAX_SPAKE_MSG, &mut payload)?;
                payload.extend_from_slice(confirm);
                TYPE_PAIR_CHALLENGE
            }
            Self::PairConfirm { confirm } => {
                payload.extend_from_slice(confirm);
                TYPE_PAIR_CONFIRM
            }
            Self::PairResult { accepted, reason } => {
                payload.push(u8::from(*accepted));
                encode_str(reason, &mut payload)?;
                TYPE_PAIR_RESULT
            }
            Self::GetAppCover { app_id } => {
                encode_str(app_id, &mut payload)?;
                TYPE_GET_APP_COVER
            }
            Self::AppCoverChunk {
                app_id,
                cover_etag,
                format,
                total_len,
                offset,
                data,
            } => {
                encode_str(app_id, &mut payload)?;
                payload.extend_from_slice(&cover_etag.to_le_bytes());
                payload.push(*format as u8);
                payload.extend_from_slice(&total_len.to_le_bytes());
                payload.extend_from_slice(&offset.to_le_bytes());
                encode_bytes(data, MAX_COVER_CHUNK, &mut payload)?;
                TYPE_APP_COVER_CHUNK
            }
        };

        if payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(ProtocolError::InvalidControlFrame(
                "control frame exceeds MAX_CONTROL_PAYLOAD",
            ));
        }

        let mut frame = Vec::with_capacity(3 + payload.len());
        frame.push(msg_type);
        frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    /// Decode a control message from its 1-byte `msg_type` and payload slice.
    pub fn decode_frame(msg_type: u8, payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(ProtocolError::InvalidControlFrame(
                "control frame exceeds MAX_CONTROL_PAYLOAD",
            ));
        }
        let mut off = 0;
        let msg = match msg_type {
            TYPE_CLIENT_HELLO => {
                let protocol_version = read_u8(payload, &mut off)?;
                let input_rate_hz = read_u16(payload, &mut off)?;
                let name_len = read_u16(payload, &mut off)? as usize;
                let name_slice = payload
                    .get(off..off + name_len)
                    .ok_or(ProtocolError::InvalidControlFrame("truncated client_name"))?;
                off += name_len;
                let client_name =
                    String::from_utf8(name_slice.to_vec()).map_err(|_| ProtocolError::InvalidUtf8)?;
                Self::ClientHello {
                    protocol_version,
                    input_rate_hz,
                    client_name,
                }
            }
            TYPE_SERVER_HELLO => {
                let protocol_version = read_u8(payload, &mut off)?;
                let max_datagram_payload = read_u16(payload, &mut off)?;
                let negotiated_input_rate_hz = read_u16(payload, &mut off)?;
                Self::ServerHello {
                    protocol_version,
                    max_datagram_payload,
                    negotiated_input_rate_hz,
                }
            }
            TYPE_INPUT_STATS_REQUEST => Self::InputStatsRequest,
            TYPE_INPUT_STATS_RESPONSE => {
                let received_datagrams = read_u64(payload, &mut off)?;
                let applied_snapshots = read_u64(payload, &mut off)?;
                let recovered_from_history = read_u64(payload, &mut off)?;
                let duplicates_ignored = read_u64(payload, &mut off)?;
                let unrecoverable_gaps = read_u64(payload, &mut off)?;
                let last_applied_seq = read_u32(payload, &mut off)?;
                Self::InputStatsResponse(InputDeduplicatorStats {
                    received_datagrams,
                    applied_snapshots,
                    recovered_from_history,
                    duplicates_ignored,
                    unrecoverable_gaps,
                    last_applied_seq,
                })
            }
            TYPE_PING => {
                let nonce = read_u64(payload, &mut off)?;
                let client_time_us = read_u64(payload, &mut off)?;
                Self::Ping {
                    nonce,
                    client_time_us,
                }
            }
            TYPE_PONG => {
                let nonce = read_u64(payload, &mut off)?;
                let client_time_us = read_u64(payload, &mut off)?;
                let host_time_us = read_u64(payload, &mut off)?;
                Self::Pong {
                    nonce,
                    client_time_us,
                    host_time_us,
                }
            }
            TYPE_VIDEO_OFFER => Self::VideoOffer(decode_video_config(payload, &mut off)?),
            TYPE_VIDEO_ACCEPT => Self::VideoAccept(decode_video_config(payload, &mut off)?),
            TYPE_REQUEST_IDR => Self::RequestIdr {
                reason_code: read_u8(payload, &mut off)?,
            },
            TYPE_AUDIO_OFFER => Self::AudioOffer(decode_audio_config(payload, &mut off)?),
            TYPE_AUDIO_ACCEPT => Self::AudioAccept(decode_audio_config(payload, &mut off)?),
            TYPE_STREAM_ADAPTATION => Self::StreamAdaptation {
                target_fps: read_u16(payload, &mut off)?,
                target_bitrate_kbps: read_u32(payload, &mut off)?,
                fec_ratio_permille: read_u16(payload, &mut off)?,
            },
            TYPE_WARP_OFFER => Self::WarpOffer(decode_warp_config(payload, &mut off)?),
            TYPE_WARP_ACCEPT => Self::WarpAccept(decode_warp_config(payload, &mut off)?),
            TYPE_VIRTUAL_OUTPUT_OFFER => {
                let mode = decode_virtual_output_mode(payload, &mut off)?;
                mode.validate()?;
                Self::VirtualOutputOffer(mode)
            }
            TYPE_VIRTUAL_OUTPUT_ACCEPT => Self::VirtualOutputAccept {
                width: read_u16(payload, &mut off)?,
                height: read_u16(payload, &mut off)?,
                refresh_mhz: read_u32(payload, &mut off)?,
            },
            TYPE_SESSION_QUERY => Self::SessionQuery,
            TYPE_SESSION_INFO => Self::SessionInfo(SessionInfo {
                resumed: read_u8(payload, &mut off)? != 0,
                can_launch_apps: read_u8(payload, &mut off)? != 0,
                linger_secs: read_u32(payload, &mut off)?,
                app: decode_app_status(payload, &mut off)?,
                hdr_capable: if off < payload.len() {
                    Some(read_u8(payload, &mut off)? != 0)
                } else {
                    None
                },
            }),
            TYPE_LIST_APPS => Self::ListApps,
            TYPE_APP_LIST => {
                let count = read_u16(payload, &mut off)? as usize;
                let mut apps = Vec::with_capacity(count.min(256));
                for _ in 0..count {
                    apps.push(AppEntry {
                        id: read_str(payload, &mut off)?,
                        name: read_str(payload, &mut off)?,
                        cover_etag: read_u64(payload, &mut off)?,
                    });
                }
                Self::AppList(apps)
            }
            TYPE_LAUNCH_APP => Self::LaunchApp {
                app_id: read_str(payload, &mut off)?,
            },
            TYPE_STOP_APP => Self::StopApp,
            TYPE_APP_STATUS => Self::AppStatus(decode_app_status(payload, &mut off)?),
            TYPE_END_SESSION => Self::EndSession,
            TYPE_SESSION_ENDED => Self::SessionEnded,
            TYPE_PAIR_REQUEST => Self::PairRequest {
                client_name: read_str(payload, &mut off)?,
                spake_msg: read_bytes(payload, &mut off, MAX_SPAKE_MSG)?,
            },
            TYPE_PAIR_CHALLENGE => Self::PairChallenge {
                spake_msg: read_bytes(payload, &mut off, MAX_SPAKE_MSG)?,
                confirm: read_arr32(payload, &mut off)?,
            },
            TYPE_PAIR_CONFIRM => Self::PairConfirm {
                confirm: read_arr32(payload, &mut off)?,
            },
            TYPE_PAIR_RESULT => Self::PairResult {
                accepted: read_u8(payload, &mut off)? != 0,
                reason: read_str(payload, &mut off)?,
            },
            TYPE_GET_APP_COVER => Self::GetAppCover {
                app_id: read_str(payload, &mut off)?,
            },
            TYPE_APP_COVER_CHUNK => Self::AppCoverChunk {
                app_id: read_str(payload, &mut off)?,
                cover_etag: read_u64(payload, &mut off)?,
                format: ImageFormat::try_from(read_u8(payload, &mut off)?)?,
                total_len: read_u32(payload, &mut off)?,
                offset: read_u32(payload, &mut off)?,
                data: read_bytes(payload, &mut off, MAX_COVER_CHUNK)?,
            },
            other => return Err(ProtocolError::UnknownControlType(other)),
        };

        if off != payload.len() {
            return Err(ProtocolError::InvalidControlFrame("trailing bytes in frame"));
        }
        Ok(msg)
    }

    /// Decode a complete encoded control frame (`[type][len][payload]`).
    pub fn decode_full(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < 3 {
            return Err(ProtocolError::PacketTooShort {
                minimum: 3,
                actual: bytes.len(),
            });
        }
        let msg_type = bytes[0];
        let payload_len = u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
        let expected = 3 + payload_len;
        if bytes.len() != expected {
            return Err(ProtocolError::InvalidPacketLength {
                expected,
                actual: bytes.len(),
            });
        }
        Self::decode_frame(msg_type, &bytes[3..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_message_roundtrips() {
        let msgs = vec![
            ControlMessage::ClientHello {
                protocol_version: 1,
                input_rate_hz: 250,
                client_name: "iphone-16-pro-tmr".to_string(),
            },
            ControlMessage::ServerHello {
                protocol_version: 1,
                max_datagram_payload: 1160,
                negotiated_input_rate_hz: 250,
            },
            ControlMessage::InputStatsRequest,
            ControlMessage::InputStatsResponse(InputDeduplicatorStats {
                received_datagrams: 480,
                applied_snapshots: 500,
                recovered_from_history: 23,
                duplicates_ignored: 2,
                unrecoverable_gaps: 0,
                last_applied_seq: 500,
            }),
            ControlMessage::Ping {
                nonce: 0xDEAD_BEEF_CAFE_BABE,
                client_time_us: 123_456_789,
            },
            ControlMessage::Pong {
                nonce: 0xDEAD_BEEF_CAFE_BABE,
                client_time_us: 123_456_789,
                host_time_us: 987_654_321,
            },
            ControlMessage::VideoOffer(VideoStreamConfig {
                codec: VideoCodec::Hevc,
                pixel_format: PixelFormat::P010,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 2500,
                intra_refresh_frames: 45,
                roi_preset: RoiPreset::DefaultGameplay,
            }),
            ControlMessage::VideoAccept(VideoStreamConfig::default()),
            ControlMessage::RequestIdr { reason_code: 2 },
            ControlMessage::AudioOffer(AudioStreamConfig::default()),
            ControlMessage::AudioAccept(AudioStreamConfig {
                bitrate_kbps: 32,
                ..Default::default()
            }),
            ControlMessage::StreamAdaptation {
                target_fps: 40,
                target_bitrate_kbps: 1500,
                fec_ratio_permille: 200,
            },
            ControlMessage::WarpOffer(WarpStreamConfig {
                overscan_pct: 8,
                ..Default::default()
            }),
            ControlMessage::WarpAccept(WarpStreamConfig::default()),
            ControlMessage::SessionQuery,
            ControlMessage::SessionInfo(SessionInfo {
                resumed: true,
                can_launch_apps: true,
                linger_secs: 300,
                app: AppStatus {
                    app_id: "fh6".into(),
                    state: AppRunState::Running,
                    pid: 4242,
                    exit_code: 0,
                    message: String::new(),
                },
                hdr_capable: None,
            }),
            ControlMessage::SessionInfo(SessionInfo {
                resumed: false,
                can_launch_apps: true,
                linger_secs: 0,
                app: AppStatus::default(),
                hdr_capable: Some(true),
            }),
            ControlMessage::VideoOffer(VideoStreamConfig {
                pixel_format: PixelFormat::Hdr10,
                ..Default::default()
            }),
            ControlMessage::ListApps,
            ControlMessage::AppList(vec![
                AppEntry {
                    id: "desktop".into(),
                    name: "Desktop".into(),
                    cover_etag: 0,
                },
                AppEntry {
                    id: "fh6".into(),
                    name: "Forza Horizon 6 ✓".into(),
                    cover_etag: 0xDEAD_BEEF_0123_4567,
                },
            ]),
            ControlMessage::AppList(Vec::new()),
            ControlMessage::LaunchApp {
                app_id: "fh6".into(),
            },
            ControlMessage::StopApp,
            ControlMessage::AppStatus(AppStatus {
                app_id: "fh6".into(),
                state: AppRunState::Exited,
                pid: 0,
                exit_code: -9,
                message: "killed".into(),
            }),
            ControlMessage::EndSession,
            ControlMessage::SessionEnded,
            ControlMessage::PairRequest {
                client_name: "PrismPlay iPhone".into(),
                spake_msg: vec![7; 33],
            },
            ControlMessage::PairChallenge {
                spake_msg: vec![9; 33],
                confirm: [0xAB; 32],
            },
            ControlMessage::PairConfirm { confirm: [0xCD; 32] },
            ControlMessage::PairResult {
                accepted: false,
                reason: "wrong PIN".into(),
            },
            ControlMessage::GetAppCover {
                app_id: "fh6".into(),
            },
            ControlMessage::AppCoverChunk {
                app_id: "fh6".into(),
                cover_etag: 42,
                format: ImageFormat::Jpeg,
                total_len: 9_000,
                offset: 3_584,
                data: vec![0xAB; MAX_COVER_CHUNK],
            },
            ControlMessage::AppCoverChunk {
                app_id: "none".into(),
                cover_etag: 0,
                format: ImageFormat::None,
                total_len: 0,
                offset: 0,
                data: Vec::new(),
            },
        ];

        for msg in msgs {
            let encoded = msg.encode().unwrap();
            let decoded = ControlMessage::decode_full(&encoded).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn virtual_output_offer_roundtrip_and_overscan_expansion() {
        let mode = VirtualOutputMode {
            width: 1920,
            height: 1080,
            refresh_mhz: 120_000,
            overscan_pct: 8,
        };
        let frame = ControlMessage::VirtualOutputOffer(mode).encode().unwrap();
        let decoded = ControlMessage::decode_full(&frame).unwrap();
        assert_eq!(decoded, ControlMessage::VirtualOutputOffer(mode));

        assert_eq!(mode.refresh_hz(), 120);
        let (w, h) = mode.encoded_dimensions();
        assert!(w >= 1920 && h >= 1080);
        assert_eq!(w % 16, 0);
        assert_eq!(h % 16, 0);

        // 0 % overscan is an exact identity.
        let plain = VirtualOutputMode {
            width: 1280,
            height: 720,
            refresh_mhz: 60_000,
            overscan_pct: 0,
        };
        assert_eq!(plain.encoded_dimensions(), (1280, 720));
    }

    #[test]
    fn virtual_output_offer_rejects_out_of_range_modes() {
        let bad_width = VirtualOutputMode {
            width: 100,
            height: 720,
            refresh_mhz: 60_000,
            overscan_pct: 0,
        };
        assert!(matches!(
            bad_width.validate(),
            Err(ProtocolError::InvalidVirtualOutputMode { .. })
        ));
        assert!(ControlMessage::VirtualOutputOffer(bad_width).encode().is_err());

        let fractional_hz = VirtualOutputMode {
            width: 1280,
            height: 720,
            refresh_mhz: 59_940,
            overscan_pct: 0,
        };
        assert!(fractional_hz.validate().is_err());

        let too_much_overscan = VirtualOutputMode {
            width: 1280,
            height: 720,
            refresh_mhz: 60_000,
            overscan_pct: 11,
        };
        assert!(too_much_overscan.validate().is_err());

        // Decode path validates too, so a hostile peer cannot inject a bad mode.
        let mut payload = Vec::new();
        encode_virtual_output_mode(&bad_width, &mut payload);
        let mut frame = vec![TYPE_VIRTUAL_OUTPUT_OFFER];
        frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        frame.extend_from_slice(&payload);
        assert!(ControlMessage::decode_full(&frame).is_err());
    }

    #[test]
    fn oversized_strings_are_rejected_both_ways() {
        let long = "x".repeat(MAX_CONTROL_STRING + 1);
        assert!(ControlMessage::LaunchApp { app_id: long.clone() }.encode().is_err());
        let mut frame = vec![TYPE_LAUNCH_APP];
        let mut payload = ((MAX_CONTROL_STRING + 1) as u16).to_le_bytes().to_vec();
        payload.extend_from_slice(long.as_bytes());
        frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        frame.extend_from_slice(&payload);
        assert!(ControlMessage::decode_full(&frame).is_err());
        assert!(ControlMessage::AppStatus(AppStatus::default()).is_async_notification());
        assert_eq!(ImageFormat::sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), ImageFormat::Jpeg);
        assert_eq!(ImageFormat::sniff(b"\x89PNG\r\n\x1a\nrest"), ImageFormat::Png);
        assert_eq!(ImageFormat::sniff(b"RIFF\0\0\0\0WEBPVP8 "), ImageFormat::Webp);
        assert_eq!(ImageFormat::sniff(b"GIF89a"), ImageFormat::None);
        // A full chunk plus the longest id still fits one control frame.
        let big = ControlMessage::AppCoverChunk {
            app_id: "x".repeat(64),
            cover_etag: 1,
            format: ImageFormat::Png,
            total_len: 1,
            offset: 0,
            data: vec![0; MAX_COVER_CHUNK],
        };
        assert!(big.encode().is_ok());
        assert!(!ControlMessage::VideoAccept(VideoStreamConfig::default()).is_async_notification());
    }

    #[test]
    fn virtual_output_accept_roundtrip() {
        let msg = ControlMessage::VirtualOutputAccept {
            width: 1472,
            height: 816,
            refresh_mhz: 60_000,
        };
        let frame = msg.encode().unwrap();
        assert_eq!(ControlMessage::decode_full(&frame).unwrap(), msg);
    }
}
