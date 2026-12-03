//! Panic-safe C ABI and Swift/Metal integration layer for CellWarp clients
//! (targeting PrismPlay iOS on `aarch64-apple-ios` as well as desktop wrappers).
//!
//! Splits responsibilities into two explicit layers matching Swift's threading model:
//! - [`CwClientCore`]: lock-free / synchronous state machine (`InputRingBuffer`,
//!   `InputTransmitter`, `FrameReassembler`, `ClientWarpController`) driven directly
//!   from high-rate controller callbacks (`GCController`), decoder callbacks
//!   (`VTDecompressionSession`), and the 120 Hz Metal display-link render pass.
//! - [`CwSession`]: managed QUIC/mTLS transport runtime (`ClientEndpoint`, RFC 9221
//!   datagrams, TOFU fingerprint verification, and `NWPathMonitor` socket rebinding).

use std::collections::{HashSet, VecDeque};
use std::ffi::{c_char, CStr, CString};
use std::net::SocketAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::str::FromStr;
use std::time::Duration;

use bytes::Bytes;
use cellwarp_client::ring_buffer::DEFAULT_RING_CAPACITY;
use cellwarp_client::{
    ClientError, ClientSession, ClientSessionConfig, ClientWarpController, DecodedFrameMeta,
    FrameReassembler, InputRingBuffer, InputTransmitter, WarpRenderParams,
};
use cellwarp_protocol::control::{AppStatus, AudioStreamConfig, ControlMessage, VirtualOutputMode};
use cellwarp_protocol::input::InputState;
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig};
use cellwarp_protocol::wire::{
    DownlinkAudioHeader, DownlinkHudMaskHeader, DownlinkVideoSliceHeader, DownlinkWarpTelemetryDatagram,
    UplinkInputDatagram, UplinkNetworkFeedbackDatagram,
};
use cellwarp_transport::{
    CertFingerprint, ClientEndpoint, ControlSender, DeviceIdentity, TransportError,
};

/// Status code returned by every falling CellWarp FFI call.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CwStatus {
    Ok = 0,
    NullPointer = 1,
    InvalidUtf8 = 2,
    BufferTooSmall = 3,
    ProtocolError = 4,
    TransportError = 5,
    ClientError = 6,
    NoData = 7,
    Panic = 8,
    /// The host does not know this device: run [`cw_session_pair`] first.
    NotPaired = 9,
    /// Pairing was rejected, timed out, or the PIN did not match.
    PairingFailed = 10,
    /// The request was refused (e.g. `LaunchApp` while another app runs);
    /// details are in the returned status.
    Refused = 11,
}

/// 16-bit full-range controller snapshot matching `cellwarp_protocol::input::InputState`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CwInputState {
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

impl From<CwInputState> for InputState {
    #[inline]
    fn from(s: CwInputState) -> Self {
        Self {
            buttons: s.buttons,
            lt: s.lt,
            rt: s.rt,
            lx: s.lx,
            ly: s.ly,
            rx: s.rx,
            ry: s.ry,
        }
    }
}

/// Negotiated video codec and stream parameters exchanged during `VideoOffer` / `VideoAccept`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CwVideoConfig {
    /// `1` = HEVC, `2` = AV1, `3` = H.264.
    pub codec: u8,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub bitrate_kbps: u32,
    /// Populated on output from `ServerHello.max_datagram_payload` (ignored in offers).
    pub max_datagram_payload: u16,
    /// Offer: request HDR10 (honoured only when [`CwSessionInfo::hdr_capable`]).
    /// Accept: the stream is HDR10 (BT.2020 + PQ, HEVC Main10).
    pub hdr: bool,
}

impl CwVideoConfig {
    fn to_protocol(self) -> Result<VideoStreamConfig, CwStatus> {
        let codec = VideoCodec::try_from(self.codec).map_err(|_| CwStatus::ProtocolError)?;
        Ok(VideoStreamConfig {
            codec,
            pixel_format: if self.hdr { PixelFormat::Hdr10 } else { PixelFormat::Nv12 },
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate_kbps: self.bitrate_kbps,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        })
    }

    fn from_protocol(cfg: VideoStreamConfig, max_datagram_payload: u16) -> Self {
        Self {
            codec: cfg.codec as u8,
            width: cfg.width,
            height: cfg.height,
            fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
            max_datagram_payload,
            hdr: cfg.pixel_format.is_hdr(),
        }
    }
}

/// Negotiated Phase 4 client reprojection, overscan border, and HUD mask parameters.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CwWarpConfig {
    pub enabled: bool,
    pub overscan_percent: u8,
    pub hud_mask_enabled: bool,
    pub fov_deg: u8,
    pub nominal_width: u16,
    pub nominal_height: u16,
    pub hud_grid_w: u8,
    pub hud_grid_h: u8,
}

impl From<CwWarpConfig> for WarpStreamConfig {
    fn from(w: CwWarpConfig) -> Self {
        Self {
            enabled: w.enabled,
            overscan_pct: w.overscan_percent,
            fov_deg: u16::from(w.fov_deg),
            hud_mask_enabled: w.hud_mask_enabled,
            hud_grid_w: w.hud_grid_w.max(1),
            hud_grid_h: w.hud_grid_h.max(1),
            nominal_width: w.nominal_width,
            nominal_height: w.nominal_height,
        }
    }
}

impl From<WarpStreamConfig> for CwWarpConfig {
    fn from(w: WarpStreamConfig) -> Self {
        Self {
            enabled: w.enabled,
            overscan_percent: w.overscan_pct,
            hud_mask_enabled: w.hud_mask_enabled,
            fov_deg: w.fov_deg.min(u16::from(u8::MAX)) as u8,
            nominal_width: w.nominal_width,
            nominal_height: w.nominal_height,
            hud_grid_w: w.hud_grid_w,
            hud_grid_h: w.hud_grid_h,
        }
    }
}

/// Complete reassembled compressed video access unit ready for `VTDecompressionSession`.
///
/// Call [`cw_encoded_frame_free`] once the payload bytes have been copied or queued.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwEncodedFrame {
    pub frame_id: u32,
    pub ack_input_seq: u32,
    pub host_encode_ts_us: u32,
    pub client_recv_ts_us: u32,
    pub fec_recovered_slices: u16,
    pub flags: u8,
    /// Reference chain intact (see `EncodedVideoFrame::chain_clean`). Do NOT
    /// decode frames where this is `false`; keep presenting (and warping) the
    /// last clean frame until a recovery/IDR frame restores the chain.
    pub chain_clean: bool,
    pub data_ptr: *mut u8,
    pub data_len: usize,
}

/// Decoded `R8_UNORM` HUD occlusion grid ready for upload into a Metal `MTLPixelFormatR8Unorm` texture.
///
/// Call [`cw_hud_mask_free`] once uploaded.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwHudMask {
    pub grid_w: u8,
    pub grid_h: u8,
    pub texels_ptr: *mut u8,
    pub texels_len: usize,
}

/// 120 Hz perspective reprojection uniform payload aligned cleanly for Metal vertex/fragment buffers.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct CwWarpRenderParams {
    pub inv_homography_cols: [[f32; 4]; 3],
    pub uv_shift: [f32; 2],
    pub overscan_min_uv: [f32; 2],
    pub overscan_max_uv: [f32; 2],
    pub hud_mask_enabled: f32,
}

impl From<WarpRenderParams> for CwWarpRenderParams {
    fn from(p: WarpRenderParams) -> Self {
        Self {
            inv_homography_cols: p.inv_homography_cols,
            uv_shift: p.uv_shift,
            overscan_min_uv: p.overscan_min_uv,
            overscan_max_uv: p.overscan_max_uv,
            hud_mask_enabled: p.hud_mask_enabled,
        }
    }
}

/// Connection configuration passed to [`cw_session_connect`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwSessionConfig {
    pub host_addr: *const c_char,
    pub server_name: *const c_char,
    pub client_name: *const c_char,
    pub client_cert_pem: *const c_char,
    pub client_key_pem: *const c_char,
    /// Optional 64-char hex or colon-separated SHA-256 fingerprint (`NULL` or `""` = TOFU / trust any).
    pub expected_host_fingerprint: *const c_char,
    pub uplink_rate_hz: u16,
    pub video: CwVideoConfig,
    pub warp: CwWarpConfig,
}

/// Server-negotiated session parameters returned by [`cw_session_connect`].
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CwNegotiatedSession {
    pub protocol_version: u8,
    pub max_datagram_payload: u16,
    pub negotiated_input_rate_hz: u16,
    pub video: CwVideoConfig,
    pub warp: CwWarpConfig,
}

/// Synchronous, allocation-light client core state driven by Swift input/video/Metal loops.
pub struct CwClientCore {
    ring: InputRingBuffer,
    transmitter: InputTransmitter,
    reassembler: FrameReassembler,
    warp: ClientWarpController,
}

/// Managed QUIC/mTLS transport session with dedicated multi-thread Tokio reactor.
///
/// A background task owns the control stream's receive half (stream reads are
/// not cancel-safe, so nothing else may read it); replies and host
/// notifications arrive through `ctrl_rx`.
pub struct CwSession {
    runtime: tokio::runtime::Runtime,
    endpoint: ClientEndpoint,
    conn: quinn::Connection,
    ctrl_tx: tokio::sync::Mutex<ControlSender>,
    ctrl_rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<ControlMessage>>,
    /// Notifications set aside while a request waited for its reply.
    events: std::sync::Mutex<VecDeque<ControlMessage>>,
    is_ipv6: bool,
}

/// App lifecycle state (`cellwarp_protocol::control::AppRunState`).
pub const CW_APP_IDLE: u8 = 0;
pub const CW_APP_RUNNING: u8 = 1;
pub const CW_APP_EXITED: u8 = 2;
pub const CW_APP_FAILED: u8 = 3;

/// App status. Free the strings with [`cw_app_status_free`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwAppStatus {
    /// Catalog id (`""` when no app).
    pub app_id: *mut c_char,
    /// `CW_APP_*`.
    pub state: u8,
    pub pid: u32,
    pub exit_code: i32,
    /// Detail for `CW_APP_FAILED` (`""` otherwise).
    pub message: *mut c_char,
}

impl CwAppStatus {
    const EMPTY: Self = Self {
        app_id: std::ptr::null_mut(),
        state: 0,
        pid: 0,
        exit_code: 0,
        message: std::ptr::null_mut(),
    };

    fn from_status(st: &AppStatus) -> Self {
        Self {
            app_id: into_c_string(&st.app_id),
            state: st.state as u8,
            pid: st.pid,
            exit_code: st.exit_code,
            message: into_c_string(&st.message),
        }
    }
}

/// Host session summary from [`cw_session_query`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwSessionInfo {
    /// This connection resumed a session that was already running.
    pub resumed: bool,
    /// Apps can be launched (host runs an isolated headless desktop).
    pub can_launch_apps: bool,
    /// Seconds the host keeps the session after a disconnect
    /// (`0` = ends on disconnect, `UINT32_MAX` = until ended).
    pub linger_secs: u32,
    pub app: CwAppStatus,
    /// The host can stream HDR10 (`false` when talking to a pre-v3 host).
    pub hdr_capable: bool,
}

/// One catalog entry from [`cw_session_list_apps`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwAppEntry {
    pub id: *mut c_char,
    pub name: *mut c_char,
    /// Cover fingerprint (`0` = no cover); cache covers by `(id, cover_etag)`
    /// and call [`cw_session_get_app_cover`] only when it changed.
    pub cover_etag: u64,
}

/// Cover image formats (`CwAppCover.format`).
pub const CW_IMAGE_NONE: u8 = 0;
pub const CW_IMAGE_JPEG: u8 = 1;
pub const CW_IMAGE_PNG: u8 = 2;
pub const CW_IMAGE_WEBP: u8 = 3;

