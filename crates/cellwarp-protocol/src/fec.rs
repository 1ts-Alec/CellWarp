//! Pure-Rust systematic `GF(2^8)` Cauchy Reed-Solomon + XOR Forward Error Correction (FEC)
//! and adaptive redundancy scaling for unreliable cellular video slices.

use crate::ProtocolError;

/// Maximum data slices protected per Reed-Solomon stripe (`180 + 64 = 244 <= 255` GF(2^8) shards).
pub const FEC_STRIPE_DATA_CAP: usize = 180;
/// Maximum parity slices allowed per stripe.
pub const FEC_MAX_PARITY_PER_STRIPE: usize = 64;
/// 2-byte little-endian tail-slice length trailer appended to every parity shard.
pub const FEC_PARITY_TRAILER_BYTES: usize = 2;

const GF_POLY: u16 = 0x11D;

const fn build_gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= GF_POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    (exp, log)
}

const GF_TABLES: ([u8; 512], [u8; 256]) = build_gf_tables();

#[inline]
fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        let idx = GF_TABLES.1[a as usize] as usize + GF_TABLES.1[b as usize] as usize;
        GF_TABLES.0[idx]
    }
}

#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    GF_TABLES.0[255 - GF_TABLES.1[a as usize] as usize]
}

#[inline]
fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let log_c = GF_TABLES.1[coeff as usize] as usize;
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        if s != 0 {
            let idx = GF_TABLES.1[s as usize] as usize + log_c;
            *d ^= GF_TABLES.0[idx];
        }
    }
}

#[inline]
fn cauchy_coeff(parity_row: usize, data_col: usize) -> u8 {
    // Disjoint domain: parity rows in `0..FEC_MAX_PARITY_PER_STRIPE`,
    // data cols shifted by `FEC_MAX_PARITY_PER_STRIPE` (`<= 244 < 256`).
    let x = parity_row as u8;
    let y = (FEC_MAX_PARITY_PER_STRIPE + data_col) as u8;
    gf_inv(x ^ y)
}

/// Output of slicing a frame and encoding optional FEC parity shards.
#[derive(Clone, Debug)]
pub struct FecEncodedFrame {
    pub data_slices: Vec<Vec<u8>>,
    pub parity_slices: Vec<Vec<u8>>,
    pub parity_per_stripe: u16,
}

/// Encode raw frame bytes into MTU-safe data slices and `parity_per_stripe`
/// FEC parity slices per 180-slice stripe.
///
/// When `parity_per_stripe > 0`, data slices are capped to `max_payload - 2` so
/// parity shards can carry the 2-byte `last_slice_len` trailer within `max_payload`.
pub fn encode_frame_fec(
    frame_data: &[u8],
    max_payload: usize,
    requested_parity_per_stripe: u16,
) -> Result<FecEncodedFrame, ProtocolError> {
    let chunk_cap = if requested_parity_per_stripe > 0 {
        max_payload.saturating_sub(FEC_PARITY_TRAILER_BYTES)
    } else {
        max_payload
    };
    if chunk_cap == 0 {
        return Err(ProtocolError::SlicePayloadTooLarge { size: 1, max: 0 });
    }

    let mut data_slices = if frame_data.is_empty() {
        vec![Vec::new()]
    } else {
        frame_data
            .chunks(chunk_cap)
            .map(|c| c.to_vec())
            .collect::<Vec<_>>()
    };
    // Keep Vec non-empty for invariant clarity.
    if data_slices.is_empty() {
        data_slices.push(Vec::new());
    }

    let parity_per_stripe = usize::from(requested_parity_per_stripe)
        .min(FEC_MAX_PARITY_PER_STRIPE)
        .min(255 - FEC_STRIPE_DATA_CAP);
    if parity_per_stripe == 0 {
        return Ok(FecEncodedFrame {
            data_slices,
            parity_slices: Vec::new(),
            parity_per_stripe: 0,
        });
    }

    let num_stripes = data_slices.len().div_ceil(FEC_STRIPE_DATA_CAP);
    let mut parity_slices = Vec::with_capacity(num_stripes * parity_per_stripe);

    for stripe_idx in 0..num_stripes {
        let start = stripe_idx * FEC_STRIPE_DATA_CAP;
        let end = (start + FEC_STRIPE_DATA_CAP).min(data_slices.len());
        let stripe = &data_slices[start..end];
        let shard_len = stripe.iter().map(Vec::len).max().unwrap_or(0).max(1);
        let tail_len = stripe.last().map(Vec::len).unwrap_or(0) as u16;

        for p_row in 0..parity_per_stripe {
            let mut buf = vec![0u8; shard_len + FEC_PARITY_TRAILER_BYTES];
            let payload_part = &mut buf[..shard_len];
            if parity_per_stripe == 1 {
                for src in stripe {
                    gf_mul_add_slice(payload_part, src, 1);
                }
            } else {
                for (d_col, src) in stripe.iter().enumerate() {
                    let c = cauchy_coeff(p_row, d_col);
                    gf_mul_add_slice(payload_part, src, c);
                }
            }
            buf[shard_len..].copy_from_slice(&tail_len.to_le_bytes());
            parity_slices.push(buf);
        }
    }

    Ok(FecEncodedFrame {
        data_slices,
        parity_slices,
        parity_per_stripe: parity_per_stripe as u16,
    })
}

