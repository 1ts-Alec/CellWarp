//! Rolling 4-second host camera-gain, pipeline lag, and menu/cutscene unlock estimator.
//!
//! Correlates 3×3 grid optical-flow velocities measured on GPU luma thumbnails against
//! incoming 16-bit right-stick `(rx, ry)` vectors using trimmed least-squares regression.
//!
//! ### Sign Convention
//! When the player deflects right-stick horizontally right (`rx > 0`), the 3D camera rotates
//! right, so world pixels on screen shift **left** (`flow_dx < 0`).
//! Consequently, the forward reprojection UV sample velocity needed on the client to predict a
//! newer frame from a stale texture is `sample_vel_uv = -world_flow_uv / dt`:
//! - Pushing stick right (`rx > 0`) yields `gain_x_uv_per_s > 0`, shifting texture lookup right
//!   (`u + offset`) so world objects translate left immediately.
//! - Normal vs inverted vertical aiming (`ry < 0` tilting up -> world moving down -> `flow_dy > 0`
//!   -> `gain_y > 0`; inverted Y -> `flow_dy < 0` -> `gain_y < 0`) is handled automatically via
//!   signed regression with zero per-game configuration.

use std::collections::VecDeque;

/// Configuration parameters for [`CameraGainCalibrator`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CameraCalibratorConfig {
    /// Rolling correlation window length in milliseconds (default `4_000` ms).
    pub window_ms: u64,
    /// Minimum normalized stick magnitude (`0..1`) counted as intentional aiming.
    pub min_stick_norm: f32,
    /// Minimum normalized flow speed (`UV/s`) considered active camera panning.
    pub min_pan_uv_per_s: f32,
    /// Minimum 3×3 grid coherence (`0..1`) required to treat flow as rigid camera panning.
    pub min_coherence: f32,
    /// Minimum correlated active panning frames before locking initial camera gain.
    pub min_samples_for_lock: usize,
    /// Candidate input-to-game lags searched (in milliseconds).
    pub max_search_lag_ms: u64,
}

impl Default for CameraCalibratorConfig {
    fn default() -> Self {
        Self {
            window_ms: 4_000,
            min_stick_norm: 0.08,
            min_pan_uv_per_s: 0.06,
            min_coherence: 0.55,
            min_samples_for_lock: 8,
            max_search_lag_ms: 135,
        }
    }
}

/// Live calibrated host camera parameters broadcast to clients.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CameraCalibrationState {
    /// Client UV sampling velocity per unit normalized stick (`[-1, 1]`) along X (sign-preserving).
    pub gain_x_uv_per_s: f32,
    /// Client UV sampling velocity per unit normalized stick (`[-1, 1]`) along Y (sign-preserving).
    pub gain_y_uv_per_s: f32,
    /// Estimated host game internal input-to-photon lag in microseconds.
    pub est_lag_us: u32,
    /// Confidence in `0.0..=1.0`; drops rapidly toward `0.0` in menus/cutscenes.
    pub confidence: f32,
    /// True when the current frame exhibits coherent rigid camera panning (triggers HUD mask updates).
    pub is_panning: bool,
    /// Measured global 3×3 median optical flow displacement in normalized UV for the latest frame.
    pub median_flow_uv: (f32, f32),
    /// Fraction of the 3×3 grid cells consistent with the median flow (`0..=1`).
    pub grid_coherence: f32,
}

