//! ITU-T H.265 / HEVC Annex-B parameter set (VPS, SPS, PPS) generator for
//! VAAPI packed headers (`VAEncPackedHeaderSequence` / `VAEncPackedHeaderPicture`).

use crate::encode::refs::SPS_MAX_DEC_PIC_BUFFERING_MINUS1;

/// Parameters used to synthesize matching HEVC VPS, SPS, and PPS NAL units.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HevcHeaderParams {
    pub coded_width: u16,
    pub coded_height: u16,
    pub display_width: u16,
    pub display_height: u16,
    /// `8` for `NV12` (`Main`) or `10` for `P010` (`Main 10`).
    pub bit_depth: u8,
    /// `1` = Main, `2` = Main 10.
    pub profile_idc: u8,
    /// `30 * level` (e.g. `120` for Level 4.0, `153` for Level 5.1).
    pub level_idc: u8,
    pub fps: u16,
    pub pic_init_qp: u8,
    /// HDR10 signalling (BT.2020 + PQ VUI, mastering/CLL SEI); `None` = SDR BT.709.
    pub hdr: Option<HdrMetadata>,
}

/// HDR10 static metadata carried in SEI on every IDR.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HdrMetadata {
    /// Mastering display peak luminance (cd/m²).
    pub max_mastering_nits: u32,
    /// Mastering display black level (units of 0.0001 cd/m²).
    pub min_mastering_ten_thousandths: u32,
    /// MaxCLL (cd/m²).
    pub max_cll: u16,
    /// MaxFALL (cd/m²).
    pub max_fall: u16,
}

impl HdrMetadata {
    /// Metadata for an output targeting `peak_nits` (phone OLED class by default).
    pub fn for_peak(peak_nits: u32) -> Self {
        let peak = peak_nits.clamp(100, 10_000);
        Self {
            max_mastering_nits: peak,
            min_mastering_ten_thousandths: 50,
            max_cll: peak as u16,
            max_fall: (peak / 2).max(1) as u16,
        }
    }
}

/// Build an Annex-B prefix SEI (NAL type `39`) with `mastering_display_colour_volume`
/// (Display P3 primaries, D65) and `content_light_level_info`.
pub fn pack_hdr_sei(meta: &HdrMetadata) -> Vec<u8> {
    let mut w = BitWriter::new();
    // mastering_display_colour_volume: primaries in G, B, R order, 0.00002 units.
    w.write_bits(137, 8);
    w.write_bits(24, 8);
    for (x, y) in [(13_250u32, 34_500u32), (7_500, 3_000), (34_000, 16_000)] {
        w.write_bits(x, 16);
        w.write_bits(y, 16);
    }
    w.write_bits(15_635, 16); // white point x (D65)
    w.write_bits(16_450, 16); // white point y
    w.write_bits(meta.max_mastering_nits.saturating_mul(10_000), 32);
    w.write_bits(meta.min_mastering_ten_thousandths, 32);
    // content_light_level_info.
    w.write_bits(144, 8);
    w.write_bits(4, 8);
    w.write_bits(u32::from(meta.max_cll), 16);
    w.write_bits(u32::from(meta.max_fall), 16);
    let rbsp = w.write_rbsp_trailing_bits();
    wrap_annex_b_nal(39, &rbsp)
}

/// Insert `sei` before the first VCL NAL (types 0..=31) of an Annex-B access unit.
pub fn insert_before_first_vcl(bitstream: &[u8], sei: &[u8]) -> Vec<u8> {
    let mut i = 0;
    while i + 3 < bitstream.len() {
        let three = bitstream[i] == 0 && bitstream[i + 1] == 0 && bitstream[i + 2] == 1;
        let four = i + 4 < bitstream.len()
            && bitstream[i] == 0
            && bitstream[i + 1] == 0
            && bitstream[i + 2] == 0
            && bitstream[i + 3] == 1;
        if three || four {
            let hdr = i + if four { 4 } else { 3 };
            if hdr < bitstream.len() && (bitstream[hdr] >> 1) & 0x3F <= 31 {
                let mut out = Vec::with_capacity(bitstream.len() + sei.len());
                out.extend_from_slice(&bitstream[..i]);
                out.extend_from_slice(sei);
                out.extend_from_slice(&bitstream[i..]);
                return out;
            }
            i = hdr;
        } else {
            i += 1;
        }
    }
    let mut out = sei.to_vec();
    out.extend_from_slice(bitstream);
    out
}