/// A cover image from [`cw_session_get_app_cover`]; free with [`cw_app_cover_free`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwAppCover {
    /// `CW_IMAGE_*` (`CW_IMAGE_NONE` with `data_len == 0` = the app has no cover).
    pub format: u8,
    pub cover_etag: u64,
    pub data_ptr: *mut u8,
    pub data_len: usize,
}

/// Event kinds returned by [`cw_session_poll_event`].
pub const CW_EVENT_APP_STATUS: u8 = 1;
pub const CW_EVENT_STREAM_ADAPTATION: u8 = 2;
pub const CW_EVENT_SESSION_ENDED: u8 = 3;
pub const CW_EVENT_CONNECTION_CLOSED: u8 = 4;

/// QUIC close codes reported with `CW_EVENT_CONNECTION_CLOSED`
/// (mirroring `cellwarp_protocol::control::CLOSE_*`).
pub const CW_CLOSE_NOT_PAIRED: u32 = cellwarp_protocol::control::CLOSE_NOT_PAIRED;
pub const CW_CLOSE_SUPERSEDED: u32 = cellwarp_protocol::control::CLOSE_SUPERSEDED;
pub const CW_CLOSE_SESSION_ENDED: u32 = cellwarp_protocol::control::CLOSE_SESSION_ENDED;

/// Asynchronous host notification. Free `app` with [`cw_app_status_free`].
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CwSessionEvent {
    /// `CW_EVENT_*`.
    pub kind: u8,
    /// Valid for `CW_EVENT_APP_STATUS`.
    pub app: CwAppStatus,
    /// Valid for `CW_EVENT_STREAM_ADAPTATION`.
    pub target_fps: u16,
    pub target_bitrate_kbps: u32,
    pub fec_ratio_permille: u16,
    /// Valid for `CW_EVENT_CONNECTION_CLOSED`: application close code
    /// (`CW_CLOSE_*`), or `0` for transport-level loss. Do not auto-reconnect
    /// after `CW_CLOSE_SUPERSEDED` or `CW_CLOSE_SESSION_ENDED`.
    pub close_code: u32,
}

fn into_c_string(s: &str) -> *mut c_char {
    CString::new(s.replace('\0', ""))
        .expect("NUL bytes removed")
        .into_raw()
}

unsafe fn free_c_string(p: &mut *mut c_char) {
    if !p.is_null() {
        drop(CString::from_raw(*p));
        *p = std::ptr::null_mut();
    }
}

fn guard_ffi<F>(f: F) -> CwStatus
where
    F: FnOnce() -> Result<(), CwStatus> + std::panic::UnwindSafe,
{
    match catch_unwind(f) {
        Ok(Ok(())) => CwStatus::Ok,
        Ok(Err(status)) => status,
        Err(_) => CwStatus::Panic,
    }
}

unsafe fn cstr_to_str<'a>(ptr: *const c_char) -> Result<&'a str, CwStatus> {
    if ptr.is_null() {
        return Err(CwStatus::NullPointer);
    }
    CStr::from_ptr(ptr)
        .to_str()
        .map_err(|_| CwStatus::InvalidUtf8)
}

unsafe fn optional_cstr_to_str<'a>(ptr: *const c_char) -> Result<Option<&'a str>, CwStatus> {
    if ptr.is_null() {
        return Ok(None);
    }
    let s = CStr::from_ptr(ptr)
        .to_str()
        .map_err(|_| CwStatus::InvalidUtf8)?;
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

unsafe fn slice_from_raw<'a>(data: *const u8, len: usize) -> Result<&'a [u8], CwStatus> {
    if data.is_null() {
        return Err(CwStatus::NullPointer);
    }
    Ok(std::slice::from_raw_parts(data, len))
}

unsafe fn copy_to_out_buf(
    src: &[u8],
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> Result<(), CwStatus> {
    if out_buf.is_null() || out_len.is_null() {
        return Err(CwStatus::NullPointer);
    }
    *out_len = src.len();
    if out_cap < src.len() {
        return Err(CwStatus::BufferTooSmall);
    }
    std::ptr::copy_nonoverlapping(src.as_ptr(), out_buf, src.len());
    Ok(())
}

fn box_slice_into_raw(data: Vec<u8>) -> (*mut u8, usize) {
    let mut boxed = data.into_boxed_slice();
    let len = boxed.len();
    let ptr = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    (ptr, len)
}

unsafe fn free_boxed_slice(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        let raw_slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
        drop(Box::from_raw(raw_slice));
    }
}

fn map_client_error(err: &ClientError) -> CwStatus {
    match err {
        ClientError::Protocol(_) | ClientError::ProtocolVersionMismatch { .. } => {
            CwStatus::ProtocolError
        }
        ClientError::Transport(_) | ClientError::Datagram(_) => CwStatus::TransportError,
        ClientError::UnexpectedControlMessage(_) => CwStatus::ClientError,
        ClientError::Pairing(_) => CwStatus::PairingFailed,
        ClientError::NotPaired(_) => CwStatus::NotPaired,
    }
}

fn map_transport_error(err: &TransportError) -> CwStatus {
    match err {
        TransportError::Protocol(_) => CwStatus::ProtocolError,
        _ => CwStatus::TransportError,
    }
}

/// Generate a fresh Ed25519 self-signed mTLS device identity (PEM cert, PKCS#8 key, SHA-256 fingerprint).
///
/// Free each returned string with [`cw_string_free`].
///
/// # Safety
/// All pointer arguments must be non-null and valid for writes (`out_*`). `common_name` must be a
/// valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn cw_identity_generate(
    common_name: *const c_char,
    out_cert_pem: *mut *mut c_char,
    out_key_pem: *mut *mut c_char,
    out_fingerprint: *mut *mut c_char,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if out_cert_pem.is_null() || out_key_pem.is_null() || out_fingerprint.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let name = cstr_to_str(common_name)?;
        let identity =
            DeviceIdentity::generate_ed25519(name).map_err(|e| map_transport_error(&e))?;

        let cert_c = CString::new(identity.cert_pem).map_err(|_| CwStatus::InvalidUtf8)?;
        let key_c = CString::new(identity.key_pem).map_err(|_| CwStatus::InvalidUtf8)?;
        let fp_c =
            CString::new(identity.fingerprint.to_string()).map_err(|_| CwStatus::InvalidUtf8)?;

        *out_cert_pem = cert_c.into_raw();
        *out_key_pem = key_c.into_raw();
        *out_fingerprint = fp_c.into_raw();
        Ok(())
    }))
}

/// Free a NUL-terminated string allocated by [`cw_identity_generate`].
///
/// # Safety
/// `ptr` must either be null or a pointer previously returned by [`cw_identity_generate`].
#[no_mangle]
pub unsafe extern "C" fn cw_string_free(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            drop(CString::from_raw(ptr));
        }
    }));
}

/// Allocate a new [`CwClientCore`] (`ring_capacity == 0` uses [`DEFAULT_RING_CAPACITY`]).
#[no_mangle]
pub extern "C" fn cw_core_new(ring_capacity: usize) -> *mut CwClientCore {
    catch_unwind(|| {
        let cap = if ring_capacity == 0 {
            DEFAULT_RING_CAPACITY
        } else {
            ring_capacity
        };
        let core = CwClientCore {
            ring: InputRingBuffer::new(cap),
            transmitter: InputTransmitter::new(),
            reassembler: FrameReassembler::default(),
            warp: ClientWarpController::new(),
        };
        Box::into_raw(Box::new(core))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Destroy a [`CwClientCore`] previously returned by [`cw_core_new`].
///
/// # Safety
/// `core` must either be null or a unique pointer returned by [`cw_core_new`].
#[no_mangle]
pub unsafe extern "C" fn cw_core_free(core: *mut CwClientCore) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !core.is_null() {
            drop(Box::from_raw(core));
        }
    }));
}

/// Apply negotiated warp and video stream parameters to `ClientWarpController`.
///
/// # Safety
/// `core`, `warp`, and `video` must be valid non-null pointers for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn cw_core_configure_warp(
    core: *mut CwClientCore,
    warp: *const CwWarpConfig,
    video: *const CwVideoConfig,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || warp.is_null() || video.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let core = &mut *core;
        let warp_cfg = WarpStreamConfig::from(*warp);
        let video_cfg = (*video).to_protocol()?;
        core.warp.configure(&warp_cfg, &video_cfg);
        Ok(())
    }))
}

/// Push a high-rate local controller snapshot into [`InputRingBuffer`].
///
/// # Safety
/// `core` and `state` must be valid non-null pointers. `out_sample_idx` may be null.
#[no_mangle]
pub unsafe extern "C" fn cw_core_push_input(
    core: *mut CwClientCore,
    timestamp_us: u32,
    state: *const CwInputState,
    out_sample_idx: *mut u64,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || state.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let core = &mut *core;
        let idx = core.ring.push_local(timestamp_us, InputState::from(*state));
        if !out_sample_idx.is_null() {
            *out_sample_idx = idx;
        }
        Ok(())
    }))
}

/// Stamp the latest ring sample with the next uplink `seq_id` and serialize a 58-byte `UplinkInputDatagram`.
///
/// Returns [`CwStatus::NoData`] if no local input sample has been pushed yet.
///
/// # Safety
/// `core`, `out_buf`, and `out_len` must be valid non-null pointers, and `out_buf` must be writable
/// for at least `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_core_build_uplink_input(
    core: *mut CwClientCore,
    client_time_us: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || out_buf.is_null() || out_len.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_len = UplinkInputDatagram::SIZE;
        if out_cap < UplinkInputDatagram::SIZE {
            return Err(CwStatus::BufferTooSmall);
        }

        let core = &mut *core;
        let seq_id = core.transmitter.next_seq_id();
        let Some(sample) = core.ring.stamp_uplink_seq(seq_id) else {
            *out_len = 0;
            return Err(CwStatus::NoData);
        };

        let datagram = core.transmitter.build_datagram(client_time_us, sample.state);
        copy_to_out_buf(datagram.as_wire_bytes(), out_buf, out_cap, out_len)
    }))
}

/// Feed a downlink video slice datagram (`0x02`) into [`FrameReassembler`] + SCReAM [`cellwarp_protocol::scream::OwdDelayTracker`].
///
/// Returns [`CwStatus::NoData`] until a full access unit (directly or via RS/XOR FEC) is ready.
///
/// # Safety
/// `core`, `data`, and `out_frame` must be valid non-null pointers; `data` must be readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_core_push_video_slice(
    core: *mut CwClientCore,
    data: *const u8,
    len: usize,
    recv_ts_us: u32,
    out_frame: *mut CwEncodedFrame,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || out_frame.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let wire = slice_from_raw(data, len)?;
        let (hdr, payload) = DownlinkVideoSliceHeader::split_from_wire_bytes(wire)
            .map_err(|_| CwStatus::ProtocolError)?;

        let core = &mut *core;
        let Some(frame) = core.reassembler.push_slice(hdr, payload, recv_ts_us) else {
            return Err(CwStatus::NoData);
        };
        let (data_ptr, data_len) = box_slice_into_raw(frame.data);
        *out_frame = CwEncodedFrame {
            frame_id: frame.frame_id,
            ack_input_seq: frame.ack_input_seq,
            host_encode_ts_us: frame.host_encode_ts_us,
            client_recv_ts_us: frame.client_recv_ts_us,
            fec_recovered_slices: frame.fec_recovered_slices,
            flags: frame.flags,
            chain_clean: frame.chain_clean,
            data_ptr,
            data_len,
        };
        Ok(())
    }))
}

/// Release the heap buffer owned by [`CwEncodedFrame`] returned from [`cw_core_push_video_slice`].
///
/// # Safety
/// `frame` must either be null or point to a valid [`CwEncodedFrame`] populated by [`cw_core_push_video_slice`].
#[no_mangle]
pub unsafe extern "C" fn cw_encoded_frame_free(frame: *mut CwEncodedFrame) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !frame.is_null() {
            let f = &mut *frame;
            free_boxed_slice(f.data_ptr, f.data_len);
            f.data_ptr = std::ptr::null_mut();
            f.data_len = 0;
        }
    }));
}

