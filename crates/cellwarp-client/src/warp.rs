//! Pure-Rust Phase 4 perceptual latency hiding engine (Metal / Vulkan ready).
//!
//! Integrates high-rate controller right-stick deltas stored in [`InputRingBuffer`]
//! since the displayed frame's `ack_input_seq`, computes perspective camera homography
//! reprojection matrices with smooth transition washout, and manages host-calibrated
//! camera gains + RLE HUD mask updates.

use cellwarp_protocol::hud_mask::{decode_hud_mask, HUD_MASK_DEFAULT_GRID_H, HUD_MASK_DEFAULT_GRID_W};
use cellwarp_protocol::video::{overscan_uv_margin, VideoStreamConfig, WarpStreamConfig};
use cellwarp_protocol::wire::{
    DownlinkHudMaskHeader, DownlinkWarpTelemetryDatagram, HUD_MASK_FLAG_CLEAR,
    HUD_MASK_FLAG_ENABLED, HUD_MASK_FLAG_RAW_BITPACK, WARP_FLAG_LOCKED, WARP_FLAG_PANNING,
};

use crate::ring_buffer::InputRingBuffer;
use crate::ClientError;

/// Shader-ready 120 Hz perspective reprojection uniform payload (std140/push-constant aligned).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct WarpRenderParams {
    /// Column vectors of the 3×3 inverse homography in nominal `[0, 1]` UV space (`vec3` padded to `[f32; 4]`).
    pub inv_homography_cols: [[f32; 4]; 3],
    /// Effective center-screen normalized UV shift `(du, dv)` applied this refresh.
    pub uv_shift: [f32; 2],
    /// Minimum UV inside encoded texture corresponding to nominal screen `(0, 0)`.
    pub overscan_min_uv: [f32; 2],
    /// Maximum UV inside encoded texture corresponding to nominal screen `(1, 1)`.
    pub overscan_max_uv: [f32; 2],
    /// `1.0` when HUD static pixel masking is active, `0.0` otherwise.
    pub hud_mask_enabled: f32,
}

impl Default for WarpRenderParams {
    fn default() -> Self {
        Self {
            inv_homography_cols: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
            uv_shift: [0.0, 0.0],
            overscan_min_uv: [0.0, 0.0],
            overscan_max_uv: [1.0, 1.0],
            hud_mask_enabled: 0.0,
        }
    }
}

/// Pure-Rust client-side warp controller feeding the 120 Hz Metal/Vulkan compositor.
#[derive(Debug)]
pub struct ClientWarpController {
    enabled: bool,
    fov_deg: f32,
    aspect_ratio: f32,
    overscan_margin_uv: [f32; 2],

    gain_x_uv_per_s: f32,
    gain_y_uv_per_s: f32,
    est_lag_us: u32,
    confidence: f32,
    is_locked: bool,
    is_panning: bool,
    last_telemetry_seq: u32,

    hud_enabled: bool,
    hud_grid_w: u8,
    hud_grid_h: u8,
    hud_mask_seq: u32,
    hud_texels: Vec<u8>,
    hud_dirty: bool,
    hud_active_tiles: u16,

    last_ack_seq: u32,
    last_render_us: Option<u32>,
    last_raw_shift: [f32; 2],
    washout_offset: [f32; 2],
}

impl Default for ClientWarpController {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientWarpController {
    pub fn new() -> Self {
        let gw = HUD_MASK_DEFAULT_GRID_W;
        let gh = HUD_MASK_DEFAULT_GRID_H;
        Self {
            enabled: true,
            fov_deg: 90.0,
            aspect_ratio: 16.0 / 9.0,
            overscan_margin_uv: [0.0, 0.0],
            gain_x_uv_per_s: 0.0,
            gain_y_uv_per_s: 0.0,
            est_lag_us: 0,
            confidence: 0.0,
            is_locked: false,
            is_panning: false,
            last_telemetry_seq: 0,
            hud_enabled: true,
            hud_grid_w: gw,
            hud_grid_h: gh,
            hud_mask_seq: 0,
            hud_texels: vec![0u8; usize::from(gw) * usize::from(gh)],
            hud_dirty: true,
            hud_active_tiles: 0,
            last_ack_seq: 0,
            last_render_us: None,
            last_raw_shift: [0.0, 0.0],
            washout_offset: [0.0, 0.0],
        }
    }