/// Solve an `n x n` linear system `A * X = B` over `GF(2^8)` where `A` is invertible.
fn invert_gf_matrix(mat: &mut [u8], n: usize) -> Option<Vec<u8>> {
    let mut inv = vec![0u8; n * n];
    for i in 0..n {
        inv[i * n + i] = 1;
    }

    for col in 0..n {
        let pivot_row = (col..n).find(|&r| mat[r * n + col] != 0)?;
        if pivot_row != col {
            for j in 0..n {
                mat.swap(col * n + j, pivot_row * n + j);
                inv.swap(col * n + j, pivot_row * n + j);
            }
        }
        let diag = mat[col * n + col];
        if diag != 1 {
            let scale = gf_inv(diag);
            for j in 0..n {
                mat[col * n + j] = gf_mul(mat[col * n + j], scale);
                inv[col * n + j] = gf_mul(inv[col * n + j], scale);
            }
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = mat[r * n + col];
            if factor != 0 {
                for j in 0..n {
                    let rhs_m = gf_mul(factor, mat[col * n + j]);
                    let rhs_i = gf_mul(factor, inv[col * n + j]);
                    mat[r * n + j] ^= rhs_m;
                    inv[r * n + j] ^= rhs_i;
                }
            }
        }
    }
    Some(inv)
}

