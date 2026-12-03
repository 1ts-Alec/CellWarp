//! Video stream negotiation parameters and cellular ROI quantization maps.

use crate::ProtocolError;

/// Negotiated video compression codec.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    Hevc = 1,
    Av1 = 2,
    H264 = 3,
}

impl TryFrom<u8> for VideoCodec {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Hevc),
            2 => Ok(Self::Av1),
            3 => Ok(Self::H264),
            _ => Err(ProtocolError::InvalidControlFrame("unknown video codec")),
        }
    }
}

/// Hardware encoder surface pixel format.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    /// 8-bit 4:2:0 YUV (`NV12`).
    Nv12 = 1,
    /// 10-bit 4:2:0 YUV (`P010`), SDR (BT.709).
    P010 = 2,
    /// HDR10: 10-bit 4:2:0 YUV (`P010`) carrying BT.2020 primaries, the
    /// SMPTE ST 2084 (PQ) transfer function and BT.2020 non-constant-luminance
    /// YCbCr (limited range). The host composites in PQ and signals it in the
    /// HEVC VUI plus mastering-display / content-light-level SEI.
    Hdr10 = 3,
}

impl PixelFormat {
    /// `true` for 10-bit formats (HEVC Main10).
    pub fn is_10bit(self) -> bool {
        matches!(self, Self::P010 | Self::Hdr10)
    }

    /// `true` when the stream is HDR (BT.2100 PQ).
    pub fn is_hdr(self) -> bool {
        matches!(self, Self::Hdr10)
    }
}

impl TryFrom<u8> for PixelFormat {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Nv12),
            2 => Ok(Self::P010),
            3 => Ok(Self::Hdr10),
            _ => Err(ProtocolError::InvalidControlFrame("unknown pixel format")),
        }
    }
}

/// Region-of-Interest quantization map presets tuned for low-bitrate cellular streaming.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RoiPreset {
    Off = 0,
    /// Boosts center reticle/character (`-5` QP) and bottom subtitle strip (`-4` QP)
    /// while compressing outer skybox/borders (`+4` QP).
    DefaultGameplay = 1,
    /// Stronger boost on wider bottom subtitle/dialog region (`-6` QP).
    SubtitlesHeavy = 2,
}

impl TryFrom<u8> for RoiPreset {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Off),
            1 => Ok(Self::DefaultGameplay),
            2 => Ok(Self::SubtitlesHeavy),
            _ => Err(ProtocolError::InvalidControlFrame("unknown ROI preset")),
        }
    }
}

/// A single Region-of-Interest rectangle and its signed QP delta.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RoiRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub qp_delta: i8,
}

/// Negotiated stream configuration exchanged during `VideoOffer` / `VideoAccept`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VideoStreamConfig {
    pub codec: VideoCodec,
    pub pixel_format: PixelFormat,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub intra_refresh_frames: u16,
    pub roi_preset: RoiPreset,
}

impl Default for VideoStreamConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 2500,
            intra_refresh_frames: 45,
            roi_preset: RoiPreset::DefaultGameplay,
        }
    }
}

#[inline]
fn align_down(val: u16, align: u16) -> u16 {
    (val / align) * align
}

#[inline]
fn align_up_clamped(val: u16, align: u16, max: u16) -> u16 {
    let rounded = val.saturating_add(align - 1) / align * align;
    rounded.min(max)
}

fn make_centered_rect(
    frame_w: u16,
    frame_h: u16,
    pct_w: u32,
    pct_h: u32,
    align: u16,
    qp_delta: i8,
) -> RoiRect {
    let raw_w = ((u32::from(frame_w) * pct_w) / 100) as u16;
    let raw_h = ((u32::from(frame_h) * pct_h) / 100) as u16;
    let x = align_down(frame_w.saturating_sub(raw_w) / 2, align);
    let y = align_down(frame_h.saturating_sub(raw_h) / 2, align);
    let width = align_up_clamped(raw_w.max(align), align, frame_w.saturating_sub(x));
    let height = align_up_clamped(raw_h.max(align), align, frame_h.saturating_sub(y));
    RoiRect {
        x,
        y,
        width,
        height,
        qp_delta,
    }
}

fn make_bottom_strip_rect(
    frame_w: u16,
    frame_h: u16,
    pct_w: u32,
    pct_h: u32,
    align: u16,
    qp_delta: i8,
) -> RoiRect {
    let raw_w = ((u32::from(frame_w) * pct_w) / 100) as u16;
    let raw_h = ((u32::from(frame_h) * pct_h) / 100) as u16;
    let x = align_down(frame_w.saturating_sub(raw_w) / 2, align);
    let y = align_down(frame_h.saturating_sub(raw_h), align);
    let width = align_up_clamped(raw_w.max(align), align, frame_w.saturating_sub(x));
    let height = frame_h.saturating_sub(y);
    RoiRect {
        x,
        y,
        width,
        height,
        qp_delta,
    }
}