/// Notify the client core that `VTDecompressionSession` hit a missing/corrupted reference frame.
///
/// # Safety
/// `core` must be a valid non-null pointer returned by [`cw_core_new`].
#[no_mangle]
pub unsafe extern "C" fn cw_core_notify_decode_error(core: *mut CwClientCore) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() {
            return Err(CwStatus::NullPointer);
        }
        (*core).reassembler.note_decode_error();
        Ok(())
    }))
}

/// Serialize the 24-byte per-frame feedback datagram (`0x03`) for a frame the
/// decoder output successfully; send it with [`cw_session_send_datagram`].
///
/// Send one for **every** decoded frame: frames with an intact reference chain
/// carry `FEEDBACK_FLAG_REF_CLEAN`, which lets the host answer a later loss
/// with a small recovery P-frame instead of an IDR. Only `frame`'s metadata is
/// read, so this may be called after [`cw_encoded_frame_free`].
///
/// # Safety
/// `core`, `frame`, `out_buf`, and `out_len` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_core_build_frame_feedback(
    core: *mut CwClientCore,
    frame: *const CwEncodedFrame,
    client_decode_ts_us: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || frame.is_null() || out_buf.is_null() || out_len.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let f = &*frame;
        let meta = DecodedFrameMeta {
            frame_id: f.frame_id,
            ack_input_seq: f.ack_input_seq,
            host_encode_ts_us: f.host_encode_ts_us,
            client_recv_ts_us: f.client_recv_ts_us,
            client_decode_ts_us,
            width: 0,
            height: 0,
            pixel_format: PixelFormat::Nv12,
        };
        let fb = (*core).reassembler.build_feedback(&meta, false);
        copy_to_out_buf(fb.as_wire_bytes(), out_buf, out_cap, out_len)
    }))
}

/// Serialize a 28-byte SCReAM OWD-gradient, loss, and IDR recovery [`UplinkNetworkFeedbackDatagram`].
///
/// # Safety
/// `core`, `out_buf`, and `out_len` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_core_build_network_feedback(
    core: *mut CwClientCore,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || out_buf.is_null() || out_len.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_len = UplinkNetworkFeedbackDatagram::SIZE;
        if out_cap < UplinkNetworkFeedbackDatagram::SIZE {
            return Err(CwStatus::BufferTooSmall);
        }
        let fb = (*core).reassembler.build_network_feedback();
        copy_to_out_buf(fb.as_wire_bytes(), out_buf, out_cap, out_len)
    }))
}

/// Parse and apply a downlink optical-flow camera-gain warp telemetry datagram (`0x07`).
///
/// # Safety
/// `core` and `data` must be valid non-null pointers; `data` must be readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_core_push_warp_telemetry(
    core: *mut CwClientCore,
    data: *const u8,
    len: usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let wire = slice_from_raw(data, len)?;
        let dgram = DownlinkWarpTelemetryDatagram::from_wire_bytes(wire)
            .map_err(|_| CwStatus::ProtocolError)?;
        (*core).warp.on_warp_telemetry(dgram);
        Ok(())
    }))
}

/// Parse and decode a compressed HUD static-pixel mask datagram (`0x05`).
///
/// # Safety
/// `core` and `data` must be valid non-null pointers; `data` must be readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_core_push_hud_mask(
    core: *mut CwClientCore,
    data: *const u8,
    len: usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let wire = slice_from_raw(data, len)?;
        let (hdr, payload) = DownlinkHudMaskHeader::split_from_wire_bytes(wire)
            .map_err(|_| CwStatus::ProtocolError)?;
        (*core)
            .warp
            .on_hud_mask_datagram(hdr, payload)
            .map_err(|e| map_client_error(&e))
    }))
}

/// Fetch the pending `R8_UNORM` HUD mask grid if updated since the last upload.
///
/// Returns [`CwStatus::NoData`] if clean. Call [`cw_hud_mask_free`] once uploaded to Metal.
///
/// # Safety
/// `core` and `out_mask` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_core_take_dirty_hud_mask(
    core: *mut CwClientCore,
    out_mask: *mut CwHudMask,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || out_mask.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let Some((grid_w, grid_h, texels)) = (*core).warp.take_dirty_hud_mask() else {
            return Err(CwStatus::NoData);
        };
        let (texels_ptr, texels_len) = box_slice_into_raw(texels);
        *out_mask = CwHudMask {
            grid_w,
            grid_h,
            texels_ptr,
            texels_len,
        };
        Ok(())
    }))
}

/// Release the heap buffer owned by [`CwHudMask`] returned from [`cw_core_take_dirty_hud_mask`].
///
/// # Safety
/// `mask` must either be null or point to a valid [`CwHudMask`] populated by [`cw_core_take_dirty_hud_mask`].
#[no_mangle]
pub unsafe extern "C" fn cw_hud_mask_free(mask: *mut CwHudMask) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !mask.is_null() {
            let m = &mut *mask;
            free_boxed_slice(m.texels_ptr, m.texels_len);
            m.texels_ptr = std::ptr::null_mut();
            m.texels_len = 0;
        }
    }));
}

/// Integrate unacknowledged local right-stick samples and compute the 120 Hz Metal perspective homography.
///
/// # Safety
/// `core` and `out_params` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_core_compute_reprojection(
    core: *mut CwClientCore,
    ack_input_seq: u32,
    render_now_us: u32,
    out_params: *mut CwWarpRenderParams,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if core.is_null() || out_params.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let core = &mut *core;
        let params = core
            .warp
            .compute_reprojection(&core.ring, ack_input_seq, render_now_us);
        *out_params = CwWarpRenderParams::from(params);
        Ok(())
    }))
}

/// Establish a pinned mTLS QUIC connection and run the initial `ClientHello` / `VideoOffer` / `WarpOffer` handshake.
///
/// Free the returned handle with [`cw_session_disconnect`].
///
/// # Safety
/// `config`, `out_negotiated`, and `out_session` must be valid non-null pointers, and every non-null string
/// pointer in [`CwSessionConfig`] must be a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn cw_session_connect(
    config: *const CwSessionConfig,
    out_negotiated: *mut CwNegotiatedSession,
    out_session: *mut *mut CwSession,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if config.is_null() || out_negotiated.is_null() || out_session.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_session = std::ptr::null_mut();

        let cfg = &*config;
        let host_addr_str = cstr_to_str(cfg.host_addr)?;
        let server_name = cstr_to_str(cfg.server_name)?;
        let client_name = cstr_to_str(cfg.client_name)?;
        let cert_pem = cstr_to_str(cfg.client_cert_pem)?;
        let key_pem = cstr_to_str(cfg.client_key_pem)?;
        let expected_fp = optional_cstr_to_str(cfg.expected_host_fingerprint)?;

        let host_addr: SocketAddr = host_addr_str
            .parse()
            .map_err(|_| CwStatus::TransportError)?;
        let identity =
            DeviceIdentity::from_pem(cert_pem, key_pem).map_err(|e| map_transport_error(&e))?;

        let (trusted_hosts, dev_trust_any) = match expected_fp {
            Some(fp_str) => {
                let fp = CertFingerprint::from_str(fp_str).map_err(|e| map_transport_error(&e))?;
                let mut set = HashSet::new();
                set.insert(fp);
                (set, false)
            }
            None => (HashSet::new(), true),
        };

        let video_offer = cfg.video.to_protocol()?;
        let warp_offer = WarpStreamConfig::from(cfg.warp);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| CwStatus::TransportError)?;

        let is_ipv6 = host_addr.is_ipv6();
        let bind_addr: SocketAddr = if is_ipv6 {
            "[::]:0".parse().expect("valid IPv6 unspecified socket")
        } else {
            "0.0.0.0:0".parse().expect("valid IPv4 unspecified socket")
        };

        let (endpoint, quic_conn, control, hello, accepted_video, accepted_warp) = runtime
            .block_on(async {
                let endpoint = ClientEndpoint::bind(bind_addr, &identity, trusted_hosts, dev_trust_any)
                    .map_err(|e| map_transport_error(&e))?;
                let conn = endpoint
                    .connect(host_addr, server_name)
                    .await
                    .map_err(|e| map_transport_error(&e))?;
                let (quic_conn, mut ctrl) = conn.split();
                let session_driver = ClientSession::new(ClientSessionConfig {
                    client_name: client_name.to_string(),
                    uplink_rate_hz: cfg.uplink_rate_hz.max(1),
                    ..Default::default()
                });
                let hello = session_driver
                    .handshake(&mut ctrl)
                    .await
                    .map_err(|e| map_client_error(&e))?;
                // Warp first: the host sizes the virtual output (overscan) and the
                // pipeline from the negotiated warp when the video offer arrives.
                let accepted_warp = ClientSession::negotiate_warp(&mut ctrl, warp_offer)
                    .await
                    .map_err(|e| map_client_error(&e))?;
                let accepted_video = ClientSession::negotiate_video(&mut ctrl, video_offer)
                    .await
                    .map_err(|e| map_client_error(&e))?;
                let (ctrl_tx, mut ctrl_rx) = ctrl
                    .into_split()
                    .await
                    .map_err(|e| map_transport_error(&e))?;
                let (fwd_tx, fwd_rx) = tokio::sync::mpsc::channel::<ControlMessage>(64);
                tokio::spawn(async move {
                    while let Ok(msg) = ctrl_rx.recv().await {
                        if fwd_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                });
                let control = (ctrl_tx, fwd_rx);
                Ok::<_, CwStatus>((
                    endpoint,
                    quic_conn,
                    control,
                    hello,
                    accepted_video,
                    accepted_warp,
                ))
            })?;

        *out_negotiated = CwNegotiatedSession {
            protocol_version: hello.protocol_version,
            max_datagram_payload: hello.max_datagram_payload,
            negotiated_input_rate_hz: hello.negotiated_input_rate_hz,
            video: CwVideoConfig::from_protocol(accepted_video, hello.max_datagram_payload),
            warp: CwWarpConfig::from(accepted_warp),
        };
        let session = Box::new(CwSession {
            runtime,
            endpoint,
            conn: quic_conn,
            ctrl_tx: tokio::sync::Mutex::new(control.0),
            ctrl_rx: tokio::sync::Mutex::new(control.1),
            events: std::sync::Mutex::new(VecDeque::new()),
            is_ipv6,
        });
        *out_session = Box::into_raw(session);
        Ok(())
    }))
}

/// Send an unreliable QUIC datagram (input, HID, or SCReAM feedback) on the active session.
///
/// # Safety
/// `session` and `data` must be valid non-null pointers; `data` must be readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_session_send_datagram(
    session: *mut CwSession,
    data: *const u8,
    len: usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let payload = slice_from_raw(data, len)?;
        let session = &*session;
        let _guard = session.runtime.enter();
        session
            .conn
            .send_datagram(Bytes::copy_from_slice(payload))
            .map_err(|_| CwStatus::TransportError)
    }))
}

/// Receive the next unreliable QUIC datagram with up to `timeout_ms` wait (`0` polls immediately).
///
/// Returns [`CwStatus::NoData`] on timeout, or [`CwStatus::BufferTooSmall`] (writing the required byte
/// count to `*out_len`) if `out_cap` is smaller than the received datagram.
///
/// # Safety
/// `session`, `out_buf`, and `out_len` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_recv_datagram(
    session: *mut CwSession,
    timeout_ms: u32,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_buf.is_null() || out_len.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let session = &*session;
        let pkt = session.runtime.block_on(async {
            tokio::select! {
                biased;
                res = session.conn.read_datagram() => res.map_err(|_| CwStatus::TransportError),
                _ = tokio::time::sleep(Duration::from_millis(u64::from(timeout_ms))) => Err(CwStatus::NoData),
            }
        })?;
        copy_to_out_buf(&pkt, out_buf, out_cap, out_len)
    }))
}

