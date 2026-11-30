//! Compact binary tile HUD mask codec (`DatagramType::DownlinkHudMask`) and
//! pure-Rust morphological dilation helpers for client-side fragment isolation.

use crate::ProtocolError;

/// Default host HUD detection tile grid width (~10px tiles at 720p).
pub const HUD_MASK_DEFAULT_GRID_W: u8 = 128;
/// Default host HUD detection tile grid height (~10px tiles at 720p).
pub const HUD_MASK_DEFAULT_GRID_H: u8 = 72;
/// Maximum tiles supported per mask grid (`128 * 72 = 9216`).
pub const MAX_HUD_MASK_TILES: usize = 128 * 72;
/// Maximum compressed/bitpacked payload bytes after [`crate::wire::DownlinkHudMaskHeader`].
pub const MAX_HUD_MASK_PAYLOAD: usize = 1188;

/// Apply 1-tile Chebyshev dilation to a binary `grid_w x grid_h` tile mask.
pub fn dilate_binary_mask(
    grid_w: usize,
    grid_h: usize,
    src: &[bool],
    radius: usize,
) -> Vec<bool> {
    if grid_w == 0 || grid_h == 0 || src.len() != grid_w * grid_h {
        return Vec::new();
    }
    if radius == 0 {
        return src.to_vec();
    }
    let mut out = vec![false; src.len()];
    let r = radius as isize;
    for y in 0..grid_h {
        for x in 0..grid_w {
            if !src[y * grid_w + x] {
                continue;
            }
            let y0 = (y as isize - r).max(0) as usize;
            let y1 = (y as isize + r).min(grid_h as isize - 1) as usize;
            let x0 = (x as isize - r).max(0) as usize;
            let x1 = (x as isize + r).min(grid_w as isize - 1) as usize;
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    out[ny * grid_w + nx] = true;
                }
            }
        }
    }
    out
}

/// Encode a `grid_w x grid_h` boolean tile mask into a compact single-datagram payload.
///
/// Uses bit-run RLE (`(bit << 7) | run_len`, `1..=127` tiles/byte) and falls back cleanly
/// to raw bit-packing if an adversarial noisy grid exceeds [`MAX_HUD_MASK_PAYLOAD`].
/// Returns `(payload, use_raw_bitpack, active_tiles_count)`.
pub fn encode_hud_mask(
    grid_w: u8,
    grid_h: u8,
    tiles: &[bool],
) -> Result<(Vec<u8>, bool, u16), ProtocolError> {
    let total = usize::from(grid_w) * usize::from(grid_h);
    if total == 0 || total > MAX_HUD_MASK_TILES || tiles.len() != total {
        return Err(ProtocolError::InvalidControlFrame("invalid HUD mask dimensions"));
    }

    let mut active_count: u16 = 0;
    for &b in tiles {
        if b {
            active_count = active_count.saturating_add(1);
        }
    }

    let mut rle = Vec::with_capacity(128);
    let mut i = 0;
    while i < tiles.len() {
        let val = tiles[i];
        let mut run = 1usize;
        while i + run < tiles.len() && tiles[i + run] == val && run < 127 {
            run += 1;
        }
        let tag = if val { 0x80u8 } else { 0x00u8 } | (run as u8);
        rle.push(tag);
        i += run;
    }

    if rle.len() <= MAX_HUD_MASK_PAYLOAD {
        return Ok((rle, false, active_count));
    }

    // Raw bit-pack fallback (`128 * 72 / 8 = 1152 <= 1188`) always fits in 1 MTU datagram.
    let byte_len = total.div_ceil(8);
    if byte_len > MAX_HUD_MASK_PAYLOAD {
        return Err(ProtocolError::InvalidControlFrame("HUD mask exceeds MTU limit"));
    }
    let mut raw = vec![0u8; byte_len];
    for (idx, &b) in tiles.iter().enumerate() {
        if b {
            raw[idx / 8] |= 1u8 << (idx % 8);
        }
    }
    Ok((raw, true, active_count))
}

/// Decode a HUD mask datagram payload into `grid_w * grid_h` `u8` texels
/// (`0` = dynamic scene pixel, `255` = pinned static HUD/subtitle pixel).
pub fn decode_hud_mask(
    grid_w: u8,
    grid_h: u8,
    raw_bitpack: bool,
    payload: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    let total = usize::from(grid_w) * usize::from(grid_h);
    if total == 0 || total > MAX_HUD_MASK_TILES {
        return Err(ProtocolError::InvalidControlFrame("invalid HUD mask dimensions"));
    }

    if raw_bitpack {
        let expected_bytes = total.div_ceil(8);
        if payload.len() != expected_bytes {
            return Err(ProtocolError::InvalidPacketLength {
                expected: expected_bytes,
                actual: payload.len(),
            });
        }
        let mut out = vec![0u8; total];
        for (idx, slot) in out.iter_mut().enumerate() {
            if ((payload[idx / 8] >> (idx % 8)) & 1) != 0 {
                *slot = 255;
            }
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(total);
    for &byte in payload {
        let val = if (byte & 0x80) != 0 { 255u8 } else { 0u8 };
        let run = usize::from(byte & 0x7F);
        if run == 0 || out.len() + run > total {
            return Err(ProtocolError::InvalidControlFrame("corrupt RLE HUD mask run"));
        }
        out.resize(out.len() + run, val);
    }
    if out.len() != total {
        return Err(ProtocolError::InvalidControlFrame("HUD mask RLE length mismatch"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typical_hud_and_subtitle_mask_compresses_far_below_mtu() {
        let w = HUD_MASK_DEFAULT_GRID_W as usize;
        let h = HUD_MASK_DEFAULT_GRID_H as usize;
        let mut grid = vec![false; w * h];

        // Top-left minimap + top-right ammo counter + bottom subtitle box.
        for y in 2..14 {
            for x in 3..22 {
                grid[y * w + x] = true;
            }
            for x in 106..125 {
                grid[y * w + x] = true;
            }
        }
        for y in 61..68 {
            for x in 28..100 {
                grid[y * w + x] = true;
            }
        }

        let dilated = dilate_binary_mask(w, h, &grid, 1);
        let (encoded, raw_flag, active) =
            encode_hud_mask(w as u8, h as u8, &dilated).unwrap();
        assert!(!raw_flag);
        assert!(encoded.len() < 160, "expected tight RLE, got {}B", encoded.len());
        assert!(active > 800);

        let decoded = decode_hud_mask(w as u8, h as u8, raw_flag, &encoded).unwrap();
        assert_eq!(decoded.len(), w * h);
        for (b, tex) in dilated.iter().zip(decoded.iter()) {
            assert_eq!(*tex, if *b { 255 } else { 0 });
        }
    }

    #[test]
    fn noisy_checkerboard_falls_back_cleanly_to_bitpack_within_mtu() {
        let w = HUD_MASK_DEFAULT_GRID_W;
        let h = HUD_MASK_DEFAULT_GRID_H;
        let total = usize::from(w) * usize::from(h);
        let checkerboard: Vec<bool> = (0..total).map(|i| (i ^ (i / usize::from(w))) & 1 == 1).collect();

        let (encoded, raw_flag, _) = encode_hud_mask(w, h, &checkerboard).unwrap();
        assert!(raw_flag);
        assert!(encoded.len() <= MAX_HUD_MASK_PAYLOAD);

        let decoded = decode_hud_mask(w, h, raw_flag, &encoded).unwrap();
        for (b, tex) in checkerboard.iter().zip(decoded.iter()) {
            assert_eq!(*tex, if *b { 255 } else { 0 });
        }
    }
}
