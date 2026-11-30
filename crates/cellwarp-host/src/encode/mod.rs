//! Hardware video encoder abstractions, GPU capability probing,
//! cellular HEVC/AV1 tuning, and QUIC slice emission.

pub mod hevc_headers;
pub mod pacer;
pub mod pipeline;
#[cfg(target_os = "linux")]
pub mod vaapi;

use std::path::Path;
use std::time::Duration;

use cellwarp_protocol::video::{VideoCodec, VideoStreamConfig};
use thiserror::Error;

use crate::capture::DmaBufFrame;

/// Errors emitted when probing, initializing, or driving a hardware video encoder.
#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("DRM/VAAPI device error: {0}")]
    Device(String),

    #[error("unsupported codec or pixel format: {0}")]
    Unsupported(String),

    #[error("encoder pipeline failure: {0}")]
    Pipeline(String),
}

/// Hardware encoder capabilities reported by runtime GPU probing (`polaris`-style).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuEncoderCapabilities {
    pub vendor: String,
    pub supported_codecs: Vec<VideoCodec>,
    pub supports_rolling_intra_refresh: bool,
    pub max_roi_regions: u8,
    pub roi_rc_qp_delta: bool,
    pub hevc_ctu_size: u16,
}

/// Compressed frame emitted by a [`VideoEncoder`] ready for MTU-safe QUIC slicing.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub frame_id: u32,
    pub ack_input_seq: u32,
    pub host_encode_ts_us: u32,
    pub is_idr: bool,
    pub intra_refresh: bool,
    pub data: Vec<u8>,
    pub encode_duration: Duration,
}

/// Hardware video encoder consuming zero-copy `DMA-BUF` frames directly in VRAM.
///
/// Future AV1 VAAPI / NVENC backends implement this trait without altering
/// [`pipeline`] or QUIC framing.
pub trait VideoEncoder: Send {
    fn config(&self) -> &VideoStreamConfig;

    fn encode_dmabuf(
        &mut self,
        frame: &DmaBufFrame,
        ack_input_seq: u32,
        host_encode_ts_us: u32,
        force_idr: bool,
    ) -> Result<EncodedFrame, EncodeError>;

    /// Dynamically adjust target bitrate (kbps) for Phase 3 congestion control.
    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), EncodeError>;

    /// Dynamically adjust target capture/encode framerate (e.g. `60`, `40`, `30`).
    fn set_fps(&mut self, fps: u16) -> Result<(), EncodeError>;

    /// Atomically update target bitrate (kbps) and framerate (fps).
    fn set_target_rate(&mut self, bitrate_kbps: u32, fps: u16) -> Result<(), EncodeError> {
        self.set_bitrate_kbps(bitrate_kbps)?;
        self.set_fps(fps)
    }
}

/// Query hardware encoder capabilities on `drm_device` (e.g. `/dev/dri/renderD128`).
#[cfg(target_os = "linux")]
pub fn probe_gpu_capabilities(drm_device: &Path) -> Result<GpuEncoderCapabilities, EncodeError> {
    vaapi::probe_vaapi_capabilities(drm_device)
}

/// Instantiate the best available zero-copy hardware encoder for `config`.
#[cfg(target_os = "linux")]
pub fn create_best_encoder(
    drm_device: &Path,
    config: VideoStreamConfig,
) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    match config.codec {
        VideoCodec::Hevc => Ok(Box::new(vaapi::VaapiHevcEncoder::new(drm_device, config)?)),
        VideoCodec::Av1 => Err(EncodeError::Unsupported(
            "AV1 hardware encode is not supported on this GPU (RX 6750 XT supports HEVC/H264 VAAPI)"
                .to_string(),
        )),
        VideoCodec::H264 => Err(EncodeError::Unsupported(
            "H264 VAAPI encoder backend is not wired in Phase 2 (use HEVC)".to_string(),
        )),
    }
}