impl HevcHeaderParams {
    pub fn choose_level_idc(width: u16, height: u16, fps: u16) -> u8 {
        let luma_samples = u64::from(width) * u64::from(height);
        let luma_rate = luma_samples * u64::from(fps.max(1));
        if luma_samples <= 2_228_224 && luma_rate <= 66_846_720 {
            120 // Level 4.0
        } else if luma_samples <= 8_912_896 && luma_rate <= 267_386_880 {
            150 // Level 5.0
        } else {
            153 // Level 5.1
        }
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bit_pos: u8, // 0..8 bits filled in `cur` from MSB to LSB
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
            cur: 0,
            bit_pos: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        if (bit & 1) != 0 {
            self.cur |= 1 << (7 - self.bit_pos);
        }
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bit_pos = 0;
        }
    }

    fn write_bits(&mut self, val: u32, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((val >> shift) & 1) as u8);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code_num = val + 1;
        let bits = 32 - code_num.leading_zeros();
        let leading_zeros = (bits - 1) as u8;
        self.write_bits(0, leading_zeros);
        self.write_bits(code_num, bits as u8);
    }

    fn write_se(&mut self, val: i32) {
        let mapped = if val <= 0 {
            ((-val) * 2) as u32
        } else {
            (val * 2 - 1) as u32
        };
        self.write_ue(mapped);
    }

    fn write_rbsp_trailing_bits(mut self) -> Vec<u8> {
        self.write_bit(1);
        while self.bit_pos != 0 {
            self.write_bit(0);
        }
        self.bytes
    }
}

fn write_profile_tier_level(w: &mut BitWriter, profile_idc: u8, level_idc: u8) {
    w.write_bits(0, 2); // general_profile_space
    w.write_bit(0); // general_tier_flag (Main)
    w.write_bits(u32::from(profile_idc), 5);

    // general_profile_compatibility_flag[0..32]
    let compat_mask: u32 = 1u32 << (31 - profile_idc.min(31));
    w.write_bits(compat_mask, 32);

    w.write_bit(1); // general_progressive_source_flag
    w.write_bit(0); // general_interlaced_source_flag
    w.write_bit(1); // general_non_packed_constraint_flag
    w.write_bit(1); // general_frame_only_constraint_flag

    // 44 reserved zero constraint bits
    w.write_bits(0, 32);
    w.write_bits(0, 12);

    w.write_bits(u32::from(level_idc), 8);
}

fn wrap_annex_b_nal(nal_unit_type: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + rbsp.len() + 8);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    // HEVC 2-byte NAL header: forbidden_zero_bit=0 | nal_unit_type(6) | nuh_layer_id=0(6) | nuh_temporal_id_plus1=1(3)
    out.push((nal_unit_type & 0x3F) << 1);
    out.push(0x01);

    let mut zero_run = 0u8;
    for &b in rbsp {
        if zero_run >= 2 && b <= 0x03 {
            out.push(0x03);
            zero_run = 0;
        }
        out.push(b);
        if b == 0x00 {
            zero_run = zero_run.saturating_add(1);
        } else {
            zero_run = 0;
        }
    }
    out
}

/// Build an Annex-B HEVC Video Parameter Set (VPS, NAL unit type `32`).
pub fn pack_vps(params: &HevcHeaderParams) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(0, 4); // vps_video_parameter_set_id
    w.write_bit(1); // vps_base_layer_internal_flag
    w.write_bit(1); // vps_base_layer_available_flag
    w.write_bits(0, 6); // vps_max_layers_minus1
    w.write_bits(0, 3); // vps_max_sub_layers_minus1
    w.write_bit(1); // vps_temporal_id_nesting_flag
    w.write_bits(0xFFFF, 16); // vps_reserved_0xffff_16bits

    write_profile_tier_level(&mut w, params.profile_idc, params.level_idc);

    w.write_bit(0); // vps_sub_layer_ordering_info_present_flag
    // DPB holds prev + confirmed anchor + pending anchor candidates (see `encode::refs`).
    w.write_ue(SPS_MAX_DEC_PIC_BUFFERING_MINUS1); // vps_max_dec_pic_buffering_minus1[0]
    w.write_ue(0); // vps_max_num_reorder_pics[0]
    w.write_ue(0); // vps_max_latency_increase_plus1[0]
    w.write_bits(0, 6); // vps_max_layer_id
    w.write_ue(0); // vps_num_layer_sets_minus1
    w.write_bit(0); // vps_timing_info_present_flag
    w.write_bit(0); // vps_extension_flag

    let rbsp = w.write_rbsp_trailing_bits();
    wrap_annex_b_nal(32, &rbsp)
}