impl Default for CameraCalibrationState {
    fn default() -> Self {
        Self {
            gain_x_uv_per_s: 0.0,
            gain_y_uv_per_s: 0.0,
            est_lag_us: 0,
            confidence: 0.0,
            is_panning: false,
            median_flow_uv: (0.0, 0.0),
            grid_coherence: 0.0,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct TimedStick {
    timestamp_ms: u64,
    rx_norm: f32,
    ry_norm: f32,
}

#[derive(Copy, Clone, Debug)]
struct TimedFlow {
    timestamp_ms: u64,
    /// Desired client UV sample velocity (`-median_world_flow / dt`).
    sample_vel_x: f32,
    sample_vel_y: f32,
    coherence: f32,
}

/// Streaming rolling-window camera sensitivity & lag estimator.
#[derive(Debug)]
pub struct CameraGainCalibrator {
    cfg: CameraCalibratorConfig,
    inputs: VecDeque<TimedStick>,
    flows: VecDeque<TimedFlow>,
    last_flow_ts_ms: Option<u64>,
    state: CameraCalibrationState,
    mismatch_streak: u8,
}

impl Default for CameraGainCalibrator {
    fn default() -> Self {
        Self::new(CameraCalibratorConfig::default())
    }
}

impl CameraGainCalibrator {
    pub fn new(cfg: CameraCalibratorConfig) -> Self {
        Self {
            cfg,
            inputs: VecDeque::with_capacity(512),
            flows: VecDeque::with_capacity(256),
            last_flow_ts_ms: None,
            state: CameraCalibrationState::default(),
            mismatch_streak: 0,
        }
    }

    pub fn state(&self) -> CameraCalibrationState {
        self.state
    }

    /// Record a host right-stick snapshot `(rx, ry)` applied at `timestamp_ms`.
    pub fn record_input(&mut self, timestamp_ms: u64, rx: i16, ry: i16) {
        let rx_norm = (f32::from(rx) / 32767.0).clamp(-1.0, 1.0);
        let ry_norm = (f32::from(ry) / 32767.0).clamp(-1.0, 1.0);
        self.inputs.push_back(TimedStick {
            timestamp_ms,
            rx_norm,
            ry_norm,
        });
        let cutoff = timestamp_ms.saturating_sub(self.cfg.window_ms + self.cfg.max_search_lag_ms + 250);
        while self.inputs.front().is_some_and(|s| s.timestamp_ms < cutoff) {
            self.inputs.pop_front();
        }
    }

    /// Ingest a 3×3 grid of optical flow displacement vectors `(dx_uv, dy_uv)` measured between
    /// frame `t-1` and frame `t` captured at `timestamp_ms`.
    pub fn record_optical_flow(
        &mut self,
        timestamp_ms: u64,
        grid_flows_uv: &[(f32, f32); 9],
    ) -> CameraCalibrationState {
        let (med_dx, med_dy, coherence) = compute_median_flow_and_coherence(grid_flows_uv);

        let dt_s = self
            .last_flow_ts_ms
            .map(|prev| (timestamp_ms.saturating_sub(prev) as f32 / 1000.0).clamp(0.004, 0.25))
            .unwrap_or(1.0 / 60.0);
        self.last_flow_ts_ms = Some(timestamp_ms);

        // Negate world flow -> client texture sample velocity (`uv_sample = uv_base + sample_vel * dt`).
        let vel_x = -med_dx / dt_s;
        let vel_y = -med_dy / dt_s;
        let flow_speed = (vel_x * vel_x + vel_y * vel_y).sqrt();
        let is_panning = flow_speed >= self.cfg.min_pan_uv_per_s && coherence >= self.cfg.min_coherence;

        self.flows.push_back(TimedFlow {
            timestamp_ms,
            sample_vel_x: vel_x,
            sample_vel_y: vel_y,
            coherence,
        });
        let cutoff = timestamp_ms.saturating_sub(self.cfg.window_ms);
        while self.flows.front().is_some_and(|f| f.timestamp_ms < cutoff) {
            self.flows.pop_front();
        }

        self.state.median_flow_uv = (med_dx, med_dy);
        self.state.grid_coherence = coherence;
        self.state.is_panning = is_panning;

        self.update_regression_and_confidence(timestamp_ms, vel_x, vel_y, flow_speed, coherence);
        self.state
    }

    fn lookup_stick_at(&self, query_ms: u64) -> Option<(f32, f32)> {
        if self.inputs.is_empty() {
            return None;
        }
        // Binary search on monotonically stamped inputs (`partition_point` finds first > query_ms).
        let idx = self.inputs.partition_point(|s| s.timestamp_ms <= query_ms);
        let cand = if idx == 0 {
            self.inputs[0]
        } else if idx >= self.inputs.len() {
            *self.inputs.back()?
        } else {
            let a = self.inputs[idx - 1];
            let b = self.inputs[idx];
            if query_ms - a.timestamp_ms <= b.timestamp_ms - query_ms {
                a
            } else {
                b
            }
        };
        if cand.timestamp_ms.abs_diff(query_ms) > 150 {
            return None;
        }
        Some((cand.rx_norm, cand.ry_norm))
    }

    fn update_regression_and_confidence(
        &mut self,
        now_ms: u64,
        latest_vel_x: f32,
        latest_vel_y: f32,
        latest_speed: f32,
        latest_coherence: f32,
    ) {
        if self.flows.len() < 4 || self.inputs.is_empty() {
            return;
        }

        // 1. Evaluate candidate input-to-photon lag values (0..=max_search_lag_ms in ~17ms steps)
        // to handle games with 1-5 frames of internal render/camera lag.
        let mut best_lag_ms = u64::from(self.state.est_lag_us / 1_000);
        let mut best_score = -1.0f32;
        let mut best_gx = self.state.gain_x_uv_per_s;
        let mut best_gy = self.state.gain_y_uv_per_s;
        let mut best_active_count = 0usize;

        let step_ms = 17u64;
        let mut lag = 0u64;
        while lag <= self.cfg.max_search_lag_ms {
            let mut sum_sx2 = 0.0f32;
            let mut sum_sy2 = 0.0f32;
            let mut sum_sx_vx = 0.0f32;
            let mut sum_sy_vy = 0.0f32;
            let mut sum_vx2 = 0.0f32;
            let mut sum_vy2 = 0.0f32;
            let mut count_x = 0usize;
            let mut count_y = 0usize;

            for f in &self.flows {
                if f.coherence < self.cfg.min_coherence {
                    continue;
                }
                let q_ms = f.timestamp_ms.saturating_sub(lag);
                let Some((sx, sy)) = self.lookup_stick_at(q_ms) else {
                    continue;
                };
                if sx.abs() >= self.cfg.min_stick_norm {
                    sum_sx2 += sx * sx;
                    sum_sx_vx += sx * f.sample_vel_x;
                    sum_vx2 += f.sample_vel_x * f.sample_vel_x;
                    count_x += 1;
                }
                if sy.abs() >= self.cfg.min_stick_norm {
                    sum_sy2 += sy * sy;
                    sum_sy_vy += sy * f.sample_vel_y;
                    sum_vy2 += f.sample_vel_y * f.sample_vel_y;
                    count_y += 1;
                }
            }

            let active = count_x + count_y;
            if active >= 4 {
                let gx = if count_x >= 3 && sum_sx2 > 1e-4 {
                    (sum_sx_vx / sum_sx2).clamp(-3.0, 3.0)
                } else {
                    self.state.gain_x_uv_per_s
                };
                let gy = if count_y >= 3 && sum_sy2 > 1e-4 {
                    (sum_sy_vy / sum_sy2).clamp(-3.0, 3.0)
                } else {
                    self.state.gain_y_uv_per_s
                };
                let corr_x = if sum_sx2 > 1e-4 && sum_vx2 > 1e-5 {
                    (sum_sx_vx.abs()) / (sum_sx2 * sum_vx2).sqrt()
                } else {
                    0.0
                };
                let corr_y = if sum_sy2 > 1e-4 && sum_vy2 > 1e-5 {
                    (sum_sy_vy.abs()) / (sum_sy2 * sum_vy2).sqrt()
                } else {
                    0.0
                };
                let score = if count_x >= 3 && count_y >= 3 {
                    0.5 * (corr_x + corr_y)
                } else if count_x >= 3 {
                    corr_x
                } else {
                    corr_y
                };

                if score > best_score {
                    best_score = score;
                    best_lag_ms = lag;
                    best_gx = gx;
                    best_gy = gy;
                    best_active_count = active;
                }
            }
            lag += step_ms;
        }

        // 2. Per-frame active-frame mismatch detection (menus, pause screens, cutscenes).
        let (recent_sx, recent_sy) = self
            .lookup_stick_at(now_ms.saturating_sub(best_lag_ms))
            .unwrap_or((0.0, 0.0));
        let stick_mag = (recent_sx * recent_sx + recent_sy * recent_sy).sqrt();

        let menu_cursor_stall = stick_mag > 0.18 && latest_speed < self.cfg.min_pan_uv_per_s * 0.4;
        let cutscene_uncommanded_pan =
            stick_mag < 0.04 && latest_speed > self.cfg.min_pan_uv_per_s * 1.4;
        let chaotic_scene = latest_speed > self.cfg.min_pan_uv_per_s && latest_coherence < 0.35;

        if menu_cursor_stall || cutscene_uncommanded_pan || chaotic_scene {
            self.mismatch_streak = self.mismatch_streak.saturating_add(1);
            if self.mismatch_streak >= 3 {
                // Fast exponential unlock so menus and cutscenes never distort on screen.
                self.state.confidence *= 0.55;
                if self.state.confidence < 0.05 {
                    self.state.confidence = 0.0;
                }
            }
            return;
        }

        // Idle player with centered stick and still scene -> hold existing calibration steady.
        if stick_mag < self.cfg.min_stick_norm && latest_speed < self.cfg.min_pan_uv_per_s {
            self.mismatch_streak = 0;
            return;
        }

        // 3. Valid active camera panning -> update gain, lag, and ramp confidence.
        self.mismatch_streak = 0;
        if best_active_count >= self.cfg.min_samples_for_lock && best_score > 0.45 {
            let alpha = if self.state.confidence < 0.2 { 0.45 } else { 0.25 };
            if best_gx.abs() > 0.005 {
                self.state.gain_x_uv_per_s = if self.state.gain_x_uv_per_s == 0.0 {
                    best_gx
                } else {
                    self.state.gain_x_uv_per_s * (1.0 - alpha) + best_gx * alpha
                };
            }
            if best_gy.abs() > 0.005 {
                self.state.gain_y_uv_per_s = if self.state.gain_y_uv_per_s == 0.0 {
                    best_gy
                } else {
                    self.state.gain_y_uv_per_s * (1.0 - alpha) + best_gy * alpha
                };
            }
            self.state.est_lag_us = (best_lag_ms as u32) * 1_000;

            // Check instantaneous polarity agreement on latest active frame before boosting confidence.
            let expected_vx = self.state.gain_x_uv_per_s * recent_sx;
            let expected_vy = self.state.gain_y_uv_per_s * recent_sy;
            let dot = expected_vx * latest_vel_x + expected_vy * latest_vel_y;
            if dot >= 0.0 {
                let target_conf = best_score.clamp(0.0, 1.0);
                self.state.confidence =
                    (self.state.confidence * 0.70 + target_conf * 0.30).clamp(0.0, 1.0);
            } else {
                self.state.confidence *= 0.80;
            }
        }
    }
}

/// Compute robust 3×3 median optical flow `(med_dx, med_dy)` and inlier coherence fraction.
pub fn compute_median_flow_and_coherence(grid_flows_uv: &[(f32, f32); 9]) -> (f32, f32, f32) {
    let mut xs: [f32; 9] = core::array::from_fn(|i| grid_flows_uv[i].0);
    let mut ys: [f32; 9] = core::array::from_fn(|i| grid_flows_uv[i].1);
    xs.sort_by(|a, b| a.total_cmp(b));
    ys.sort_by(|a, b| a.total_cmp(b));
    let med_x = xs[4];
    let med_y = ys[4];
    let mag = (med_x * med_x + med_y * med_y).sqrt();
    let tol = (mag * 0.45).max(0.0018);

    let inliers = grid_flows_uv
        .iter()
        .filter(|&&(fx, fy)| {
            let d2 = (fx - med_x) * (fx - med_x) + (fy - med_y) * (fy - med_y);
            d2 <= tol * tol
        })
        .count();
    (med_x, med_y, inliers as f32 / 9.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrates_gain_lag_and_auto_unlocks_in_menus_and_cutscenes() {
        let mut cal = CameraGainCalibrator::default();
        let true_gain_x = 0.85f32; // UV/s at full deflection
        let true_gain_y = -0.45f32; // test inverted Y polarity cleanly
        let injected_lag_ms = 34u64; // ~2 frames lag @ 60 Hz

        // 1. Feed active panning with 34 ms lag over 1.2s (~72 frames).
        for step in 0..80u64 {
            let t_ms = step * 16;
            let phase = (step as f32) * 0.14;
            let rx_f = (phase.sin() * 0.8).clamp(-1.0, 1.0);
            let ry_f = ((phase * 0.7).cos() * 0.5).clamp(-1.0, 1.0);
            cal.record_input(t_ms, (rx_f * 32767.0) as i16, (ry_f * 32767.0) as i16);

            if t_ms >= injected_lag_ms {
                let t_eff = t_ms - injected_lag_ms;
                let step_eff = (t_eff as f32) / 16.0 * 0.14;
                let s_rx = (step_eff.sin() * 0.8).clamp(-1.0, 1.0);
                let s_ry = ((step_eff * 0.7).cos() * 0.5).clamp(-1.0, 1.0);
                // World flow is negated sample velocity * dt (16 ms).
                let dx = -(true_gain_x * s_rx) * 0.016;
                let dy = -(true_gain_y * s_ry) * 0.016;
                // Put one outlier cell (local animated foreground character) to verify median robustness.
                let mut grid = [(dx, dy); 9];
                grid[4] = (dx * -2.0, 0.0);
                cal.record_optical_flow(t_ms, &grid);
            }
        }

        let st = cal.state();
        assert!(st.confidence > 0.75, "expected locked confidence, got {}", st.confidence);
        assert!(
            (st.gain_x_uv_per_s - true_gain_x).abs() < 0.12,
            "expected gain_x ~ {true_gain_x}, got {}",
            st.gain_x_uv_per_s
        );
        assert!(
            (st.gain_y_uv_per_s - true_gain_y).abs() < 0.12,
            "expected gain_y ~ {true_gain_y}, got {}",
            st.gain_y_uv_per_s
        );
        assert_eq!(st.est_lag_us, 34_000);

        // 2. Idle period: stick centered & scene static -> keep calibrated lock warm.
        for step in 80..100u64 {
            let t_ms = step * 16;
            cal.record_input(t_ms, 0, 0);
            cal.record_optical_flow(t_ms, &[(0.0, 0.0); 9]);
        }
        assert!(cal.state().confidence > 0.70, "idle shouldn't wipe calibration");

        // 3. Open static menu: player moves cursor with right stick, scene flow is zero -> unlock!
        for step in 100..120u64 {
            let t_ms = step * 16;
            cal.record_input(t_ms, 22_000, -14_000);
            cal.record_optical_flow(t_ms, &[(0.0, 0.0); 9]);
        }
        assert!(
            cal.state().confidence < 0.1,
            "expected menu unlock confidence ~ 0, got {}",
            cal.state().confidence
        );

        // 4. Cutscene: camera pans without stick input -> stay unlocked!
        for step in 120..140u64 {
            let t_ms = step * 16;
            cal.record_input(t_ms, 0, 0);
            cal.record_optical_flow(t_ms, &[(-0.012, 0.002); 9]);
        }
        assert!(
            cal.state().confidence < 0.1,
            "expected cutscene to remain unlocked, got {}",
            cal.state().confidence
        );
    }
}