/// Rebind the client UDP socket to a fresh ephemeral port for seamless Wi-Fi / 5G QUIC Connection Migration.
///
/// # Safety
/// `session` must be a valid non-null pointer returned by [`cw_session_connect`].
#[no_mangle]
pub unsafe extern "C" fn cw_session_rebind_socket(session: *mut CwSession) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let session = &*session;
        let bind_addr: SocketAddr = if session.is_ipv6 {
            "[::]:0".parse().expect("valid IPv6 unspecified socket")
        } else {
            "0.0.0.0:0".parse().expect("valid IPv4 unspecified socket")
        };
        let _guard = session.runtime.enter();
        session
            .endpoint
            .migrate_to_new_socket(bind_addr)
            .map(|_| ())
            .map_err(|e| map_transport_error(&e))
    }))
}

/// Gracefully close the QUIC connection, shut down the Tokio runtime, and free `session`.
///
/// # Safety
/// `session` must either be null or a unique pointer returned by [`cw_session_connect`].
#[no_mangle]
pub unsafe extern "C" fn cw_session_disconnect(session: *mut CwSession) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !session.is_null() {
            let session = Box::from_raw(session);
            session.runtime.block_on(async {
                session.conn.close(0u32.into(), b"client disconnect");
                // Allow Quinn's endpoint driver to transmit CONNECTION_CLOSE before closing the socket.
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                session.endpoint.close();
            });
            drop(session);
        }
    }));
}

impl CwSession {
    fn push_event(&self, msg: ControlMessage) {
        if let Ok(mut q) = self.events.lock() {
            if q.len() >= 64 {
                q.pop_front();
            }
            q.push_back(msg);
        }
    }

    /// Send `msg` and wait for the reply `pick` accepts, setting notifications
    /// aside for [`cw_session_poll_event`]. Serialized with other control calls.
    fn request(
        &self,
        msg: Option<ControlMessage>,
        timeout_ms: u32,
        pick: impl Fn(&ControlMessage) -> bool,
    ) -> Result<ControlMessage, CwStatus> {
        self.runtime.block_on(async {
            let mut rx = self.ctrl_rx.lock().await;
            if let Some(msg) = msg {
                self.ctrl_tx
                    .lock()
                    .await
                    .send(&msg)
                    .await
                    .map_err(|e| map_transport_error(&e))?;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(1)));
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) => return Err(CwStatus::NoData),
                    Ok(None) => return Err(CwStatus::TransportError),
                    Ok(Some(m)) if pick(&m) => return Ok(m),
                    Ok(Some(m)) => self.push_event(m),
                }
            }
        })
    }
}

/// Generate a random 6-digit pairing PIN to show the user (free with [`cw_string_free`]).
#[no_mangle]
pub extern "C" fn cw_pair_generate_pin() -> *mut c_char {
    catch_unwind(|| into_c_string(&cellwarp_transport::pairing::generate_pin()))
        .unwrap_or(std::ptr::null_mut())
}

/// Pair this device with a host (Sunshine-style): show `pin` to the user, who
/// runs `cellwarp-host pair` on the host and types it. Blocks until the host
/// user acts, the request expires, or `timeout_ms` passes.
///
/// Uses `config`'s address, names, and client identity; video/warp fields are
/// ignored. If `config.expected_host_fingerprint` is set the host must match
/// it, otherwise the fingerprint seen on the connection is trusted for this
/// exchange (SPAKE2 binds it to the PIN, so a man-in-the-middle fails). On
/// success `*out_host_fingerprint` receives the host fingerprint to persist
/// and pass as `expected_host_fingerprint` from now on (free with
/// [`cw_string_free`]).
///
/// Returns [`CwStatus::PairingFailed`] for a rejected/expired request or wrong PIN.
///
/// # Safety
/// `config`, `pin`, and `out_host_fingerprint` must be valid non-null pointers;
/// strings must be NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn cw_session_pair(
    config: *const CwSessionConfig,
    pin: *const c_char,
    timeout_ms: u32,
    out_host_fingerprint: *mut *mut c_char,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if config.is_null() || out_host_fingerprint.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_host_fingerprint = std::ptr::null_mut();
        let cfg = &*config;
        let pin = cstr_to_str(pin)?;
        let host_addr: SocketAddr = cstr_to_str(cfg.host_addr)?
            .parse()
            .map_err(|_| CwStatus::TransportError)?;
        let server_name = cstr_to_str(cfg.server_name)?;
        let client_name = cstr_to_str(cfg.client_name)?;
        let identity = DeviceIdentity::from_pem(cstr_to_str(cfg.client_cert_pem)?, cstr_to_str(cfg.client_key_pem)?)
            .map_err(|e| map_transport_error(&e))?;
        let (trusted, trust_any) = match optional_cstr_to_str(cfg.expected_host_fingerprint)? {
            Some(fp) => (
                HashSet::from([CertFingerprint::from_str(fp).map_err(|e| map_transport_error(&e))?]),
                false,
            ),
            None => (HashSet::new(), true),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| CwStatus::TransportError)?;
        let bind_addr: SocketAddr = if host_addr.is_ipv6() {
            "[::]:0".parse().expect("valid IPv6 unspecified socket")
        } else {
            "0.0.0.0:0".parse().expect("valid IPv4 unspecified socket")
        };
        let host_fp = runtime.block_on(async {
            let endpoint = ClientEndpoint::bind(bind_addr, &identity, trusted, trust_any)
                .map_err(|e| map_transport_error(&e))?;
            let result = async {
                let conn = endpoint
                    .connect(host_addr, server_name)
                    .await
                    .map_err(|e| map_transport_error(&e))?;
                let host_fp = conn.peer_fingerprint().ok_or(CwStatus::TransportError)?;
                let (quic, mut ctrl) = conn.split();
                let outcome = tokio::time::timeout(
                    Duration::from_millis(u64::from(timeout_ms.max(1))),
                    ClientSession::pair(&mut ctrl, client_name, pin, identity.fingerprint, host_fp),
                )
                .await;
                quic.close(0u32.into(), b"pairing done");
                match outcome {
                    Err(_) => Err(CwStatus::NoData),
                    Ok(Err(e)) => Err(map_client_error(&e)),
                    Ok(Ok(())) => Ok(host_fp),
                }
            }
            .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            endpoint.close();
            result
        })?;
        *out_host_fingerprint = into_c_string(&host_fp.to_string());
        Ok(())
    }))
}

/// Release the strings inside a [`CwAppStatus`] (safe on zeroed/freed values).
///
/// # Safety
/// `status` must be null or point to a status filled by this library.
#[no_mangle]
pub unsafe extern "C" fn cw_app_status_free(status: *mut CwAppStatus) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(st) = status.as_mut() {
            free_c_string(&mut st.app_id);
            free_c_string(&mut st.message);
        }
    }));
}

/// Ask whether this connection resumed a running host session and which app runs.
/// Free `out_info->app` with [`cw_app_status_free`].
///
/// # Safety
/// `session` and `out_info` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_query(
    session: *mut CwSession,
    timeout_ms: u32,
    out_info: *mut CwSessionInfo,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_info.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let reply = (*session).request(Some(ControlMessage::SessionQuery), timeout_ms, |m| {
            matches!(m, ControlMessage::SessionInfo(_))
        })?;
        let ControlMessage::SessionInfo(info) = reply else {
            return Err(CwStatus::ClientError);
        };
        *out_info = CwSessionInfo {
            resumed: info.resumed,
            can_launch_apps: info.can_launch_apps,
            linger_secs: info.linger_secs,
            app: CwAppStatus::from_status(&info.app),
            hdr_capable: info.hdr_capable.unwrap_or(false),
        };
        Ok(())
    }))
}

/// Fetch the host app catalog. Free with [`cw_app_list_free`].
///
/// # Safety
/// `session`, `out_apps`, and `out_count` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_list_apps(
    session: *mut CwSession,
    timeout_ms: u32,
    out_apps: *mut *mut CwAppEntry,
    out_count: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_apps.is_null() || out_count.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_apps = std::ptr::null_mut();
        *out_count = 0;
        let reply = (*session).request(Some(ControlMessage::ListApps), timeout_ms, |m| {
            matches!(m, ControlMessage::AppList(_))
        })?;
        let ControlMessage::AppList(apps) = reply else {
            return Err(CwStatus::ClientError);
        };
        let entries: Box<[CwAppEntry]> = apps
            .iter()
            .map(|a| CwAppEntry {
                id: into_c_string(&a.id),
                name: into_c_string(&a.name),
                cover_etag: a.cover_etag,
            })
            .collect();
        *out_count = entries.len();
        *out_apps = Box::into_raw(entries) as *mut CwAppEntry;
        Ok(())
    }))
}

/// Free a list returned by [`cw_session_list_apps`].
///
/// # Safety
/// `apps`/`count` must come from [`cw_session_list_apps`] (or be null/0).
#[no_mangle]
pub unsafe extern "C" fn cw_app_list_free(apps: *mut CwAppEntry, count: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if apps.is_null() {
            return;
        }
        let mut boxed = Box::from_raw(std::ptr::slice_from_raw_parts_mut(apps, count));
        for e in boxed.iter_mut() {
            free_c_string(&mut e.id);
            free_c_string(&mut e.name);
        }
    }));
}

/// Download an app's cover image (portrait). Blocks up to `timeout_ms` while
/// the host streams it (~230 KB for a 600x900 JPEG). Fetch while browsing,
/// not mid-stream. Free with [`cw_app_cover_free`].
///
/// # Safety
/// `session`, `app_id`, and `out_cover` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_get_app_cover(
    session: *mut CwSession,
    app_id: *const c_char,
    timeout_ms: u32,
    out_cover: *mut CwAppCover,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_cover.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_cover = CwAppCover {
            format: CW_IMAGE_NONE,
            cover_etag: 0,
            data_ptr: std::ptr::null_mut(),
            data_len: 0,
        };
        let app_id = cstr_to_str(app_id)?.to_string();
        let session = &*session;
        let wanted = app_id.clone();
        let mut buf: Vec<u8> = Vec::new();
        let mut first = true;
        loop {
            let msg = if first {
                first = false;
                session.request(
                    Some(ControlMessage::GetAppCover { app_id: app_id.clone() }),
                    timeout_ms,
                    |m| matches!(m, ControlMessage::AppCoverChunk { app_id, .. } if *app_id == wanted),
                )?
            } else {
                session.request(None, timeout_ms, |m| {
                    matches!(m, ControlMessage::AppCoverChunk { app_id, .. } if *app_id == wanted)
                })?
            };
            let ControlMessage::AppCoverChunk {
                cover_etag,
                format,
                total_len,
                offset,
                data,
                ..
            } = msg
            else {
                return Err(CwStatus::ClientError);
            };
            if total_len == 0 {
                return Ok(());
            }
            if offset as usize != buf.len() {
                return Err(CwStatus::ProtocolError);
            }
            buf.extend_from_slice(&data);
            if buf.len() >= total_len as usize {
                buf.truncate(total_len as usize);
                let (ptr, len) = box_slice_into_raw(buf);
                *out_cover = CwAppCover {
                    format: format as u8,
                    cover_etag,
                    data_ptr: ptr,
                    data_len: len,
                };
                return Ok(());
            }
        }
    }))
}

/// Free the bytes of a [`CwAppCover`].
///
/// # Safety
/// `cover` must be null or filled by [`cw_session_get_app_cover`].
#[no_mangle]
pub unsafe extern "C" fn cw_app_cover_free(cover: *mut CwAppCover) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(c) = cover.as_mut() {
            free_boxed_slice(c.data_ptr, c.data_len);
            c.data_ptr = std::ptr::null_mut();
            c.data_len = 0;
        }
    }));
}

fn app_status_request(
    session: &CwSession,
    msg: ControlMessage,
    timeout_ms: u32,
    out_status: *mut CwAppStatus,
) -> Result<(), CwStatus> {
    let reply = session.request(Some(msg), timeout_ms, |m| matches!(m, ControlMessage::AppStatus(_)))?;
    let ControlMessage::AppStatus(st) = reply else {
        return Err(CwStatus::ClientError);
    };
    // SAFETY: caller checked `out_status` is non-null.
    unsafe {
        *out_status = CwAppStatus::from_status(&st);
    }
    if st.state == cellwarp_protocol::control::AppRunState::Failed {
        Err(CwStatus::Refused)
    } else {
        Ok(())
    }
}