/// Build an ordered list of [`RoiRect`]s aligned to `block_align` (e.g. `64` for
/// HEVC CTUs or `16` for H.264 macroblocks).
///
/// Regions are ordered from highest priority (negative QP delta) to lowest
/// priority (full-frame background positive QP delta) because VAAPI evaluates
/// overlapping rectangles in array order.
pub fn build_roi_map(
    width: u16,
    height: u16,
    preset: RoiPreset,
    block_align: u16,
) -> Vec<RoiRect> {
    if preset == RoiPreset::Off || width == 0 || height == 0 {
        return Vec::new();
    }
    let align = block_align.max(16);

    match preset {
        RoiPreset::Off => Vec::new(),
        RoiPreset::DefaultGameplay => vec![
            make_centered_rect(width, height, 36, 36, align, -5),
            make_bottom_strip_rect(width, height, 72, 16, align, -4),
            RoiRect {
                x: 0,
                y: 0,
                width,
                height,
                qp_delta: 4,
            },
        ],
        RoiPreset::SubtitlesHeavy => vec![
            make_centered_rect(width, height, 36, 36, align, -4),
            make_bottom_strip_rect(width, height, 80, 20, align, -6),
            RoiRect {
                x: 0,
                y: 0,
                width,
                height,
                qp_delta: 4,
            },
        ],
    }
}

/// Negotiated Phase 4 client-side reprojection, overscan, & HUD masking parameters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WarpStreamConfig {
    pub enabled: bool,
    /// Per-edge extra border capture percentage (`0..=10`; `8` renders `W * 1.16 x H * 1.16`).
    pub overscan_pct: u8,
    /// Horizontal camera field of view in degrees (default `90`).
    pub fov_deg: u16,
    pub hud_mask_enabled: bool,
    pub hud_grid_w: u8,
    pub hud_grid_h: u8,
    /// Active nominal display resolution before overscan padding.
    pub nominal_width: u16,
    pub nominal_height: u16,
}

impl Default for WarpStreamConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            overscan_pct: 0,
            fov_deg: 90,
            hud_mask_enabled: true,
            hud_grid_w: crate::hud_mask::HUD_MASK_DEFAULT_GRID_W,
            hud_grid_h: crate::hud_mask::HUD_MASK_DEFAULT_GRID_H,
            nominal_width: 1280,
            nominal_height: 720,
        }
    }
}

/// Compute VAAPI-aligned host overscan dimensions (`W * (1 + 2m) x H * (1 + 2m)`)
/// so the center `[margin, 1 - margin]` preserves a crisp 1:1 texel ratio.
pub fn overscan_dimensions(nominal_w: u16, nominal_h: u16, overscan_pct: u8) -> (u16, u16) {
    let pct = u32::from(overscan_pct.min(10));
    if pct == 0 {
        return (nominal_w, nominal_h);
    }
    let raw_w = (u32::from(nominal_w) * (100 + 2 * pct)).div_ceil(100) as u16;
    let raw_h = (u32::from(nominal_h) * (100 + 2 * pct)).div_ceil(100) as u16;
    (
        align_up_clamped(raw_w, 16, 7680),
        align_up_clamped(raw_h, 16, 4320),
    )
}

/// Compute symmetric UV crop margin `(margin_u, margin_v)` matching `margin / (1 + 2 * margin)`
/// while honoring exact integer pixel boundaries of aligned `encoded_w x encoded_h`.
pub fn overscan_uv_margin(
    nominal_w: u16,
    nominal_h: u16,
    encoded_w: u16,
    encoded_h: u16,
) -> (f32, f32) {
    if encoded_w <= nominal_w || encoded_h <= nominal_h || encoded_w == 0 || encoded_h == 0 {
        return (0.0, 0.0);
    }
    let mu = f32::from(encoded_w - nominal_w) / (2.0 * f32::from(encoded_w));
    let mv = f32::from(encoded_h - nominal_h) / (2.0 * f32::from(encoded_h));
    (mu, mv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roi_map_aligns_clamps_and_orders_by_priority() {
        assert!(build_roi_map(1280, 720, RoiPreset::Off, 64).is_empty());

        let rects = build_roi_map(1280, 720, RoiPreset::DefaultGameplay, 64);
        assert_eq!(rects.len(), 3);

        // Priority order: center (-5), subtitle strip (-4), background (+4).
        assert_eq!(rects[0].qp_delta, -5);
        assert_eq!(rects[1].qp_delta, -4);
        assert_eq!(rects[2].qp_delta, 4);

        for r in &rects {
            assert!(r.width > 0 && r.height > 0);
            assert!(r.x + r.width <= 1280);
            assert!(r.y + r.height <= 720);
        }
        assert_eq!(rects[0].x % 64, 0);
        assert_eq!(rects[0].y % 64, 0);
        assert_eq!(rects[1].x % 64, 0);
        assert_eq!(rects[1].y % 64, 0);
    }

    #[test]
    fn overscan_dimensions_and_uv_margin_preserve_center_texels() {
        assert_eq!(overscan_dimensions(1920, 1080, 0), (1920, 1080));
        assert_eq!(overscan_uv_margin(1280, 720, 1280, 720), (0.0, 0.0));

        // 8% per edge -> W * 1.16 x H * 1.16 aligned to 16px (1488x848)
        let (ov_w, ov_h) = overscan_dimensions(1280, 720, 8);
        assert_eq!((ov_w, ov_h), (1488, 848));
        let (mu, mv) = overscan_uv_margin(1280, 720, ov_w, ov_h);
        // 1 - 2*mu == 1280 / 1488 (exact 1:1 center texel ratio)
        let center_w_px = f32::from(ov_w) * (1.0 - 2.0 * mu);
        let center_h_px = f32::from(ov_h) * (1.0 - 2.0 * mv);
        assert!((center_w_px - 1280.0).abs() < 1e-3);
        assert!((center_h_px - 720.0).abs() < 1e-3);
        assert!((mu - 0.0699).abs() < 0.002);
    }
}