/// Reconstruct a full frame bitstream from partial `data_slices` + `parity_slices`.
///
/// Returns `Ok((frame_bytes, recovered_count))` once every 180-slice stripe has at least
/// `k_stripe` surviving shards; returns `None` if an unrecoverable erasure gap remains.
pub fn decode_frame_fec(
    data_slices: &mut [Option<Vec<u8>>],
    parity_slices: &[Option<Vec<u8>>],
) -> Option<(Vec<u8>, u16)> {
    let k_total = data_slices.len();
    if k_total == 0 {
        return None;
    }

    let num_stripes = k_total.div_ceil(FEC_STRIPE_DATA_CAP);
    if !parity_slices.is_empty() && !parity_slices.len().is_multiple_of(num_stripes) {
        return None;
    }
    let parity_per_stripe = if parity_slices.is_empty() {
        0
    } else {
        parity_slices.len() / num_stripes
    };
    let mut recovered_total = 0u16;

    for stripe_idx in 0..num_stripes {
        let d_start = stripe_idx * FEC_STRIPE_DATA_CAP;
        let d_end = (d_start + FEC_STRIPE_DATA_CAP).min(k_total);
        let stripe_k = d_end - d_start;
        let stripe_data = &mut data_slices[d_start..d_end];

        let missing: Vec<usize> = stripe_data
            .iter()
            .enumerate()
            .filter_map(|(i, s)| if s.is_none() { Some(i) } else { None })
            .collect();

        if missing.is_empty() {
            continue;
        }
        if parity_per_stripe == 0 {
            return None;
        }

        let p_start = stripe_idx * parity_per_stripe;
        let p_end = p_start + parity_per_stripe;
        let avail_parity: Vec<(usize, &[u8])> = parity_slices[p_start..p_end]
            .iter()
            .enumerate()
            .filter_map(|(p_idx, opt)| {
                opt.as_deref()
                    .filter(|b| b.len() >= FEC_PARITY_TRAILER_BYTES)
                    .map(|b| (p_idx, b))
            })
            .collect();

        if avail_parity.len() < missing.len() {
            return None;
        }

        let first_p = avail_parity[0].1;
        let shard_len = first_p.len() - FEC_PARITY_TRAILER_BYTES;
        if avail_parity.iter().any(|(_, b)| b.len() != shard_len + FEC_PARITY_TRAILER_BYTES) {
            return None;
        }
        let tail_len = u16::from_le_bytes([first_p[shard_len], first_p[shard_len + 1]]) as usize;
        if tail_len > shard_len {
            return None;
        }

        let m_need = missing.len();
        if parity_per_stripe == 1 && m_need == 1 {
            let mut rec = avail_parity[0].1[..shard_len].to_vec();
            for (col, slot) in stripe_data.iter().enumerate() {
                if col != missing[0] {
                    if let Some(src) = slot {
                        gf_mul_add_slice(&mut rec, src, 1);
                    }
                }
            }
            if missing[0] + 1 == stripe_k {
                rec.truncate(tail_len);
            }
            stripe_data[missing[0]] = Some(rec);
            recovered_total = recovered_total.saturating_add(1);
            continue;
        }

        // Build m_need x m_need Cauchy submatrix for the selected parity rows & missing cols.
        let chosen_parity = &avail_parity[..m_need];
        let mut sub_mat = vec![0u8; m_need * m_need];
        for (r, &(p_row, _)) in chosen_parity.iter().enumerate() {
            for (c, &d_col) in missing.iter().enumerate() {
                sub_mat[r * m_need + c] = if parity_per_stripe == 1 {
                    1
                } else {
                    cauchy_coeff(p_row, d_col)
                };
            }
        }
        let inv = invert_gf_matrix(&mut sub_mat, m_need)?;

        // Compute residuals: R[r] = parity[p_row] - sum_{surviving d} C[p_row, d] * data[d].
        let mut residuals: Vec<Vec<u8>> = chosen_parity
            .iter()
            .map(|&(p_row, p_bytes)| {
                let mut res = p_bytes[..shard_len].to_vec();
                for (d_col, slot) in stripe_data.iter().enumerate() {
                    if let Some(src) = slot {
                        let coeff = if parity_per_stripe == 1 {
                            1
                        } else {
                            cauchy_coeff(p_row, d_col)
                        };
                        gf_mul_add_slice(&mut res, src, coeff);
                    }
                }
                res
            })
            .collect();

        for (r_idx, &d_col) in missing.iter().enumerate() {
            let mut out = vec![0u8; shard_len];
            for (c_idx, res) in residuals.iter().enumerate() {
                gf_mul_add_slice(&mut out, res, inv[r_idx * m_need + c_idx]);
            }
            if d_col + 1 == stripe_k {
                out.truncate(tail_len);
            }
            stripe_data[d_col] = Some(out);
            recovered_total = recovered_total.saturating_add(1);
        }
        residuals.clear();
    }

    let total_bytes: usize = data_slices
        .iter()
        .map(|s| s.as_ref().map(Vec::len).unwrap_or(0))
        .sum();
    let mut assembled = Vec::with_capacity(total_bytes);
    for slot in data_slices.iter() {
        let slice = slot.as_ref()?;
        assembled.extend_from_slice(slice);
    }
    Some((assembled, recovered_total))
}