/// Launch catalog app `app_id` in the host session. Returns
/// [`CwStatus::Refused`] (with details in `*out_status`) if it could not start,
/// e.g. while another app is running. Free `*out_status` with [`cw_app_status_free`].
///
/// # Safety
/// `session`, `app_id`, and `out_status` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_launch_app(
    session: *mut CwSession,
    app_id: *const c_char,
    timeout_ms: u32,
    out_status: *mut CwAppStatus,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_status.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_status = CwAppStatus::EMPTY;
        let app_id = cstr_to_str(app_id)?.to_string();
        app_status_request(&*session, ControlMessage::LaunchApp { app_id }, timeout_ms, out_status)
    }))
}

/// Stop the host session's running app (the session stays up).
///
/// # Safety
/// `session` and `out_status` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_stop_app(
    session: *mut CwSession,
    timeout_ms: u32,
    out_status: *mut CwAppStatus,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_status.is_null() {
            return Err(CwStatus::NullPointer);
        }
        *out_status = CwAppStatus::EMPTY;
        app_status_request(&*session, ControlMessage::StopApp, timeout_ms, out_status)
    }))
}

/// End the host session now (stops the app; the host then closes the
/// connection). Call [`cw_session_disconnect`] afterwards. Plain
/// `cw_session_disconnect` instead leaves the game running for a later resume.
///
/// # Safety
/// `session` must be a valid non-null pointer.
#[no_mangle]
pub unsafe extern "C" fn cw_session_end(session: *mut CwSession, timeout_ms: u32) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() {
            return Err(CwStatus::NullPointer);
        }
        (*session)
            .request(Some(ControlMessage::EndSession), timeout_ms, |m| {
                matches!(m, ControlMessage::SessionEnded)
            })
            .map(|_| ())
    }))
}

/// Ask the host to size its virtual display to the panel (nominal `width` x
/// `height` before overscan, `refresh_mhz` e.g. `120000` for ProMotion). The
/// host applies the overscan negotiated via warp (`overscan_percent` must be
/// `0..=10` but is otherwise advisory). The applied, overscanned output size
/// and refresh are written back; `0x0` means the host has no headless display.
///
/// # Safety
/// `session` and all `out_*` pointers must be valid and non-null.
#[no_mangle]
pub unsafe extern "C" fn cw_session_offer_virtual_output(
    session: *mut CwSession,
    width: u16,
    height: u16,
    refresh_mhz: u32,
    overscan_percent: u8,
    timeout_ms: u32,
    out_width: *mut u16,
    out_height: *mut u16,
    out_refresh_mhz: *mut u32,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_width.is_null() || out_height.is_null() || out_refresh_mhz.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let mode = VirtualOutputMode {
            width,
            height,
            refresh_mhz,
            overscan_pct: overscan_percent,
        };
        mode.validate().map_err(|_| CwStatus::ProtocolError)?;
        let reply = (*session).request(Some(ControlMessage::VirtualOutputOffer(mode)), timeout_ms, |m| {
            matches!(m, ControlMessage::VirtualOutputAccept { .. })
        })?;
        if let ControlMessage::VirtualOutputAccept {
            width,
            height,
            refresh_mhz,
        } = reply
        {
            *out_width = width;
            *out_height = height;
            *out_refresh_mhz = refresh_mhz;
        }
        Ok(())
    }))
}

/// Change the running stream mid-session: resolution, fps (up to 240),
/// starting bitrate, or HDR on/off. Size/fps/bitrate apply in place (the host
/// forces an IDR); toggling HDR restarts the host encoder, so the next IDR
/// carries a new VPS/SPS/PPS with different colour metadata. The host's
/// `VideoAccept` (what it actually applied) is written to `out_accepted`.
///
/// # Safety
/// `session`, `video`, and `out_accepted` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_reoffer_video(
    session: *mut CwSession,
    video: *const CwVideoConfig,
    timeout_ms: u32,
    out_accepted: *mut CwVideoConfig,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || video.is_null() || out_accepted.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let offer = (*video).to_protocol()?;
        let max_payload = (*video).max_datagram_payload;
        let reply = (*session).request(Some(ControlMessage::VideoOffer(offer)), timeout_ms, |m| {
            matches!(m, ControlMessage::VideoAccept(_))
        })?;
        let ControlMessage::VideoAccept(accepted) = reply else {
            return Err(CwStatus::ClientError);
        };
        *out_accepted = CwVideoConfig::from_protocol(accepted, max_payload);
        Ok(())
    }))
}

/// Wait up to `timeout_ms` for the next host notification (app exited,
/// bitrate/fps adaptation, session ended, connection closed). Returns
/// [`CwStatus::NoData`] when none arrived. Poll this from a background thread
/// (it shares a lock with the other control calls, so keep `timeout_ms` short,
/// e.g. 100–250 ms). Free `out_event->app` with [`cw_app_status_free`].
///
/// # Safety
/// `session` and `out_event` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_poll_event(
    session: *mut CwSession,
    timeout_ms: u32,
    out_event: *mut CwSessionEvent,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_event.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let session = &*session;
        let mut ev = CwSessionEvent {
            kind: 0,
            app: CwAppStatus::EMPTY,
            target_fps: 0,
            target_bitrate_kbps: 0,
            fec_ratio_permille: 0,
            close_code: 0,
        };
        let queued = session.events.lock().ok().and_then(|mut q| q.pop_front());
        let msg = match queued {
            Some(m) => Some(m),
            None => match session.request(None, timeout_ms, |m| m.is_async_notification()) {
                Ok(m) => Some(m),
                Err(CwStatus::NoData) => None,
                Err(_) => None,
            },
        };
        match msg {
            Some(ControlMessage::AppStatus(st)) => {
                ev.kind = CW_EVENT_APP_STATUS;
                ev.app = CwAppStatus::from_status(&st);
            }
            Some(ControlMessage::StreamAdaptation {
                target_fps,
                target_bitrate_kbps,
                fec_ratio_permille,
            }) => {
                ev.kind = CW_EVENT_STREAM_ADAPTATION;
                ev.target_fps = target_fps;
                ev.target_bitrate_kbps = target_bitrate_kbps;
                ev.fec_ratio_permille = fec_ratio_permille;
            }
            Some(ControlMessage::SessionEnded) => ev.kind = CW_EVENT_SESSION_ENDED,
            Some(_) => return Err(CwStatus::NoData),
            None => match session.conn.close_reason() {
                Some(reason) => {
                    ev.kind = CW_EVENT_CONNECTION_CLOSED;
                    if let quinn::ConnectionError::ApplicationClosed(app) = reason {
                        ev.close_code = u32::try_from(app.error_code.into_inner()).unwrap_or(0);
                    }
                }
                None => return Err(CwStatus::NoData),
            },
        }
        *out_event = ev;
        Ok(())
    }))
}

// ---------------------------------------------------------------------------
// Audio: negotiation + jitter buffer. Decoding stays on the platform (iOS:
// AVAudioConverter with kAudioFormatOpus), so no C codec is cross-compiled.

/// Negotiated audio stream (`cellwarp_protocol::control::AudioStreamConfig`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CwAudioConfig {
    pub enabled: bool,
    pub channels: u8,
    /// Opus frame length (20 ms today).
    pub frame_duration_ms: u8,
    pub inband_fec: bool,
    pub sample_rate_hz: u32,
    pub bitrate_kbps: u16,
    pub silence_suppression: bool,
}

impl From<AudioStreamConfig> for CwAudioConfig {
    fn from(c: AudioStreamConfig) -> Self {
        Self {
            enabled: c.enabled,
            channels: c.channels,
            frame_duration_ms: c.frame_duration_ms,
            inband_fec: c.inband_fec,
            sample_rate_hz: c.sample_rate_hz,
            bitrate_kbps: c.bitrate_kbps,
            silence_suppression: c.silence_suppression,
        }
    }
}

/// Ask the host for stereo Opus audio at `bitrate_kbps` (32..=64; 0 = 48).
/// Call once after [`cw_session_connect`]; the host then sends `0x04` audio
/// datagrams. `out_config->enabled == false` means the host has no audio.
///
/// # Safety
/// `session` and `out_config` must be valid non-null pointers.
#[no_mangle]
pub unsafe extern "C" fn cw_session_negotiate_audio(
    session: *mut CwSession,
    bitrate_kbps: u16,
    timeout_ms: u32,
    out_config: *mut CwAudioConfig,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if session.is_null() || out_config.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let offer = AudioStreamConfig {
            enabled: true,
            bitrate_kbps: if bitrate_kbps == 0 { 48 } else { bitrate_kbps.clamp(32, 64) },
            ..Default::default()
        };
        let reply = (*session).request(Some(ControlMessage::AudioOffer(offer)), timeout_ms, |m| {
            matches!(m, ControlMessage::AudioAccept(_))
        })?;
        if let ControlMessage::AudioAccept(accepted) = reply {
            *out_config = accepted.into();
        }
        Ok(())
    }))
}

/// Jitter buffer for downlink audio. Thread-safe: push from the datagram
/// thread, pop from the audio render thread.
pub struct CwAudioBuffer {
    inner: std::sync::Mutex<cellwarp_client::audio::AudioJitterBuffer>,
    /// libopus decoder for [`cw_audio_buffer_render`], created on first use.
    decoder: std::sync::Mutex<Option<OpusDecoderBox>>,
}

/// Owned libopus decoder (48 kHz stereo, the only format the host sends).
struct OpusDecoderBox(*mut audiopus_sys::OpusDecoder);

// The decoder is only touched under `CwAudioBuffer::decoder`'s mutex.
unsafe impl Send for OpusDecoderBox {}

impl OpusDecoderBox {
    fn new() -> Option<Self> {
        let mut err = 0;
        let dec = unsafe { audiopus_sys::opus_decoder_create(48_000, 2, &mut err) };
        (err == audiopus_sys::OPUS_OK && !dec.is_null()).then_some(Self(dec))
    }

    /// Decode `packet` (None = conceal) into interleaved stereo `out`.
    /// Returns samples per channel, or None on a decode error.
    fn decode(&mut self, packet: Option<&[u8]>, fec: bool, out: &mut [f32], frame_samples: usize) -> Option<usize> {
        let max = (out.len() / 2).min(5_760);
        let want = if packet.is_none() || fec { frame_samples.min(max) } else { max };
        let (ptr, len) = packet.map_or((std::ptr::null(), 0), |p| (p.as_ptr(), p.len() as i32));
        let n = unsafe {
            audiopus_sys::opus_decode_float(self.0, ptr, len, out.as_mut_ptr(), want as i32, i32::from(fec))
        };
        (n > 0).then_some(n as usize)
    }
}

impl Drop for OpusDecoderBox {
    fn drop(&mut self) {
        unsafe { audiopus_sys::opus_decoder_destroy(self.0) };
    }
}

/// `CwAudioAction.kind`: decode `data` as a normal Opus packet.
pub const CW_AUDIO_DECODE: u8 = 1;
/// Decode `data` with Opus in-band FEC (recovers the *previous*, lost frame).
pub const CW_AUDIO_DECODE_FEC: u8 = 2;
/// A packet was lost and no FEC is available: run packet-loss concealment
/// (decode with no data) for `frame_samples`.
pub const CW_AUDIO_CONCEAL: u8 = 3;
/// Host is silent: play `frame_samples` of silence (no decode).
pub const CW_AUDIO_SILENCE: u8 = 4;

/// One 20 ms playout step from [`cw_audio_buffer_pop`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CwAudioAction {
    /// `CW_AUDIO_*`.
    pub kind: u8,
    /// Samples per channel this step covers (960 at 48 kHz / 20 ms).
    pub frame_samples: u16,
    /// Bytes written to the caller's buffer (Opus packet; 0 for conceal/silence).
    pub data_len: u32,
}