    pub fn configure(&mut self, warp: &WarpStreamConfig, video: &VideoStreamConfig) {
        self.enabled = warp.enabled;
        self.fov_deg = f32::from(warp.fov_deg.clamp(50, 120));
        self.aspect_ratio =
            f32::from(warp.nominal_width.max(1)) / f32::from(warp.nominal_height.max(1));
        let (mu, mv) = overscan_uv_margin(
            warp.nominal_width,
            warp.nominal_height,
            video.width,
            video.height,
        );
        self.overscan_margin_uv = [mu, mv];
        self.hud_enabled = warp.hud_mask_enabled;
        self.hud_grid_w = warp.hud_grid_w.max(1);
        self.hud_grid_h = warp.hud_grid_h.max(1);
        self.hud_texels = vec![0u8; usize::from(self.hud_grid_w) * usize::from(self.hud_grid_h)];
        self.hud_dirty = true;
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn is_locked(&self) -> bool {
        self.is_locked
    }

    pub fn confidence(&self) -> f32 {
        self.confidence
    }

    pub fn gains(&self) -> (f32, f32) {
        (self.gain_x_uv_per_s, self.gain_y_uv_per_s)
    }

    pub fn hud_active_tiles(&self) -> u16 {
        self.hud_active_tiles
    }

    /// Update calibrated host camera sensitivity and lock state from `DownlinkWarpTelemetryDatagram`.
    pub fn on_warp_telemetry(&mut self, msg: &DownlinkWarpTelemetryDatagram) {
        self.last_telemetry_seq = msg.seq_id.get();
        self.gain_x_uv_per_s = msg.gain_x_uv_per_s();
        self.gain_y_uv_per_s = msg.gain_y_uv_per_s();
        self.est_lag_us = msg.est_lag_us.get();
        self.confidence = msg.confidence();
        self.is_locked = (msg.flags & WARP_FLAG_LOCKED) != 0;
        self.is_panning = (msg.flags & WARP_FLAG_PANNING) != 0;
    }

    /// Apply a compressed/bitpacked HUD mask datagram cleanly, flagging texture upload when updated.
    pub fn on_hud_mask_datagram(
        &mut self,
        hdr: &DownlinkHudMaskHeader,
        payload: &[u8],
    ) -> Result<(), ClientError> {
        if (hdr.flags & HUD_MASK_FLAG_CLEAR) != 0 {
            self.hud_texels.fill(0);
            self.hud_active_tiles = 0;
            self.hud_dirty = true;
            return Ok(());
        }
        let is_raw = (hdr.flags & HUD_MASK_FLAG_RAW_BITPACK) != 0;
        let texels = decode_hud_mask(hdr.grid_w, hdr.grid_h, is_raw, payload)?;
        self.hud_grid_w = hdr.grid_w;
        self.hud_grid_h = hdr.grid_h;
        self.hud_mask_seq = hdr.mask_seq.get();
        self.hud_active_tiles = hdr.active_tiles.get();
        self.hud_enabled = (hdr.flags & HUD_MASK_FLAG_ENABLED) != 0;
        self.hud_texels = texels;
        self.hud_dirty = true;
        Ok(())
    }

    /// Take pending decoded `R8_UNORM` HUD mask `(grid_w, grid_h, texels)` if modified since last upload.
    pub fn take_dirty_hud_mask(&mut self) -> Option<(u8, u8, Vec<u8>)> {
        if !self.hud_dirty {
            return None;
        }
        self.hud_dirty = false;
        Some((self.hud_grid_w, self.hud_grid_h, self.hud_texels.clone()))
    }

    /// Integrate local high-rate right-stick samples between `ack_input_seq` and `render_now_us`,
    /// compute perspective inverse homography matrix & overscan bounds for the 120 Hz compositor.
    pub fn compute_reprojection(
        &mut self,
        ring: &InputRingBuffer,
        ack_input_seq: u32,
        render_now_us: u32,
    ) -> WarpRenderParams {
        let dt_render_s = self
            .last_render_us
            .map(|prev| (render_now_us.wrapping_sub(prev) as f32 / 1_000_000.0).clamp(0.001, 0.1))
            .unwrap_or(1.0 / 120.0);
        self.last_render_us = Some(render_now_us);

        let decay = (-dt_render_s / 0.040).exp();
        self.washout_offset[0] *= decay;
        self.washout_offset[1] *= decay;

        let min_uv = self.overscan_margin_uv;
        let max_uv = [1.0 - min_uv[0], 1.0 - min_uv[1]];
        let hud_flag = if self.hud_enabled && self.hud_active_tiles > 0 {
            1.0
        } else {
            0.0
        };

        if !self.enabled || !self.is_locked || self.confidence < 0.10 || ack_input_seq == 0 {
            self.last_ack_seq = ack_input_seq;
            self.last_raw_shift = [0.0, 0.0];
            return WarpRenderParams {
                overscan_min_uv: min_uv,
                overscan_max_uv: max_uv,
                hud_mask_enabled: hud_flag,
                ..Default::default()
            };
        }

        let (int_x_s, int_y_s) = integrate_stick_since_ack(ring, ack_input_seq, render_now_us);
        let weight = self.confidence.clamp(0.0, 1.0);
        let max_shift_x = (self.overscan_margin_uv[0] * 1.45).max(0.14);
        let max_shift_y = (self.overscan_margin_uv[1] * 1.45).max(0.12);

        let raw_x = (int_x_s * self.gain_x_uv_per_s * weight).clamp(-max_shift_x, max_shift_x);
        let raw_y = (int_y_s * self.gain_y_uv_per_s * weight).clamp(-max_shift_y, max_shift_y);

        // Smooth sudden jumps when a newly arrived host frame shifts `ack_input_seq` forward
        // cleanly, hiding slight camera gain mismatch rather than snapping pixels.
        if ack_input_seq != self.last_ack_seq && self.last_ack_seq != 0 {
            let step_err_x = self.last_raw_shift[0] - raw_x;
            let step_err_y = self.last_raw_shift[1] - raw_y;
            if step_err_x.abs() > 0.025 {
                self.washout_offset[0] = (self.washout_offset[0] + step_err_x * 0.35).clamp(-0.04, 0.04);
            }
            if step_err_y.abs() > 0.025 {
                self.washout_offset[1] = (self.washout_offset[1] + step_err_y * 0.35).clamp(-0.04, 0.04);
            }
        }
        self.last_ack_seq = ack_input_seq;
        self.last_raw_shift = [raw_x, raw_y];

        let shift_x = (raw_x + self.washout_offset[0]).clamp(-max_shift_x, max_shift_x);
        let shift_y = (raw_y + self.washout_offset[1]).clamp(-max_shift_y, max_shift_y);

        let cols = build_perspective_inv_homography(shift_x, shift_y, self.fov_deg, self.aspect_ratio);
        WarpRenderParams {
            inv_homography_cols: cols,
            uv_shift: [shift_x, shift_y],
            overscan_min_uv: min_uv,
            overscan_max_uv: max_uv,
            hud_mask_enabled: hud_flag,
        }
    }
}

/// Trapezoidally integrate normalized right-stick `(rx, ry)` velocity (`[-1, 1] * dt_s`)
/// across all resident local samples strictly between `ack_input_seq` and `render_now_us`.
pub fn integrate_stick_since_ack(
    ring: &InputRingBuffer,
    ack_input_seq: u32,
    render_now_us: u32,
) -> (f32, f32) {
    let Some(anchor) = ring.get_by_uplink_seq(ack_input_seq) else {
        return (0.0, 0.0);
    };
    let samples = ring.samples_since_ack(ack_input_seq);

    let mut acc_x = 0.0f32;
    let mut acc_y = 0.0f32;
    let mut prev_t = anchor.timestamp_us;
    let mut prev_x = f32::from(anchor.state.rx) / 32767.0;
    let mut prev_y = f32::from(anchor.state.ry) / 32767.0;

    for s in samples {
        let dt_us = s.timestamp_us.wrapping_sub(prev_t);
        if dt_us < 500_000 {
            let dt_s = (dt_us as f32) / 1_000_000.0;
            let cur_x = f32::from(s.state.rx) / 32767.0;
            let cur_y = f32::from(s.state.ry) / 32767.0;
            acc_x += 0.5 * (prev_x + cur_x) * dt_s;
            acc_y += 0.5 * (prev_y + cur_y) * dt_s;
            prev_t = s.timestamp_us;
            prev_x = cur_x;
            prev_y = cur_y;
        }
    }

    // Hold the latest 1000 Hz sample up to `render_now_us` (capped at 40 ms safety guard).
    let tail_us = render_now_us.wrapping_sub(prev_t);
    if tail_us < 40_000 {
        let tail_s = (tail_us as f32) / 1_000_000.0;
        acc_x += prev_x * tail_s;
        acc_y += prev_y * tail_s;
    }

    (acc_x, acc_y)
}

/// Construct column-major `3×3` inverse homography `H = K * R_y(yaw) * R_x(pitch) * K^-1`
/// mapping destination nominal UV `(u, v, 1)` -> source nominal UV `(u', v', w')`.
pub fn build_perspective_inv_homography(
    shift_u: f32,
    shift_v: f32,
    fov_deg: f32,
    aspect: f32,
) -> [[f32; 4]; 3] {
    if shift_u.abs() < 1e-6 && shift_v.abs() < 1e-6 {
        return [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ];
    }

    let half_fov = (fov_deg.clamp(45.0, 120.0) * 0.5).to_radians();
    let fx = 0.5 / half_fov.tan();
    let fy = fx * aspect.max(0.5);

    let yaw = (shift_u / fx).atan();
    let pitch = (shift_v / fy).atan();

    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();

    // R = R_y(yaw) * R_x(pitch) where center (0, 0, 1) -> (+sy*cp, +sp, cy*cp)
    // Wait: using R_y(yaw): [cy 0 sy; 0 1 0; -sy 0 cy], R_x(-pitch) so +sp maps to +v:
    // Let's write explicit matrix columns M = K * R * K^-1 cleanly:
    // R = [ [cy, sy*sp, sy*cp], [0, cp, -sp], [-sy, cy*sp, cy*cp] ] -> check (0,0,1) => (sy*cp, -sp, cy*cp),
    // so negate pitch angle -> sp_neg = -sp -> (0,0,1) => (sy*cp, +sp, cy*cp)!
    let r = [
        [cy, -sy * sp, sy * cp],
        [0.0, cp, sp],
        [-sy, -cy * sp, cy * cp],
    ];

    // K = [ [fx, 0, 0.5], [0, fy, 0.5], [0, 0, 1] ]
    // K^-1 = [ [1/fx, 0, -0.5/fx], [0, 1/fy, -0.5/fy], [0, 0, 1] ]
    let inv_fx = 1.0 / fx;
    let inv_fy = 1.0 / fy;

    let mul_k = |v: [f32; 3]| -> [f32; 3] {
        [
            fx * v[0] + 0.5 * v[2],
            fy * v[1] + 0.5 * v[2],
            v[2],
        ]
    };
    let eval_col = |kx: f32, ky: f32, kw: f32| -> [f32; 3] {
        // K^-1 * col
        let rx = inv_fx * kx - 0.5 * inv_fx * kw;
        let ry = inv_fy * ky - 0.5 * inv_fy * kw;
        let rz = kw;
        let rot = [
            r[0][0] * rx + r[0][1] * ry + r[0][2] * rz,
            r[1][0] * rx + r[1][1] * ry + r[1][2] * rz,
            r[2][0] * rx + r[2][1] * ry + r[2][2] * rz,
        ];
        mul_k(rot)
    };

    let c0 = eval_col(1.0, 0.0, 0.0);
    let c1 = eval_col(0.0, 1.0, 0.0);
    let c2 = eval_col(0.0, 0.0, 1.0);
    [
        [c0[0], c0[1], c0[2], 0.0],
        [c1[0], c1[1], c1[2], 0.0],
        [c2[0], c2[1], c2[2], 0.0],
    ]
}

#[cfg(test)]
mod tests {
    use cellwarp_protocol::hud_mask::encode_hud_mask;
    use cellwarp_protocol::input::InputState;