/// Compute per-stripe FEC parity slice count from a target overhead `ratio`,
/// capping non-IDR P-frames (`k >= 4`) to `<= 25%` (`k / 4`) while keeping
/// `>= 2` parity slices on IDR frames.
pub fn parity_for_ratio(data_slices: usize, ratio: f32, is_idr: bool) -> u16 {
    if ratio <= 0.0 {
        return 0;
    }
    let k = data_slices.clamp(1, FEC_STRIPE_DATA_CAP);
    let parity = if is_idr {
        ((k as f32) * ratio).ceil().max(2.0) as usize
    } else {
        // Keep P-frame FEC overhead <= 25% for k >= 4 so sub-MTU framing stays under budget.
        let raw = ((k as f32) * ratio).ceil() as usize;
        let cap = (k / 4).max(1);
        raw.clamp(1, cap)
    };
    parity
        .min(FEC_MAX_PARITY_PER_STRIPE)
        .min(255 - FEC_STRIPE_DATA_CAP) as u16
}

/// Adaptive FEC policy scaling `fec_parity_slices` from 0% on clean links
/// smoothly up to `max_ratio` (default 24%) as slice loss rises.
#[derive(Clone, Debug)]
pub struct AdaptiveFecPolicy {
    clean_loss_threshold: f32,
    max_ratio: f32,
    attack_alpha: f32,
    decay_alpha: f32,
    ewma_loss: f32,
}

impl Default for AdaptiveFecPolicy {
    fn default() -> Self {
        Self {
            clean_loss_threshold: 0.001, // 0.1%: keep Wi-Fi at 0% while holding cellular FEC steady
            max_ratio: 0.24,             // up to 24% parity overhead (within <=25% gate budget)
            attack_alpha: 0.45,          // react quickly to loss spikes
            decay_alpha: 0.06,           // decay cautiously after burst fades
            ewma_loss: 0.0,
        }
    }
}

impl AdaptiveFecPolicy {
    /// Update EWMA loss estimate from client-reported slice loss permille (`0..=1000`).
    pub fn observe_loss_permille(&mut self, loss_permille: u16) {
        let sample = (f32::from(loss_permille.min(1000))) / 1000.0;
        let alpha = if sample > self.ewma_loss {
            self.attack_alpha
        } else {
            self.decay_alpha
        };
        self.ewma_loss += alpha * (sample - self.ewma_loss);
        if self.ewma_loss < 0.0005 && loss_permille == 0 {
            self.ewma_loss = 0.0;
        }
    }

    pub fn smoothed_loss_ratio(&self) -> f32 {
        self.ewma_loss
    }

    /// Current FEC overhead ratio (`parity / data`), `0.0` on clean links up to `0.30`.
    pub fn target_overhead_ratio(&self) -> f32 {
        if self.ewma_loss <= self.clean_loss_threshold {
            0.0
        } else {
            // Margin factor 3.0x + 8% enables 2 RS parity slices at 9+2 (22.2%) under >=1.2% loss.
            ((self.ewma_loss * 3.0) + 0.08).clamp(0.08, self.max_ratio)
        }
    }