/// Create an audio jitter buffer. `target_depth_frames` (0 = 2) is how many
/// 20 ms frames to collect before playout starts; `max_depth_frames` (0 = 12)
/// bounds latency. `frame_samples` = `sample_rate_hz * frame_duration_ms / 1000`
/// from the negotiated [`CwAudioConfig`] (0 = 960). Free with [`cw_audio_buffer_free`].
#[no_mangle]
pub extern "C" fn cw_audio_buffer_new(
    target_depth_frames: u32,
    max_depth_frames: u32,
    frame_samples: u16,
) -> *mut CwAudioBuffer {
    catch_unwind(|| {
        let jb = cellwarp_client::audio::AudioJitterBuffer::new(
            if target_depth_frames == 0 { 2 } else { target_depth_frames as usize },
            if max_depth_frames == 0 { 12 } else { max_depth_frames as usize },
            if frame_samples == 0 { 960 } else { frame_samples },
        );
        Box::into_raw(Box::new(CwAudioBuffer {
            inner: std::sync::Mutex::new(jb),
            decoder: std::sync::Mutex::new(None),
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `buffer` must come from [`cw_audio_buffer_new`] (or be null) and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn cw_audio_buffer_free(buffer: *mut CwAudioBuffer) {
    if !buffer.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(buffer))));
    }
}

/// Feed a downlink audio datagram (leading byte `0x04`, header included).
///
/// # Safety
/// `buffer` must be valid; `data` readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cw_audio_buffer_push(buffer: *mut CwAudioBuffer, data: *const u8, len: usize) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if buffer.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let wire = slice_from_raw(data, len)?;
        let (hdr, payload) =
            DownlinkAudioHeader::split_from_wire_bytes(wire).map_err(|_| CwStatus::ProtocolError)?;
        let mut jb = (*buffer).inner.lock().unwrap_or_else(|e| e.into_inner());
        jb.push_packet(hdr, payload);
        Ok(())
    }))
}

/// Take the next 20 ms playout step. Call once per 20 ms of audio the output
/// needs. Returns [`CwStatus::NoData`] until the buffer has filled (play
/// silence meanwhile). The Opus packet (if any) is copied into `dst`
/// (`dst_cap` >= 1500 is always enough); [`CwStatus::BufferTooSmall`] drops it.
///
/// # Safety
/// `buffer` and `out_action` must be valid; `dst` writable for `dst_cap` bytes
/// (may be null when `dst_cap == 0`).
#[no_mangle]
pub unsafe extern "C" fn cw_audio_buffer_pop(
    buffer: *mut CwAudioBuffer,
    dst: *mut u8,
    dst_cap: usize,
    out_action: *mut CwAudioAction,
) -> CwStatus {
    use cellwarp_client::audio::AudioPlayoutAction as A;
    guard_ffi(AssertUnwindSafe(|| {
        if buffer.is_null() || out_action.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let mut jb = (*buffer).inner.lock().unwrap_or_else(|e| e.into_inner());
        let default_samples = jb.frame_samples();
        let action = jb.pop_next_action().ok_or(CwStatus::NoData)?;
        drop(jb);
        let (kind, samples, data) = match action {
            A::DecodePacket(d) => (CW_AUDIO_DECODE, default_samples, Some(d)),
            A::DecodeInBandFec(d) => (CW_AUDIO_DECODE_FEC, default_samples, Some(d)),
            A::PacketLossConcealment { frame_samples } => (CW_AUDIO_CONCEAL, frame_samples, None),
            A::Silence { frame_samples } => (CW_AUDIO_SILENCE, frame_samples, None),
        };
        let mut len = 0u32;
        if let Some(d) = data {
            if d.len() > dst_cap || dst.is_null() {
                return Err(CwStatus::BufferTooSmall);
            }
            std::ptr::copy_nonoverlapping(d.as_ptr(), dst, d.len());
            len = d.len() as u32;
        }
        *out_action = CwAudioAction {
            kind,
            frame_samples: samples,
            data_len: len,
        };
        Ok(())
    }))
}

/// Take the next 20 ms playout step and decode it to PCM with the built-in
/// libopus decoder: normal packets decode, lost or late ones are concealed
/// (libopus PLC, which fades the last sound out instead of cutting to
/// silence), silence plays as zeros. Writes interleaved stereo 48 kHz float
/// samples to `out_pcm` and the samples per channel to `out_frames`.
/// Returns [`CwStatus::NoData`] until the buffer has filled (play silence
/// meanwhile). `out_cap_floats` >= 1920 (960 frames x 2 channels) is enough.
/// Use this or [`cw_audio_buffer_pop`] on a buffer, not both.
///
/// # Safety
/// `buffer` and `out_frames` must be valid; `out_pcm` writable for
/// `out_cap_floats` floats.
#[no_mangle]
pub unsafe extern "C" fn cw_audio_buffer_render(
    buffer: *mut CwAudioBuffer,
    out_pcm: *mut f32,
    out_cap_floats: usize,
    out_frames: *mut usize,
) -> CwStatus {
    use cellwarp_client::audio::AudioPlayoutAction as A;
    guard_ffi(AssertUnwindSafe(|| {
        if buffer.is_null() || out_pcm.is_null() || out_frames.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let buffer = &*buffer;
        let mut jb = buffer.inner.lock().unwrap_or_else(|e| e.into_inner());
        let default_samples = usize::from(jb.frame_samples());
        if out_cap_floats < default_samples * 2 {
            return Err(CwStatus::BufferTooSmall);
        }
        let action = jb.pop_next_action().ok_or(CwStatus::NoData)?;
        drop(jb);
        let out = std::slice::from_raw_parts_mut(out_pcm, out_cap_floats);
        let mut slot = buffer.decoder.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = OpusDecoderBox::new();
        }
        let dec = slot.as_mut().ok_or(CwStatus::ClientError)?;
        let decoded = match &action {
            A::DecodePacket(p) => dec.decode(Some(p), false, out, default_samples),
            A::DecodeInBandFec(p) => dec.decode(Some(p), true, out, default_samples),
            A::PacketLossConcealment { frame_samples } => dec.decode(None, false, out, usize::from(*frame_samples)),
            A::Silence { .. } => None,
        };
        let frames = match (decoded, &action) {
            (Some(n), _) => n,
            (None, A::Silence { frame_samples }) => {
                let n = usize::from(frame_samples.to_owned()).min(out_cap_floats / 2);
                out[..n * 2].fill(0.0);
                n
            }
            // A corrupt packet: conceal rather than glitch.
            (None, _) => dec
                .decode(None, false, out, default_samples)
                .unwrap_or_else(|| {
                    out[..default_samples * 2].fill(0.0);
                    default_samples
                }),
        };
        *out_frames = frames;
        Ok(())
    }))
}

/// Audio telemetry for a [`CwAudioBuffer`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CwAudioStats {
    pub packets_received: u64,
    /// Frames filled by concealment (lost or late packets).
    pub concealed_frames: u64,
    /// Times the next packet was late and playout waited for it.
    pub underruns: u64,
    pub packets_dropped_late: u64,
    /// Current playout buffer target in 20 ms frames (grows with jitter).
    pub target_depth_frames: u32,
}

/// Snapshot the buffer's audio telemetry.
///
/// # Safety
/// `buffer` and `out_stats` must be valid.
#[no_mangle]
pub unsafe extern "C" fn cw_audio_buffer_stats(buffer: *mut CwAudioBuffer, out_stats: *mut CwAudioStats) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if buffer.is_null() || out_stats.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let st = (*buffer).inner.lock().unwrap_or_else(|e| e.into_inner()).stats();
        *out_stats = CwAudioStats {
            packets_received: st.packets_received,
            concealed_frames: st.plc_frames + st.fec_recovered,
            underruns: st.underruns,
            packets_dropped_late: st.packets_dropped_late,
            target_depth_frames: st.target_depth_frames,
        };
        Ok(())
    }))
}

// ---------------------------------------------------------------------------
// Pointer / keyboard for the session's own seat (never the host's desktop).

/// One evdev-style event: `ev_type` 1 = key/button (value 1/0), 2 = relative
/// axis (value = signed delta). Codes: buttons 0x110 left / 0x111 right /
/// 0x112 middle; axes 0 = X, 1 = Y, 6 = horizontal wheel, 8 = wheel.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CwHidEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