/// Build an Annex-B HEVC Sequence Parameter Set (SPS, NAL unit type `33`).
pub fn pack_sps(params: &HevcHeaderParams) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(0, 4); // sps_video_parameter_set_id
    w.write_bits(0, 3); // sps_max_sub_layers_minus1
    w.write_bit(1); // sps_temporal_id_nesting_flag

    write_profile_tier_level(&mut w, params.profile_idc, params.level_idc);

    w.write_ue(0); // sps_seq_parameter_set_id
    w.write_ue(1); // chroma_format_idc (4:2:0)
    w.write_ue(u32::from(params.coded_width));
    w.write_ue(u32::from(params.coded_height));

    let needs_crop =
        params.coded_width > params.display_width || params.coded_height > params.display_height;
    w.write_bit(u8::from(needs_crop)); // conformance_window_flag
    if needs_crop {
        let right = (params.coded_width.saturating_sub(params.display_width)) / 2;
        let bottom = (params.coded_height.saturating_sub(params.display_height)) / 2;
        w.write_ue(0); // conf_win_left_offset
        w.write_ue(u32::from(right));
        w.write_ue(0); // conf_win_top_offset
        w.write_ue(u32::from(bottom));
    }

    let bit_depth_minus8 = u32::from(params.bit_depth.saturating_sub(8));
    w.write_ue(bit_depth_minus8);
    w.write_ue(bit_depth_minus8);
    w.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4 (MaxPicOrderCntLsb = 256)

    w.write_bit(0); // sps_sub_layer_ordering_info_present_flag
    w.write_ue(SPS_MAX_DEC_PIC_BUFFERING_MINUS1); // sps_max_dec_pic_buffering_minus1[0]
    w.write_ue(0); // sps_max_num_reorder_pics[0]
    w.write_ue(0); // sps_max_latency_increase_plus1[0]

    // Matches RX 6750 XT VCN 3.0 block capabilities: MinCb=8, Ctb=64, MinTb=4, MaxTb=32.
    w.write_ue(0); // log2_min_luma_coding_block_size_minus3
    w.write_ue(3); // log2_diff_max_min_luma_coding_block_size
    w.write_ue(0); // log2_min_luma_transform_block_size_minus2
    w.write_ue(3); // log2_diff_max_min_luma_transform_block_size
    w.write_ue(2); // max_transform_hierarchy_depth_inter
    w.write_ue(2); // max_transform_hierarchy_depth_intra

    w.write_bit(0); // scaling_list_enabled_flag
    w.write_bit(0); // amp_enabled_flag
    w.write_bit(0); // sample_adaptive_offset_enabled_flag
    w.write_bit(0); // pcm_enabled_flag

    // Inline short-term RPS in slice headers (matches Mesa radeonsi VCN 3.0 output).
    w.write_ue(0); // num_short_term_ref_pic_sets

    w.write_bit(0); // long_term_ref_pics_present_flag
    w.write_bit(0); // sps_temporal_mvp_enabled_flag
    w.write_bit(1); // strong_intra_smoothing_enabled_flag

    // VUI parameters: BT.709 colorimetry + constant FPS timing + low-delay bitstream restrictions.
    w.write_bit(1); // vui_parameters_present_flag
    w.write_bit(0); // aspect_ratio_info_present_flag
    w.write_bit(0); // overscan_info_present_flag
    w.write_bit(1); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format = unspecified
    w.write_bit(0); // video_full_range_flag = limited (matches VAAPI VPP default)
    w.write_bit(1); // colour_description_present_flag
    if params.hdr.is_some() {
        w.write_bits(9, 8); // colour_primaries = BT.2020
        w.write_bits(16, 8); // transfer_characteristics = SMPTE ST 2084 (PQ)
        w.write_bits(9, 8); // matrix_coeffs = BT.2020 non-constant luminance
    } else {
        w.write_bits(1, 8); // colour_primaries = BT.709
        w.write_bits(1, 8); // transfer_characteristics = BT.709
        w.write_bits(1, 8); // matrix_coeffs = BT.709
    }
    w.write_bit(0); // chroma_loc_info_present_flag
    w.write_bit(0); // neutral_chroma_indication_flag
    w.write_bit(0); // field_seq_flag
    w.write_bit(0); // frame_field_info_present_flag
    w.write_bit(0); // default_display_window_flag
    w.write_bit(1); // vui_timing_info_present_flag
    w.write_bits(1, 32); // vui_num_units_in_tick
    w.write_bits(u32::from(params.fps.max(1)), 32); // vui_time_scale
    w.write_bit(0); // vui_poc_proportional_to_timing_flag
    w.write_bit(0); // vui_hrd_parameters_present_flag
    w.write_bit(1); // bitstream_restriction_flag
    w.write_bit(0); // tiles_fixed_structure_flag
    w.write_bit(1); // motion_vectors_over_pic_boundaries_flag
    w.write_bit(1); // restricted_ref_pic_lists_flag
    w.write_ue(0); // min_spatial_segmentation_idc
    w.write_ue(0); // max_bytes_per_pic_denom
    w.write_ue(0); // max_bits_per_min_cu_denom
    w.write_ue(15); // log2_max_mv_length_horizontal
    w.write_ue(15); // log2_max_mv_length_vertical

    w.write_bit(0); // sps_extension_present_flag

    let rbsp = w.write_rbsp_trailing_bits();
    wrap_annex_b_nal(33, &rbsp)
}