    use super::*;

    #[test]
    fn perspective_homography_projects_center_accurately_to_target_shift() {
        let cols = build_perspective_inv_homography(0.05, -0.03, 90.0, 16.0 / 9.0);
        // Multiply center point (0.5, 0.5, 1.0).
        let x = cols[0][0] * 0.5 + cols[1][0] * 0.5 + cols[2][0];
        let y = cols[0][1] * 0.5 + cols[1][1] * 0.5 + cols[2][1];
        let w = cols[0][2] * 0.5 + cols[1][2] * 0.5 + cols[2][2];
        let u = x / w;
        let v = y / w;
        assert!((u - 0.55).abs() < 0.002, "expected u ~ 0.55, got {u}");
        assert!((v - 0.47).abs() < 0.002, "expected v ~ 0.47, got {v}");
    }

    #[test]
    fn integrates_150ms_stick_buffer_and_decodes_hud_mask() {
        let mut ring = InputRingBuffer::new(256);
        let mut ack_seq = 0u32;
        // Fill 1000 Hz samples for 200 ms with right stick steadily held at ~50% right (+16384).
        for ms in 0..200u32 {
            ring.push_local(
                ms * 1_000,
                InputState {
                    rx: 16_384,
                    ry: -8_192,
                    ..Default::default()
                },
            );
            if ms == 50 {
                ack_seq = 10;
                ring.stamp_uplink_seq(ack_seq);
            }
        }

        let mut warp = ClientWarpController::new();
        let warp_cfg = WarpStreamConfig {
            overscan_pct: 8,
            ..Default::default()
        };
        let vid_cfg = VideoStreamConfig {
            width: 1488,
            height: 848,
            ..Default::default()
        };
        warp.configure(&warp_cfg, &vid_cfg);

        // Host locks calibration with gain_x = 0.8 UV/s, gain_y = 0.4 UV/s.
        let telemetry = DownlinkWarpTelemetryDatagram::new(
            1,
            0.80,
            0.40,
            16_000,
            0.95,
            -2.0,
            0.5,
            WARP_FLAG_LOCKED | WARP_FLAG_PANNING,
        );
        warp.on_warp_telemetry(&telemetry);

        let mut tiles = vec![false; usize::from(HUD_MASK_DEFAULT_GRID_W) * usize::from(HUD_MASK_DEFAULT_GRID_H)];
        tiles[0] = true;
        let (rle, is_raw, active) =
            encode_hud_mask(HUD_MASK_DEFAULT_GRID_W, HUD_MASK_DEFAULT_GRID_H, &tiles).unwrap();
        let mut flags = HUD_MASK_FLAG_ENABLED;
        if is_raw {
            flags |= HUD_MASK_FLAG_RAW_BITPACK;
        }
        let hdr = DownlinkHudMaskHeader::new(
            1,
            HUD_MASK_DEFAULT_GRID_W,
            HUD_MASK_DEFAULT_GRID_H,
            rle.len() as u16,
            active,
            flags,
        );
        warp.on_hud_mask_datagram(&hdr, &rle).unwrap();
        let (_, _, mask_bytes) = warp.take_dirty_hud_mask().unwrap();
        assert_eq!(mask_bytes[0], 255);

        // ~150ms unacknowledged delta (`50ms -> 200ms` = 0.15s) * 0.5 stick * 0.8 gain * 0.95 conf ~= 0.057 UV.
        let out = warp.compute_reprojection(&ring, ack_seq, 200_000);
        assert!((out.uv_shift[0] - 0.057).abs() < 0.005, "got {:?}", out.uv_shift);
        assert!(out.uv_shift[1] < -0.01);
        assert_eq!(out.hud_mask_enabled, 1.0);
        assert!(out.overscan_min_uv[0] > 0.06);
    }
}