/// Pack up to 4 events into a 44-byte HID datagram (`0x08`) for
/// [`cw_session_send_datagram`]. The host moves a pointer inside the streamed
/// session (clamped to the output) and clicks re-focus the game window.
/// Datagrams can be lost: send button presses/releases twice.
///
/// # Safety
/// `events` readable for `count` items; `out_buf` writable for `out_cap`
/// bytes (>= 44); `out_len` valid.
#[no_mangle]
pub unsafe extern "C" fn cw_build_hid_datagram(
    seq_id: u32,
    client_time_us: u32,
    events: *const CwHidEvent,
    count: usize,
    out_buf: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
) -> CwStatus {
    guard_ffi(AssertUnwindSafe(|| {
        if events.is_null() || out_buf.is_null() || out_len.is_null() {
            return Err(CwStatus::NullPointer);
        }
        let n = count.min(cellwarp_protocol::hid::MAX_HID_EVENTS);
        let evs: Vec<cellwarp_protocol::hid::HidEvent> = std::slice::from_raw_parts(events, n)
            .iter()
            .map(|e| cellwarp_protocol::hid::HidEvent {
                ev_type: e.ev_type,
                code: e.code,
                value: e.value,
            })
            .collect();
        let dg = cellwarp_protocol::wire::UplinkHidDatagram::new(seq_id, client_time_us, &evs);
        let bytes = dg.as_wire_bytes();
        if bytes.len() > out_cap {
            return Err(CwStatus::BufferTooSmall);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        *out_len = bytes.len();
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::mpsc;

    use cellwarp_protocol::control::ControlMessage;
    use cellwarp_protocol::fec::encode_frame_fec;
    use cellwarp_protocol::hud_mask::encode_hud_mask;
    use cellwarp_protocol::input::buttons;
    use cellwarp_protocol::wire::{
        DatagramType, HUD_MASK_FLAG_ENABLED, HUD_MASK_FLAG_RAW_BITPACK, VIDEO_FLAG_FEC_PARITY,
        VIDEO_FLAG_IDR, WARP_FLAG_LOCKED, WARP_FLAG_PANNING,
    };
    use cellwarp_transport::HostEndpoint;

    use super::*;

    /// Mirrors `sizeof`/`offsetof` of `include/cellwarp_ffi.h` on 64-bit targets
    /// (aarch64-apple-ios, x86_64-linux); update both together.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn audio_buffer_render_decodes_and_conceals() {
        // Encode a real 440 Hz tone the way the host does (CELT-only).
        let mut err = 0;
        let enc = unsafe {
            audiopus_sys::opus_encoder_create(48_000, 2, audiopus_sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err)
        };
        assert_eq!(err, audiopus_sys::OPUS_OK);
        let buf = cw_audio_buffer_new(2, 0, 0);
        let mut pcm = vec![0f32; 1920];
        let mut frames = 0usize;
        unsafe {
            for seq in 1..=3u32 {
                let tone: Vec<f32> = (0..1920)
                    .map(|i| {
                        let t = ((seq as usize - 1) * 960 + i / 2) as f32 / 48_000.0;
                        0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    })
                    .collect();
                let mut opus = [0u8; 512];
                let n = audiopus_sys::opus_encode_float(enc, tone.as_ptr(), 960, opus.as_mut_ptr(), 512);
                assert!(n > 0);
                let mut w = Vec::new();
                DownlinkAudioHeader::new(seq, seq * 20_000, 48, 2, 960, n as u16, 0)
                    .encode_packet(&opus[..n as usize], &mut w)
                    .unwrap();
                assert_eq!(cw_audio_buffer_push(buf, w.as_ptr(), w.len()), CwStatus::Ok);
            }
            audiopus_sys::opus_encoder_destroy(enc);
            let energy = |pcm: &[f32]| pcm.iter().map(|x| x * x).sum::<f32>();
            for _ in 0..3 {
                assert_eq!(cw_audio_buffer_render(buf, pcm.as_mut_ptr(), pcm.len(), &mut frames), CwStatus::Ok);
                assert_eq!(frames, 960);
            }
            assert!(energy(&pcm) > 1.0, "decoded tone should be audible");
            // Packet 4 is late: concealment continues the tone instead of silence.
            assert_eq!(cw_audio_buffer_render(buf, pcm.as_mut_ptr(), pcm.len(), &mut frames), CwStatus::Ok);
            assert_eq!(frames, 960);
            assert!(energy(&pcm) > 0.1, "PLC should not be silent");
            let mut st = CwAudioStats::default();
            assert_eq!(cw_audio_buffer_stats(buf, &mut st), CwStatus::Ok);
            assert_eq!((st.packets_received, st.underruns, st.concealed_frames, st.target_depth_frames), (3, 1, 1, 3));
            assert_eq!(cw_audio_buffer_render(buf, pcm.as_mut_ptr(), 10, &mut frames), CwStatus::BufferTooSmall);
            cw_audio_buffer_free(buf);
        }
    }

    #[test]
    fn audio_buffer_push_pop_roundtrip() {
        use cellwarp_protocol::wire::AUDIO_FLAG_SILENCE;
        let buf = cw_audio_buffer_new(2, 0, 0);
        assert!(!buf.is_null());
        let mut dst = [0u8; 1500];
        let mut act = CwAudioAction::default();
        let pkt = |seq: u32, payload: &[u8], flags: u8| {
            let mut w = Vec::new();
            DownlinkAudioHeader::new(seq, seq * 20_000, 48, 2, 960, payload.len() as u16, flags)
                .encode_packet(payload, &mut w)
                .unwrap();
            w
        };
        unsafe {
            let p0 = pkt(10, b"opus-a", 0);
            assert_eq!(cw_audio_buffer_push(buf, p0.as_ptr(), p0.len()), CwStatus::Ok);
            // Not filled yet (target depth 2).
            assert_eq!(cw_audio_buffer_pop(buf, dst.as_mut_ptr(), dst.len(), &mut act), CwStatus::NoData);
            let p1 = pkt(11, b"opus-b", 0);
            cw_audio_buffer_push(buf, p1.as_ptr(), p1.len());
            assert_eq!(cw_audio_buffer_pop(buf, dst.as_mut_ptr(), dst.len(), &mut act), CwStatus::Ok);
            assert_eq!((act.kind, act.frame_samples, act.data_len), (CW_AUDIO_DECODE, 960, 6));
            assert_eq!(&dst[..6], b"opus-a");
            // Too-small destination is reported, not overflowed.
            assert_eq!(cw_audio_buffer_pop(buf, dst.as_mut_ptr(), 3, &mut act), CwStatus::BufferTooSmall);
            let s = pkt(12, b"", AUDIO_FLAG_SILENCE);
            cw_audio_buffer_push(buf, s.as_ptr(), s.len());
            assert_eq!(cw_audio_buffer_pop(buf, dst.as_mut_ptr(), dst.len(), &mut act), CwStatus::Ok);
            assert_eq!(act.kind, CW_AUDIO_SILENCE);
            let bad = [0x04u8, 1, 2];
            assert_eq!(cw_audio_buffer_push(buf, bad.as_ptr(), bad.len()), CwStatus::ProtocolError);
            cw_audio_buffer_free(buf);
        }
    }

    #[test]
    fn hid_datagram_roundtrips_through_protocol() {
        let evs = [
            CwHidEvent { ev_type: 2, code: 0, value: -12 },
            CwHidEvent { ev_type: 2, code: 1, value: 7 },
            CwHidEvent { ev_type: 1, code: 0x110, value: 1 },
        ];
        let mut buf = [0u8; 64];
        let mut len = 0usize;
        let st = unsafe { cw_build_hid_datagram(3, 99, evs.as_ptr(), evs.len(), buf.as_mut_ptr(), buf.len(), &mut len) };
        assert_eq!(st, CwStatus::Ok);
        assert_eq!(len, 44);
        let dg = cellwarp_protocol::wire::UplinkHidDatagram::from_wire_bytes(&buf[..len]).unwrap();
        let got: Vec<_> = dg.iter_events().collect();
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].ev_type, got[0].code, got[0].value), (2, 0, -12));
        assert_eq!((got[2].code, got[2].value), (0x110, 1));
        assert_eq!(unsafe { cw_build_hid_datagram(0, 0, evs.as_ptr(), 1, buf.as_mut_ptr(), 10, &mut len) }, CwStatus::BufferTooSmall);
    }

    #[test]
    fn ffi_struct_layouts_match_c_header() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<CwEncodedFrame>(), 40);
        assert_eq!(offset_of!(CwEncodedFrame, chain_clean), 19);
        assert_eq!(offset_of!(CwEncodedFrame, data_ptr), 24);
        assert_eq!(size_of::<CwAppStatus>(), 32);
        assert_eq!(offset_of!(CwAppStatus, state), 8);
        assert_eq!(offset_of!(CwAppStatus, pid), 12);
        assert_eq!(offset_of!(CwAppStatus, message), 24);
        assert_eq!(size_of::<CwSessionInfo>(), 48);
        assert_eq!(offset_of!(CwSessionInfo, app), 8);
        assert_eq!(offset_of!(CwSessionInfo, hdr_capable), 40);
        assert_eq!(size_of::<CwSessionEvent>(), 56);
        assert_eq!(offset_of!(CwSessionEvent, app), 8);
        assert_eq!(offset_of!(CwSessionEvent, target_fps), 40);
        assert_eq!(offset_of!(CwSessionEvent, target_bitrate_kbps), 44);
        assert_eq!(offset_of!(CwSessionEvent, fec_ratio_permille), 48);
        assert_eq!(offset_of!(CwSessionEvent, close_code), 52);
        assert_eq!(size_of::<CwAppEntry>(), 24);
        assert_eq!(offset_of!(CwAppEntry, cover_etag), 16);
        assert_eq!(size_of::<CwAppCover>(), 32);
        assert_eq!(offset_of!(CwAppCover, cover_etag), 8);
        assert_eq!(offset_of!(CwAppCover, data_ptr), 16);
        assert_eq!(size_of::<CwSessionConfig>(), 80);
        assert_eq!(size_of::<CwVideoConfig>(), 16);
        assert_eq!(offset_of!(CwVideoConfig, hdr), 14);
        assert_eq!(size_of::<CwWarpConfig>(), 10);
        assert_eq!(size_of::<CwAudioConfig>(), 12);
        assert_eq!(offset_of!(CwAudioConfig, sample_rate_hz), 4);
        assert_eq!(offset_of!(CwAudioConfig, bitrate_kbps), 8);
        assert_eq!(size_of::<CwAudioAction>(), 8);
        assert_eq!(size_of::<CwHidEvent>(), 8);
        assert_eq!(size_of::<CwAudioStats>(), 40);
        assert_eq!(offset_of!(CwAudioAction, data_len), 4);
    }

    #[test]
    fn ffi_identity_generate_roundtrip() {
        let cname = CString::new("prismplay-ios").unwrap();
        let mut cert_ptr = std::ptr::null_mut();
        let mut key_ptr = std::ptr::null_mut();
        let mut fp_ptr = std::ptr::null_mut();

        let status = unsafe {
            cw_identity_generate(cname.as_ptr(), &mut cert_ptr, &mut key_ptr, &mut fp_ptr)
        };
        assert_eq!(status, CwStatus::Ok);
        assert!(!cert_ptr.is_null());
        assert!(!key_ptr.is_null());
        assert!(!fp_ptr.is_null());

        let cert = unsafe { CStr::from_ptr(cert_ptr) }.to_str().unwrap();
        let key = unsafe { CStr::from_ptr(key_ptr) }.to_str().unwrap();
        let fp = unsafe { CStr::from_ptr(fp_ptr) }.to_str().unwrap();
        assert!(cert.contains("BEGIN CERTIFICATE"));
        assert!(key.contains("BEGIN PRIVATE KEY"));
        assert_eq!(fp.len(), 64);

        let reparsed = DeviceIdentity::from_pem(cert, key).unwrap();
        assert_eq!(reparsed.fingerprint.to_string(), fp);

        unsafe {
            cw_string_free(cert_ptr);
            cw_string_free(key_ptr);
            cw_string_free(fp_ptr);
            cw_string_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn ffi_null_pointer_safety() {
        let dummy_name = CString::new("client").unwrap();
        let mut dummy_ptr = std::ptr::null_mut();
        let mut out_len = 0usize;
        let mut buf = [0u8; 64];

        unsafe {
            assert_eq!(
                cw_identity_generate(
                    std::ptr::null(),
                    &mut dummy_ptr,
                    &mut dummy_ptr,
                    &mut dummy_ptr
                ),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_identity_generate(dummy_name.as_ptr(), std::ptr::null_mut(), &mut dummy_ptr, &mut dummy_ptr),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_core_push_input(
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_core_build_uplink_input(
                    std::ptr::null_mut(),
                    0,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut out_len
                ),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_core_push_video_slice(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    0,
                    std::ptr::null_mut()
                ),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_session_connect(std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut()),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_session_send_datagram(std::ptr::null_mut(), std::ptr::null(), 0),
                CwStatus::NullPointer
            );
            assert_eq!(
                cw_session_recv_datagram(
                    std::ptr::null_mut(),
                    0,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut out_len
                ),
                CwStatus::NullPointer
            );
            assert_eq!(cw_session_rebind_socket(std::ptr::null_mut()), CwStatus::NullPointer);

            cw_core_free(std::ptr::null_mut());
            cw_encoded_frame_free(std::ptr::null_mut());
            cw_hud_mask_free(std::ptr::null_mut());
            cw_session_disconnect(std::ptr::null_mut());
        }
    }

    #[test]
    fn ffi_core_video_fec_and_warp_pipeline() {
        let core = cw_core_new(128);
        assert!(!core.is_null());

        let video_cfg = CwVideoConfig {
            codec: VideoCodec::Hevc as u8,
            width: 1488,
            height: 848,
            fps: 60,
            bitrate_kbps: 2500,
            max_datagram_payload: 1180,
            hdr: false,
        };
        let warp_cfg = CwWarpConfig {
            enabled: true,
            overscan_percent: 8,
            hud_mask_enabled: true,
            fov_deg: 90,
            nominal_width: 1280,
            nominal_height: 720,
            hud_grid_w: 8,
            hud_grid_h: 8,
        };

        unsafe {
            assert_eq!(cw_core_configure_warp(core, &warp_cfg, &video_cfg), CwStatus::Ok);

            // Empty core has no uplink input yet.
            let mut small = [0u8; 8];
            let mut out_len = 0usize;
            assert_eq!(
                cw_core_build_uplink_input(core, 1_000, small.as_mut_ptr(), small.len(), &mut out_len),
                CwStatus::BufferTooSmall
            );
            assert_eq!(out_len, UplinkInputDatagram::SIZE);

            let mut pkt = [0u8; 64];
            assert_eq!(
                cw_core_build_uplink_input(core, 1_000, pkt.as_mut_ptr(), pkt.len(), &mut out_len),
                CwStatus::NoData
            );

            // Push controller samples at 0 us, 1000 us, 9000 us and stamp uplink seq #1 at sample #1.
            let mut idx = 0u64;
            let s1 = CwInputState {
                buttons: buttons::SOUTH,
                rx: 16_384,
                ..Default::default()
            };
            assert_eq!(cw_core_push_input(core, 1_000, &s1, &mut idx), CwStatus::Ok);
            assert_eq!(idx, 0);
            assert_eq!(
                cw_core_build_uplink_input(core, 1_000, pkt.as_mut_ptr(), pkt.len(), &mut out_len),
                CwStatus::Ok
            );
            assert_eq!(out_len, UplinkInputDatagram::SIZE);
            let parsed_in = UplinkInputDatagram::from_wire_bytes(&pkt[..out_len]).unwrap();
            assert_eq!(parsed_in.seq_id.get(), 1);
            assert_eq!(parsed_in.current.rx.get(), 16_384);

            // Subsequent local sample captured after seq #1 for right-stick reprojection integration.
            let s2 = CwInputState {
                rx: 32_767,
                ..Default::default()
            };
            assert_eq!(cw_core_push_input(core, 5_000, &s2, std::ptr::null_mut()), CwStatus::Ok);

            // Encode a multi-slice IDR frame with 1 RS parity slice, drop data slice #1, and push parity.
            let frame_bytes = vec![0xABu8; 3_000];
            let fec = encode_frame_fec(&frame_bytes, 1180, 1).unwrap();
            assert!(fec.data_slices.len() >= 3);
            let total_data = fec.data_slices.len() as u16;
            let total_parity = fec.parity_slices.len() as u16;

            let mut out_frame = std::mem::zeroed::<CwEncodedFrame>();
            let mut slice_wire = Vec::new();
            for (slice_idx, slice) in fec.data_slices.iter().enumerate() {
                if slice_idx == 1 {
                    continue; // Simulate cellular packet loss.
                }
                let hdr = DownlinkVideoSliceHeader::new(
                    42,
                    1,
                    10_000,
                    slice_idx as u16,
                    total_data,
                    total_parity,
                    VIDEO_FLAG_IDR,
                );
                hdr.encode_slice(slice, &mut slice_wire).unwrap();
                let st = cw_core_push_video_slice(
                    core,
                    slice_wire.as_ptr(),
                    slice_wire.len(),
                    20_000,
                    &mut out_frame,
                );
                assert_eq!(st, CwStatus::NoData);
            }

            let parity_hdr = DownlinkVideoSliceHeader::new(
                42,
                1,
                10_000,
                0,
                total_data,
                total_parity,
                VIDEO_FLAG_IDR | VIDEO_FLAG_FEC_PARITY,
            );
            parity_hdr
                .encode_slice(&fec.parity_slices[0], &mut slice_wire)
                .unwrap();
            assert_eq!(
                cw_core_push_video_slice(
                    core,
                    slice_wire.as_ptr(),
                    slice_wire.len(),
                    21_000,
                    &mut out_frame
                ),
                CwStatus::Ok
            );
            assert_eq!(out_frame.frame_id, 42);
            assert_eq!(out_frame.fec_recovered_slices, 1);
            let decoded_bytes = std::slice::from_raw_parts(out_frame.data_ptr, out_frame.data_len);
            assert_eq!(decoded_bytes, frame_bytes.as_slice());
            cw_encoded_frame_free(&mut out_frame);
            assert!(out_frame.data_ptr.is_null());

            // SCReAM feedback generation + decoder error IDR flagging.
            assert_eq!(cw_core_notify_decode_error(core), CwStatus::Ok);
            let mut fb_buf = [0u8; 32];
            assert_eq!(
                cw_core_build_network_feedback(core, fb_buf.as_mut_ptr(), fb_buf.len(), &mut out_len),
                CwStatus::Ok
            );
            assert_eq!(out_len, UplinkNetworkFeedbackDatagram::SIZE);
            assert_eq!(fb_buf[0], DatagramType::UplinkNetworkFeedback as u8);

            // Warp telemetry + HUD mask + 120 Hz Metal reprojection matrix.
            let telem = DownlinkWarpTelemetryDatagram::new(
                7,
                0.8,
                0.0,
                16_000,
                0.95,
                2.0,
                0.0,
                WARP_FLAG_LOCKED | WARP_FLAG_PANNING,
            );
            assert_eq!(
                cw_core_push_warp_telemetry(
                    core,
                    telem.as_wire_bytes().as_ptr(),
                    DownlinkWarpTelemetryDatagram::SIZE
                ),
                CwStatus::Ok
            );

            let mut tiles = vec![false; 64];
            tiles[0] = true;
            let (hud_payload, is_raw, active_tiles) = encode_hud_mask(8, 8, &tiles).unwrap();
            let mut hud_flags = HUD_MASK_FLAG_ENABLED;
            if is_raw {
                hud_flags |= HUD_MASK_FLAG_RAW_BITPACK;
            }
            let hud_hdr = DownlinkHudMaskHeader::new(
                9,
                8,
                8,
                hud_payload.len() as u16,
                active_tiles,
                hud_flags,
            );
            let mut hud_wire = Vec::new();
            hud_hdr.encode_packet(&hud_payload, &mut hud_wire).unwrap();
            assert_eq!(
                cw_core_push_hud_mask(core, hud_wire.as_ptr(), hud_wire.len()),
                CwStatus::Ok
            );

            let mut mask = std::mem::zeroed::<CwHudMask>();
            assert_eq!(cw_core_take_dirty_hud_mask(core, &mut mask), CwStatus::Ok);
            assert_eq!(mask.grid_w, 8);
            assert_eq!(mask.grid_h, 8);
            assert_eq!(mask.texels_len, 64);
            let texels = std::slice::from_raw_parts(mask.texels_ptr, mask.texels_len);
            assert_eq!(texels[0], 255);
            cw_hud_mask_free(&mut mask);
            assert_eq!(cw_core_take_dirty_hud_mask(core, &mut mask), CwStatus::NoData);

            let mut warp_params = CwWarpRenderParams::default();
            assert_eq!(
                cw_core_compute_reprojection(core, 1, 17_000, &mut warp_params),
                CwStatus::Ok
            );
            assert!(warp_params.uv_shift[0].abs() > 0.001);
            assert_eq!(warp_params.hud_mask_enabled, 1.0);
            assert!(warp_params.overscan_min_uv[0] > 0.05);

            cw_core_free(core);
        }
    }

    #[test]
    fn ffi_session_loopback_connect_and_rebind() {
        let cname = CString::new("prismplay-ios").unwrap();
        let mut cert_ptr = std::ptr::null_mut();
        let mut key_ptr = std::ptr::null_mut();
        let mut fp_ptr = std::ptr::null_mut();
        unsafe {
            assert_eq!(
                cw_identity_generate(cname.as_ptr(), &mut cert_ptr, &mut key_ptr, &mut fp_ptr),
                CwStatus::Ok
            );
        }

        let client_fp_str = unsafe { CStr::from_ptr(fp_ptr) }.to_str().unwrap().to_owned();
        let client_fp = CertFingerprint::from_str(&client_fp_str).unwrap();

        let host_id = DeviceIdentity::generate_ed25519("cellwarp-host").unwrap();
        let host_fp_c = CString::new(host_id.fingerprint.to_string()).unwrap();

        let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
        let (before_tx, before_rx) = mpsc::channel::<u16>();
        let (port_tx, port_rx) = mpsc::channel::<(u16, u16)>();

        let host_handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let mut trusted = HashSet::new();
                trusted.insert(client_fp);
                let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
                let host = HostEndpoint::bind(bind, &host_id, trusted, false).unwrap();
                addr_tx.send(host.local_addr()).unwrap();

                let conn = host.accept_connection().await.unwrap().unwrap();
                let (quic_conn, mut ctrl) = conn.split();

                match ctrl.recv().await.unwrap() {
                    ControlMessage::ClientHello { input_rate_hz, .. } => {
                        ctrl.send(&ControlMessage::ServerHello {
                            protocol_version: cellwarp_protocol::wire::PROTOCOL_VERSION,
                            max_datagram_payload: 1180,
                            negotiated_input_rate_hz: input_rate_hz,
                        })
                        .await
                        .unwrap();
                    }
                    other => panic!("unexpected msg: {other:?}"),
                }

                match ctrl.recv().await.unwrap() {
                    ControlMessage::WarpOffer(w) => {
                        ctrl.send(&ControlMessage::WarpAccept(w)).await.unwrap();
                    }
                    other => panic!("unexpected msg: {other:?}"),
                }

                match ctrl.recv().await.unwrap() {
                    ControlMessage::VideoOffer(v) => {
                        ctrl.send(&ControlMessage::VideoAccept(v)).await.unwrap();
                    }
                    other => panic!("unexpected msg: {other:?}"),
                }

                let first = quic_conn.read_datagram().await.unwrap();
                assert_eq!(first.as_ref(), b"before-handoff");
                let port_before = quic_conn.remote_address().port();
                before_tx.send(port_before).unwrap();

                let second = quic_conn.read_datagram().await.unwrap();
                assert_eq!(second.as_ref(), b"after-handoff");
                let port_after = quic_conn.remote_address().port();
                port_tx.send((port_before, port_after)).unwrap();

                quic_conn
                    .send_datagram(Bytes::from_static(b"downlink-pong"))
                    .unwrap();

                // Wait until client closes cleanly so downlink datagram delivery completes.
                let _ = quic_conn.closed().await;
                host.close();
            });
        });

        let host_addr = addr_rx.recv().unwrap();
        let host_addr_c = CString::new(host_addr.to_string()).unwrap();
        let server_name_c = CString::new("cellwarp-host").unwrap();

        let cfg = CwSessionConfig {
            host_addr: host_addr_c.as_ptr(),
            server_name: server_name_c.as_ptr(),
            client_name: cname.as_ptr(),
            client_cert_pem: cert_ptr,
            client_key_pem: key_ptr,
            expected_host_fingerprint: host_fp_c.as_ptr(),
            uplink_rate_hz: 250,
            video: CwVideoConfig {
                codec: VideoCodec::Hevc as u8,
                width: 1488,
                height: 848,
                fps: 60,
                bitrate_kbps: 2500,
                max_datagram_payload: 0,
                hdr: false,
            },
            warp: CwWarpConfig {
                enabled: true,
                overscan_percent: 8,
                hud_mask_enabled: true,
                fov_deg: 90,
                nominal_width: 1280,
                nominal_height: 720,
                hud_grid_w: 16,
                hud_grid_h: 9,
            },
        };

        unsafe {
            let mut negotiated = std::mem::zeroed::<CwNegotiatedSession>();
            let mut session = std::ptr::null_mut();
            assert_eq!(
                cw_session_connect(&cfg, &mut negotiated, &mut session),
                CwStatus::Ok
            );
            assert!(!session.is_null());
            assert_eq!(negotiated.protocol_version, cellwarp_protocol::wire::PROTOCOL_VERSION);
            assert_eq!(negotiated.max_datagram_payload, 1180);
            assert_eq!(negotiated.video.max_datagram_payload, 1180);
            assert_eq!(negotiated.negotiated_input_rate_hz, 250);
            assert_eq!(negotiated.warp.overscan_percent, 8);

            let before = b"before-handoff";
            assert_eq!(
                cw_session_send_datagram(session, before.as_ptr(), before.len()),
                CwStatus::Ok
            );
            let _observed_port_before = before_rx.recv().unwrap();

            assert_eq!(cw_session_rebind_socket(session), CwStatus::Ok);
            let after = b"after-handoff";
            assert_eq!(
                cw_session_send_datagram(session, after.as_ptr(), after.len()),
                CwStatus::Ok
            );

            let (port_before, port_after) = port_rx.recv().unwrap();
            assert_ne!(port_before, port_after);

            let mut rx_buf = [0u8; 64];
            let mut rx_len = 0usize;
            assert_eq!(
                cw_session_recv_datagram(session, 2_000, rx_buf.as_mut_ptr(), rx_buf.len(), &mut rx_len),
                CwStatus::Ok
            );
            assert_eq!(&rx_buf[..rx_len], b"downlink-pong");

            assert_eq!(
                cw_session_recv_datagram(session, 5, rx_buf.as_mut_ptr(), rx_buf.len(), &mut rx_len),
                CwStatus::NoData
            );

            cw_session_disconnect(session);
            cw_string_free(cert_ptr);
            cw_string_free(key_ptr);
            cw_string_free(fp_ptr);
        }

        host_handle.join().unwrap();
    }
}