    /// Compute parity slice count per stripe for a frame with `data_slices` slices.
    pub fn parity_per_stripe(&self, data_slices: usize, is_idr: bool) -> u16 {
        parity_for_ratio(data_slices, self.target_overhead_ratio(), is_idr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i.wrapping_mul(37)) ^ (i >> 3)) as u8)
            .collect()
    }

    #[test]
    fn xor_single_parity_recovers_any_lost_slice_including_trailing_short_slice() {
        let data = sample_payload(6_100);
        let enc = encode_frame_fec(&data, 1140, 1).unwrap();
        assert_eq!(enc.parity_per_stripe, 1);
        assert_eq!(enc.parity_slices.len(), 1);
        let k = enc.data_slices.len();
        assert!(k >= 5);

        for drop_idx in 0..k {
            let mut rx_data: Vec<Option<Vec<u8>>> =
                enc.data_slices.iter().cloned().map(Some).collect();
            rx_data[drop_idx] = None;
            let rx_parity: Vec<Option<Vec<u8>>> =
                enc.parity_slices.iter().cloned().map(Some).collect();

            let (recovered, rec_cnt) = decode_frame_fec(&mut rx_data, &rx_parity).unwrap();
            assert_eq!(rec_cnt, 1);
            assert_eq!(recovered, data, "mismatch dropping slice {drop_idx}");
        }
    }

    #[test]
    fn reed_solomon_cauchy_recovers_multiple_arbitrary_losses_and_large_multi_stripe() {
        // Test 1: Single stripe with 4 parity slices, drop 4 slices (including first + last).
        let data = sample_payload(14_237);
        let enc = encode_frame_fec(&data, 1140, 4).unwrap();
        let k = enc.data_slices.len();
        assert_eq!(enc.parity_slices.len(), 4);

        let mut rx_data: Vec<Option<Vec<u8>>> = enc.data_slices.iter().cloned().map(Some).collect();
        rx_data[0] = None;
        rx_data[3] = None;
        rx_data[k - 2] = None;
        rx_data[k - 1] = None;
        let rx_parity: Vec<Option<Vec<u8>>> = enc.parity_slices.iter().cloned().map(Some).collect();

        let (recovered, rec_cnt) = decode_frame_fec(&mut rx_data, &rx_parity).unwrap();
        assert_eq!(rec_cnt, 4);
        assert_eq!(recovered, data);

        // Drop one too many -> returns None cleanly rather than corrupting data.
        let mut rx_too_many: Vec<Option<Vec<u8>>> =
            enc.data_slices.iter().cloned().map(Some).collect();
        for slot in rx_too_many.iter_mut().take(5) {
            *slot = None;
        }
        assert!(decode_frame_fec(&mut rx_too_many, &rx_parity).is_none());

        // Test 2: Large multi-stripe IDR (> 180 slices) with erasures in both stripes.
        let big = sample_payload(220_513);
        let big_enc = encode_frame_fec(&big, 1140, 3).unwrap();
        assert!(big_enc.data_slices.len() > FEC_STRIPE_DATA_CAP);
        assert_eq!(big_enc.parity_slices.len(), 6);

        let mut rx_big_d: Vec<Option<Vec<u8>>> =
            big_enc.data_slices.iter().cloned().map(Some).collect();
        rx_big_d[1] = None;
        rx_big_d[100] = None;
        rx_big_d[181] = None;
        *rx_big_d.last_mut().unwrap() = None;
        let rx_big_p: Vec<Option<Vec<u8>>> =
            big_enc.parity_slices.iter().cloned().map(Some).collect();

        let (big_rec, big_cnt) = decode_frame_fec(&mut rx_big_d, &rx_big_p).unwrap();
        assert_eq!(big_cnt, 4);
        assert_eq!(big_rec, big);
    }

    #[test]
    fn adaptive_fec_scales_zero_to_thirty_percent() {
        let mut pol = AdaptiveFecPolicy::default();
        assert_eq!(pol.parity_per_stripe(20, false), 0);

        for _ in 0..8 {
            pol.observe_loss_permille(120); // 12% loss
        }
        let ratio = pol.target_overhead_ratio();
        assert!((0.20..=0.30).contains(&ratio), "ratio={ratio}");
        let p = pol.parity_per_stripe(20, false);
        assert!((4..=6).contains(&p), "parity={p}");

        // Clean link decays smoothly back to 0%.
        for _ in 0..80 {
            pol.observe_loss_permille(0);
        }
        assert_eq!(pol.parity_per_stripe(20, false), 0);
    }
}