/// Build an Annex-B HEVC Picture Parameter Set (PPS, NAL unit type `34`).
pub fn pack_pps(params: &HevcHeaderParams) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_ue(0); // pps_pic_parameter_set_id
    w.write_ue(0); // pps_seq_parameter_set_id
    w.write_bit(0); // dependent_slice_segments_enabled_flag
    w.write_bit(0); // output_flag_present_flag
    w.write_bits(0, 3); // num_extra_slice_header_bits
    w.write_bit(0); // sign_data_hiding_enabled_flag
    w.write_bit(0); // cabac_init_present_flag
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1
    w.write_se(i32::from(params.pic_init_qp) - 26); // init_qp_minus26
    w.write_bit(0); // constrained_intra_pred_flag
    w.write_bit(0); // transform_skip_enabled_flag
    w.write_bit(1); // cu_qp_delta_enabled_flag (required for VAAPI ROI QP deltas)
    w.write_ue(0); // diff_cu_qp_delta_depth
    w.write_se(0); // pps_cb_qp_offset
    w.write_se(0); // pps_cr_qp_offset
    w.write_bit(0); // pps_slice_chroma_qp_offsets_present_flag
    w.write_bit(0); // weighted_pred_flag
    w.write_bit(0); // weighted_bipred_flag
    w.write_bit(0); // transquant_bypass_enabled_flag
    w.write_bit(0); // tiles_enabled_flag
    w.write_bit(0); // entropy_coding_sync_enabled_flag
    w.write_bit(1); // pps_loop_filter_across_slices_enabled_flag
    w.write_bit(0); // deblocking_filter_control_present_flag
    w.write_bit(0); // pps_scaling_list_data_present_flag
    w.write_bit(0); // lists_modification_present_flag
    w.write_ue(0); // log2_parallel_merge_level_minus2
    w.write_bit(0); // slice_segment_header_extension_present_flag
    w.write_bit(0); // pps_extension_present_flag

    let rbsp = w.write_rbsp_trailing_bits();
    wrap_annex_b_nal(34, &rbsp)
}

/// Build an Annex-B HEVC slice segment header (`IDR_W_RADL` = `19` or `TRAIL_R` = `1`)
/// matching the SPS/PPS generated by [`pack_sps`] and [`pack_pps`].
pub fn pack_slice_header(is_idr: bool, pic_order_cnt_lsb: u8) -> Vec<u8> {
    pack_slice_header_with_qp(is_idr, pic_order_cnt_lsb, 0)
}

/// Build an Annex-B HEVC slice segment header with an explicit `slice_qp_delta`
/// (`FrameQP = pic_init_qp + slice_qp_delta`), matching [`pack_sps`] and [`pack_pps`].
///
/// P-frames reference only the previous picture (`delta_poc = -1`).
pub fn pack_slice_header_with_qp(
    is_idr: bool,
    pic_order_cnt_lsb: u8,
    slice_qp_delta: i32,
) -> Vec<u8> {
    let rps: &[(i32, bool)] = if is_idr { &[] } else { &[(-1, true)] };
    pack_slice_header_rps(is_idr, pic_order_cnt_lsb, rps, slice_qp_delta)
}

/// Build an Annex-B HEVC slice segment header carrying an explicit inline
/// short-term reference picture set.
///
/// `rps` lists `(delta_poc, used_by_curr_pic)` for every picture the decoder must
/// keep, with strictly negative, strictly decreasing `delta_poc` values (closest
/// first). Pictures not listed are dropped from the decoder DPB, so retained
/// anchors must be repeated in every frame's RPS. Exactly one entry should be
/// `used` (it becomes `RefPicList0[0]` because `num_ref_idx_l0_active = 1`).
pub fn pack_slice_header_rps(
    is_idr: bool,
    pic_order_cnt_lsb: u8,
    rps: &[(i32, bool)],
    slice_qp_delta: i32,
) -> Vec<u8> {
    let nal_unit_type = if is_idr { 19 } else { 1 };
    let mut w = BitWriter::new();
    w.write_bit(1); // first_slice_segment_in_pic_flag
    if is_idr {
        w.write_bit(0); // no_output_of_prior_pics_flag
    }
    w.write_ue(0); // slice_pic_parameter_set_id
    w.write_ue(if is_idr { 2 } else { 1 }); // slice_type: 2=I, 1=P
    if !is_idr {
        w.write_bits(u32::from(pic_order_cnt_lsb), 8); // slice_pic_order_cnt_lsb
        w.write_bit(0); // short_term_ref_pic_set_sps_flag (inline RPS)
        // st_ref_pic_set(num_short_term_ref_pic_sets = 0): no inter_ref_pic_set_prediction_flag.
        w.write_ue(rps.len() as u32); // num_negative_pics
        w.write_ue(0); // num_positive_pics
        let mut prev_delta = 0i32;
        for &(delta, used) in rps {
            debug_assert!(delta < prev_delta, "RPS deltas must be negative and decreasing");
            w.write_ue((prev_delta - delta - 1) as u32); // delta_poc_s0_minus1[i]
            w.write_bit(u8::from(used)); // used_by_curr_pic_s0_flag[i]
            prev_delta = delta;
        }
        w.write_bit(0); // num_ref_idx_active_override_flag (PPS default: 1 active ref)
        w.write_ue(0); // five_minus_max_num_merge_cand -> max_num_merge_cand = 5
    }
    w.write_se(slice_qp_delta.clamp(-26, 25)); // slice_qp_delta
    w.write_bit(1); // slice_loop_filter_across_slices_enabled_flag

    let rbsp = w.write_rbsp_trailing_bits();
    wrap_annex_b_nal(nal_unit_type, &rbsp)
}

/// Scan an Annex-B byte stream and return every NAL unit's 6-bit `nal_unit_type`.
pub fn scan_annex_b_nal_types(bitstream: &[u8]) -> Vec<u8> {
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 < bitstream.len() {
        if bitstream[i] == 0x00 && bitstream[i + 1] == 0x00 {
            if bitstream[i + 2] == 0x01 && i + 3 < bitstream.len() {
                nals.push((bitstream[i + 3] >> 1) & 0x3F);
                i += 4;
                continue;
            } else if i + 4 < bitstream.len()
                && bitstream[i + 2] == 0x00
                && bitstream[i + 3] == 0x01
            {
                nals.push((bitstream[i + 4] >> 1) & 0x3F);
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_hevc_headers_produce_valid_annex_b_nals_and_emulation_prevention() {
        let params = HevcHeaderParams {
            hdr: None,
            coded_width: 1920,
            coded_height: 1088,
            display_width: 1920,
            display_height: 1080,
            bit_depth: 8,
            profile_idc: 1,
            level_idc: HevcHeaderParams::choose_level_idc(1920, 1080, 60),
            fps: 60,
            pic_init_qp: 26,
        };

        let mut stream = Vec::new();
        stream.extend_from_slice(&pack_vps(&params));
        stream.extend_from_slice(&pack_sps(&params));
        stream.extend_from_slice(&pack_pps(&params));
        stream.extend_from_slice(&pack_slice_header(true, 0));

        assert_eq!(scan_annex_b_nal_types(&stream), vec![32, 33, 34, 19]);
        assert_eq!(scan_annex_b_nal_types(&pack_slice_header(false, 1)), vec![1]);
        // The legacy prev-only header is exactly the single-entry explicit RPS.
        assert_eq!(
            pack_slice_header_with_qp(false, 7, -3),
            pack_slice_header_rps(false, 7, &[(-1, true)], -3)
        );
        assert_eq!(
            scan_annex_b_nal_types(&pack_slice_header_rps(false, 9, &[(-1, false), (-6, true), (-14, false)], 2)),
            vec![1]
        );

        // Ensure emulation prevention prevents stray start codes inside RBSP payloads.
        let escaped = wrap_annex_b_nal(33, &[0x00, 0x00, 0x00, 0x00, 0x01, 0xAA]);
        assert_eq!(
            escaped,
            vec![0x00, 0x00, 0x00, 0x01, 33 << 1, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x01, 0xAA]
        );
    }
}
