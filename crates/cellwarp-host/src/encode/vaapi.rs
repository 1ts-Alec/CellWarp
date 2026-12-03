//! Direct `libva` zero-copy `DMA-BUF` -> VPP (`NV12`/`P010`) -> HEVC encoder
//! with hardware rolling intra-refresh, ROI QP delta maps, and packed VPS/SPS/PPS.

#![allow(clippy::too_many_arguments)]

pub(crate) mod bindings {
    #![allow(
        non_upper_case_globals,
        non_camel_case_types,
        non_snake_case,
        dead_code,
        unused_imports,
        clippy::all
    )]
    include!(concat!(env!("OUT_DIR"), "/va_bindings.rs"));
}

use std::ffi::{c_void, CStr};
use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::ptr;
use std::time::Instant;

use bindings::*;
use cellwarp_protocol::video::{build_roi_map, PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};
use tracing::{debug, info};

use crate::capture::{DmaBufFrame, DmaBufPlane};
use crate::encode::hevc_headers::{
    insert_before_first_vcl, pack_hdr_sei, pack_pps, pack_slice_header_rps, pack_sps, pack_vps,
    HdrMetadata, HevcHeaderParams,
};

/// Compute target compressed frame size (bytes) from target bitrate and frame rate.
fn cqp_target_frame_bytes(bitrate_kbps: u32, fps: u16) -> f64 {
    (f64::from(bitrate_kbps) * 1000.0) / (8.0 * f64::from(fps.max(1)))
}

/// Byte budget for one IDR: ~150 ms of the current link rate (floor 6 KB).
/// A keyframe much bigger than this floods a weak link, the burst causes new
/// losses, and the client asks for yet another keyframe.
fn idr_budget_bytes(bitrate_kbps: u32) -> f64 {
    (f64::from(bitrate_kbps) * 1000.0 / 8.0 * 0.150).max(6_000.0)
}

/// QP offset of IDRs over the P-frame QP, learned from the last IDR's size vs
/// [`idr_budget_bytes`] (x265-style: +6 QP ≈ half the bits).
fn next_idr_qp_extra(extra: f64, idr_bytes: usize, bitrate_kbps: u32) -> f64 {
    learn_qp_extra(extra, idr_bytes, bitrate_kbps, IDR_QP_EXTRA_MIN, IDR_QP_EXTRA_MAX)
}

/// Same for recovery P-frames: they reference an older anchor, so on moving
/// content they can approach IDR size and flood a weak link just the same.
fn next_recovery_qp_extra(extra: f64, bytes: usize, bitrate_kbps: u32) -> f64 {
    learn_qp_extra(extra, bytes, bitrate_kbps, RECOVERY_QP_EXTRA_MIN, RECOVERY_QP_EXTRA_MAX)
}

fn learn_qp_extra(extra: f64, bytes: usize, bitrate_kbps: u32, min: f64, max: f64) -> f64 {
    let err = 6.0 * (bytes as f64 / idr_budget_bytes(bitrate_kbps)).log2();
    // Grow fast; relax slowly so one small frame (static scene) doesn't undo
    // the learning.
    let step = if err > 0.0 { err * 0.8 } else { err * 0.3 };
    (extra + step.clamp(-2.0, 8.0)).clamp(min, max)
}

const IDR_QP_EXTRA_MIN: f64 = 4.0;
const IDR_QP_EXTRA_MAX: f64 = 16.0;
const RECOVERY_QP_EXTRA_MIN: f64 = 0.0;
const RECOVERY_QP_EXTRA_MAX: f64 = 12.0;

/// Seed software CQP estimation near the expected Mesa VCN HEVC QP curve.
fn cqp_initial_qp(coded_width: u16, coded_height: u16, bitrate_kbps: u32, fps: u16) -> f64 {
    let area_scale = (f64::from(coded_width) * f64::from(coded_height)) / (1280.0 * 720.0);
    let target_bytes = cqp_target_frame_bytes(bitrate_kbps, fps);
    (46.0 - 6.0 * (target_bytes / (3200.0 * area_scale.max(0.25))).max(0.1).log2()).clamp(20.0, 50.0)
}
use crate::encode::refs::{RefManager, RefreshRequest, DPB_SURFACES};
use crate::encode::{EncodeError, EncodedFrame, FrameParams, GpuEncoderCapabilities, VideoEncoder};

const PIC_INIT_QP: u8 = 26;
const CODED_BUF_BYTES: u32 = 2 * 1024 * 1024;
const HEVC_CTU_SIZE: u16 = 64;

const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
const DRM_FORMAT_XRGB2101010: u32 = u32::from_le_bytes(*b"XR30");
const DRM_FORMAT_ARGB2101010: u32 = u32::from_le_bytes(*b"AR30");

/// Peak luminance (cd/m²) written into HDR10 mastering / CLL SEI.
static HDR_PEAK_NITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);

/// Set the peak luminance advertised in HDR10 SEI for encoders created afterwards.
pub fn set_hdr_peak_nits(nits: u32) {
    HDR_PEAK_NITS.store(nits.clamp(100, 10_000), std::sync::atomic::Ordering::Relaxed);
}
const DRM_FORMAT_P010: u32 = u32::from_le_bytes(*b"P010");

fn va_check(status: VAStatus, op: &str) -> Result<(), EncodeError> {
    if status == VA_STATUS_SUCCESS as VAStatus {
        Ok(())
    } else {
        let msg = unsafe {
            let p = vaErrorStr(status);
            if p.is_null() {
                "unknown VA error".to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        Err(EncodeError::Device(format!("{op} failed (status={status}): {msg}")))
    }
}

#[inline]
fn align_up(val: u16, align: u16) -> u16 {
    val.saturating_add(align - 1) / align * align
}

fn drm_fourcc_to_va_fourcc(drm_fourcc: u32) -> Result<(u32, u32), EncodeError> {
    match drm_fourcc {
        DRM_FORMAT_XRGB8888 => Ok((VA_FOURCC_BGRX, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_ARGB8888 => Ok((VA_FOURCC_BGRA, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_XBGR8888 => Ok((VA_FOURCC_RGBX, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_ABGR8888 => Ok((VA_FOURCC_RGBA, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_NV12 => Ok((VA_FOURCC_NV12, VA_RT_FORMAT_YUV420)),
        DRM_FORMAT_XRGB2101010 => Ok((VA_FOURCC_X2R10G10B10, VA_RT_FORMAT_RGB32_10)),
        DRM_FORMAT_ARGB2101010 => Ok((VA_FOURCC_A2R10G10B10, VA_RT_FORMAT_RGB32_10)),
        DRM_FORMAT_P010 => Ok((VA_FOURCC_P010, VA_RT_FORMAT_YUV420_10)),
        other => Err(EncodeError::Unsupported(format!(
            "unsupported DRM fourcc 0x{other:08x}"
        ))),
    }
}

fn query_dmabuf_size(plane: &DmaBufPlane, width: u32, height: u32) -> u32 {
    if plane.size > 0 {
        return plane.size;
    }
    let end = unsafe { libc::lseek(plane.fd.as_raw_fd(), 0, libc::SEEK_END) };
    if end > 0 {
        return end as u32;
    }
    plane.offset.saturating_add(plane.stride.max(width * 4) * height)
}

struct VaDisplayHandle {
    _drm_file: File,
    dpy: VADisplay,
}

unsafe impl Send for VaDisplayHandle {}

impl VaDisplayHandle {
    fn open(drm_device: &Path) -> Result<Self, EncodeError> {
        let drm_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(drm_device)
            .map_err(|e| EncodeError::Device(format!("failed opening {}: {e}", drm_device.display())))?;

        let dpy = unsafe { vaGetDisplayDRM(drm_file.as_raw_fd()) };
        if dpy.is_null() {
            return Err(EncodeError::Device("vaGetDisplayDRM returned null".to_string()));
        }

        let mut major = 0;
        let mut minor = 0;
        let st = unsafe { vaInitialize(dpy, &mut major, &mut minor) };
        va_check(st, "vaInitialize")?;
        debug!(major, minor, device = %drm_device.display(), "initialized VAAPI DRM display");

        Ok(Self {
            _drm_file: drm_file,
            dpy,
        })
    }

    fn vendor(&self) -> String {
        unsafe {
            let p = vaQueryVendorString(self.dpy);
            if p.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

impl Drop for VaDisplayHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = vaTerminate(self.dpy);
        }
    }
}

/// Probe hardware VAAPI capabilities on `drm_device`.
pub fn probe_vaapi_capabilities(drm_device: &Path) -> Result<GpuEncoderCapabilities, EncodeError> {
    let va = VaDisplayHandle::open(drm_device)?;
    let vendor = va.vendor();

    let mut supported_codecs = Vec::new();
    let has_enc_slice = |profile: VAProfile| -> bool {
        let mut eps = [0 as VAEntrypoint; 16];
        let mut count = 0i32;
        let st = unsafe {
            vaQueryConfigEntrypoints(va.dpy, profile, eps.as_mut_ptr(), &mut count)
        };
        if st != VA_STATUS_SUCCESS as VAStatus {
            return false;
        }
        eps[..count.max(0) as usize]
            .iter()
            .any(|&ep| ep == VAEntrypoint_VAEntrypointEncSlice || ep == VAEntrypoint_VAEntrypointEncSliceLP)
    };

    if has_enc_slice(VAProfile_VAProfileHEVCMain) {
        supported_codecs.push(VideoCodec::Hevc);
    }
    if has_enc_slice(VAProfile_VAProfileAV1Profile0) {
        supported_codecs.push(VideoCodec::Av1);
    }
    if has_enc_slice(VAProfile_VAProfileH264High) {
        supported_codecs.push(VideoCodec::H264);
    }

    let mut attrs = [
        VAConfigAttrib {
            type_: VAConfigAttribType_VAConfigAttribEncIntraRefresh,
            value: 0,
        },
        VAConfigAttrib {
            type_: VAConfigAttribType_VAConfigAttribEncROI,
            value: 0,
        },
        VAConfigAttrib {
            type_: VAConfigAttribType_VAConfigAttribEncHEVCBlockSizes,
            value: 0,
        },
    ];

    let (supports_rolling_intra_refresh, max_roi_regions, roi_rc_qp_delta, hevc_ctu_size) =
        if supported_codecs.contains(&VideoCodec::Hevc) {
            let st = unsafe {
                vaGetConfigAttributes(
                    va.dpy,
                    VAProfile_VAProfileHEVCMain,
                    VAEntrypoint_VAEntrypointEncSlice,
                    attrs.as_mut_ptr(),
                    attrs.len() as i32,
                )
            };
            if st == VA_STATUS_SUCCESS as VAStatus {
                let rir = attrs[0].value;
                let supports_rir = (rir & VA_ENC_INTRA_REFRESH_ROLLING_ROW) != 0
                    || (rir & VA_ENC_INTRA_REFRESH_ROLLING_COLUMN) != 0;
                let roi_val = attrs[1].value;
                let max_roi = (roi_val & 0xFF) as u8;
                let qp_delta = ((roi_val >> 9) & 1) != 0 || ((roi_val >> 8) & 1) != 0;
                let block_val = attrs[2].value;
                let max_ctb = if block_val != VA_ATTRIB_NOT_SUPPORTED && block_val != 0 {
                    1u16 << ((block_val & 3) + 3)
                } else {
                    HEVC_CTU_SIZE
                };
                (supports_rir, max_roi, qp_delta, max_ctb)
            } else {
                (false, 0, false, HEVC_CTU_SIZE)
            }
        } else {
            (false, 0, false, HEVC_CTU_SIZE)
        };

    Ok(GpuEncoderCapabilities {
        vendor,
        supported_codecs,
        supports_rolling_intra_refresh,
        max_roi_regions,
        roi_rc_qp_delta,
        hevc_ctu_size,
    })
}

fn create_buffer_with_data<T>(
    dpy: VADisplay,
    ctx: VAContextID,
    buf_type: VABufferType,
    data: &mut T,
) -> Result<VABufferID, EncodeError> {
    let mut id: VABufferID = VA_INVALID_ID;
    let st = unsafe {
        vaCreateBuffer(
            dpy,
            ctx,
            buf_type,
            size_of::<T>() as u32,
            1,
            (data as *mut T).cast::<c_void>(),
            &mut id,
        )
    };
    va_check(st, "vaCreateBuffer")?;
    Ok(id)
}

fn create_misc_buffer<T: Copy>(
    dpy: VADisplay,
    ctx: VAContextID,
    misc_type: VAEncMiscParameterType,
    value: T,
) -> Result<VABufferID, EncodeError> {
    let total_size = size_of::<VAEncMiscParameterBuffer>() + size_of::<T>();
    let mut id: VABufferID = VA_INVALID_ID;
    let st = unsafe {
        vaCreateBuffer(
            dpy,
            ctx,
            VABufferType_VAEncMiscParameterBufferType,
            total_size as u32,
            1,
            ptr::null_mut(),
            &mut id,
        )
    };
    va_check(st, "vaCreateBuffer(misc)")?;

    let mut mapped: *mut c_void = ptr::null_mut();
    let st_map = unsafe { vaMapBuffer(dpy, id, &mut mapped) };
    if let Err(e) = va_check(st_map, "vaMapBuffer(misc)") {
        unsafe { vaDestroyBuffer(dpy, id) };
        return Err(e);
    }

    unsafe {
        let header = mapped.cast::<VAEncMiscParameterBuffer>();
        (*header).type_ = misc_type;
        let payload = (*header).data.as_mut_ptr().cast::<T>();
        ptr::write_unaligned(payload, value);
        let st_unmap = vaUnmapBuffer(dpy, id);
        if st_unmap != VA_STATUS_SUCCESS as VAStatus {
            vaDestroyBuffer(dpy, id);
            return va_check(st_unmap, "vaUnmapBuffer(misc)").map(|_| id);
        }
    }

    Ok(id)
}

fn create_packed_header_buffers(
    dpy: VADisplay,
    ctx: VAContextID,
    header_type: VAEncPackedHeaderType,
    bytes: &[u8],
) -> Result<[VABufferID; 2], EncodeError> {
    let mut param = VAEncPackedHeaderParameterBuffer {
        type_: header_type,
        bit_length: (bytes.len() * 8) as u32,
        has_emulation_bytes: 1,
        ..Default::default()
    };
    let param_buf = create_buffer_with_data(
        dpy,
        ctx,
        VABufferType_VAEncPackedHeaderParameterBufferType,
        &mut param,
    )?;

    let mut data_buf: VABufferID = VA_INVALID_ID;
    let st = unsafe {
        vaCreateBuffer(
            dpy,
            ctx,
            VABufferType_VAEncPackedHeaderDataBufferType,
            bytes.len() as u32,
            1,
            bytes.as_ptr().cast_mut().cast::<c_void>(),
            &mut data_buf,
        )
    };
    if let Err(e) = va_check(st, "vaCreateBuffer(packed_header_data)") {
        unsafe { vaDestroyBuffer(dpy, param_buf) };
        return Err(e);
    }
    Ok([param_buf, data_buf])
}

/// Zero-copy VAAPI HEVC hardware encoder (Main / Main10) with VPP scaling/CSC,
/// rolling intra-refresh, and ROI QP delta maps.
pub struct VaapiHevcEncoder {
    va: VaDisplayHandle,
    config: VideoStreamConfig,
    coded_width: u16,
    coded_height: u16,
    ctu_cols: u16,
    ctu_rows: u16,
    header_params: HevcHeaderParams,
    packed_vps: Vec<u8>,
    packed_sps: Vec<u8>,
    packed_pps: Vec<u8>,

    vpp_cfg: VAConfigID,
    vpp_ctx: VAContextID,
    vpp_out_surface: VASurfaceID,

    enc_cfg: VAConfigID,
    enc_ctx: VAContextID,
    recon_surfaces: [VASurfaceID; DPB_SURFACES],
    coded_buf: VABufferID,

    supports_rir: bool,
    supports_roi_qp_delta: bool,
    max_roi_regions: usize,

    frame_idx: u32,
    refs: RefManager,
    rir_step: u16,
    seq_dirty: bool,
    current_qp: f64,
    /// Learned IDR QP offset over `current_qp` (see [`next_idr_qp_extra`]).
    idr_qp_extra: f64,
    /// Learned recovery-frame QP offset over `current_qp`.
    recovery_qp_extra: f64,
}

unsafe impl Send for VaapiHevcEncoder {}

impl VaapiHevcEncoder {
    pub fn new(drm_device: &Path, mut config: VideoStreamConfig) -> Result<Self, EncodeError> {
        if config.codec != VideoCodec::Hevc {
            return Err(EncodeError::Unsupported(
                "VaapiHevcEncoder only handles VideoCodec::Hevc".to_string(),
            ));
        }

        let caps = probe_vaapi_capabilities(drm_device)?;
        if !caps.supported_codecs.contains(&VideoCodec::Hevc) {
            return Err(EncodeError::Unsupported(
                "GPU does not expose HEVC VAAPI encode entrypoint".to_string(),
            ));
        }

        let va = VaDisplayHandle::open(drm_device)?;
        let coded_width = align_up(config.width.max(128), 16);
        let coded_height = align_up(config.height.max(128), 16);
        let ctu_cols = coded_width.div_ceil(HEVC_CTU_SIZE);
        let ctu_rows = coded_height.div_ceil(HEVC_CTU_SIZE);

        let (va_profile, rt_format, vpp_fourcc, bit_depth, profile_idc) =
            match config.pixel_format {
                PixelFormat::Nv12 => (
                    VAProfile_VAProfileHEVCMain,
                    VA_RT_FORMAT_YUV420,
                    VA_FOURCC_NV12,
                    8u8,
                    1u8,
                ),
                PixelFormat::P010 | PixelFormat::Hdr10 => (
                    VAProfile_VAProfileHEVCMain10,
                    VA_RT_FORMAT_YUV420_10,
                    VA_FOURCC_P010,
                    10u8,
                    2u8,
                ),
            };

        let header_params = HevcHeaderParams {
            coded_width,
            coded_height,
            display_width: config.width,
            display_height: config.height,
            bit_depth,
            profile_idc,
            level_idc: HevcHeaderParams::choose_level_idc(coded_width, coded_height, config.fps),
            fps: config.fps.max(1),
            pic_init_qp: PIC_INIT_QP,
            hdr: config.pixel_format.is_hdr().then(|| {
                HdrMetadata::for_peak(HDR_PEAK_NITS.load(std::sync::atomic::Ordering::Relaxed))
            }),
        };
        let packed_vps = pack_vps(&header_params);
        let packed_sps = pack_sps(&header_params);
        let packed_pps = pack_pps(&header_params);

        // 1. Create VPP config, context, and NV12/P010 target surface in VRAM.
        let mut vpp_cfg: VAConfigID = VA_INVALID_ID;
        let st = unsafe {
            vaCreateConfig(
                va.dpy,
                VAProfile_VAProfileNone,
                VAEntrypoint_VAEntrypointVideoProc,
                ptr::null_mut(),
                0,
                &mut vpp_cfg,
            )
        };
        va_check(st, "vaCreateConfig(VPP)")?;

        let mut vpp_out_surface: VASurfaceID = VA_INVALID_SURFACE;
        let mut vpp_surf_attr = VASurfaceAttrib {
            type_: VASurfaceAttribType_VASurfaceAttribPixelFormat,
            flags: VA_SURFACE_ATTRIB_SETTABLE,
            value: VAGenericValue {
                type_: VAGenericValueType_VAGenericValueTypeInteger,
                value: _VAGenericValue__bindgen_ty_1 {
                    i: vpp_fourcc as i32,
                },
            },
        };
        let st = unsafe {
            vaCreateSurfaces(
                va.dpy,
                rt_format,
                u32::from(coded_width),
                u32::from(coded_height),
                &mut vpp_out_surface,
                1,
                &mut vpp_surf_attr,
                1,
            )
        };
        va_check(st, "vaCreateSurfaces(VPP target)")?;

        let mut vpp_ctx: VAContextID = VA_INVALID_ID;
        let st = unsafe {
            vaCreateContext(
                va.dpy,
                vpp_cfg,
                i32::from(coded_width),
                i32::from(coded_height),
                VA_PROGRESSIVE as i32,
                &mut vpp_out_surface,
                1,
                &mut vpp_ctx,
            )
        };
        va_check(st, "vaCreateContext(VPP)")?;

        // 2. Create HEVC encoder config, context, DPB recon surfaces, and coded buffer.
        let mut enc_attrs = [
            VAConfigAttrib {
                type_: VAConfigAttribType_VAConfigAttribRTFormat,
                value: rt_format,
            },
            VAConfigAttrib {
                type_: VAConfigAttribType_VAConfigAttribRateControl,
                value: VA_RC_CQP,
            },
            VAConfigAttrib {
                type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders,
                value: VA_ENC_PACKED_HEADER_SEQUENCE
                    | VA_ENC_PACKED_HEADER_SLICE
                    | VA_ENC_PACKED_HEADER_MISC,
            },
        ];
        let mut enc_cfg: VAConfigID = VA_INVALID_ID;
        let st = unsafe {
            vaCreateConfig(
                va.dpy,
                va_profile,
                VAEntrypoint_VAEntrypointEncSlice,
                enc_attrs.as_mut_ptr(),
                enc_attrs.len() as i32,
                &mut enc_cfg,
            )
        };
        va_check(st, "vaCreateConfig(HEVC)")?;

        let mut recon_surfaces = [VA_INVALID_SURFACE; DPB_SURFACES];
        let st = unsafe {
            vaCreateSurfaces(
                va.dpy,
                rt_format,
                u32::from(coded_width),
                u32::from(coded_height),
                recon_surfaces.as_mut_ptr(),
                recon_surfaces.len() as u32,
                &mut vpp_surf_attr,
                1,
            )
        };
        va_check(st, "vaCreateSurfaces(HEVC recon)")?;

        let mut enc_surfaces = Vec::with_capacity(1 + DPB_SURFACES);
        enc_surfaces.push(vpp_out_surface);
        enc_surfaces.extend_from_slice(&recon_surfaces);
        let mut enc_ctx: VAContextID = VA_INVALID_ID;
        let st = unsafe {
            vaCreateContext(
                va.dpy,
                enc_cfg,
                i32::from(coded_width),
                i32::from(coded_height),
                VA_PROGRESSIVE as i32,
                enc_surfaces.as_mut_ptr(),
                enc_surfaces.len() as i32,
                &mut enc_ctx,
            )
        };
        va_check(st, "vaCreateContext(HEVC)")?;

        let mut coded_buf: VABufferID = VA_INVALID_ID;
        let st = unsafe {
            vaCreateBuffer(
                va.dpy,
                enc_ctx,
                VABufferType_VAEncCodedBufferType,
                CODED_BUF_BYTES,
                1,
                ptr::null_mut(),
                &mut coded_buf,
            )
        };
        va_check(st, "vaCreateBuffer(coded_buf)")?;

        if config.intra_refresh_frames == 0 {
            config.intra_refresh_frames = 45;
        }

        info!(
            vendor = %caps.vendor,
            width = config.width,
            height = config.height,
            coded_width,
            coded_height,
            ctu_rows,
            pixel_format = ?config.pixel_format,
            bitrate_kbps = config.bitrate_kbps,
            rir = caps.supports_rolling_intra_refresh,
            roi_qp_delta = caps.roi_rc_qp_delta,
            "initialized direct libva HEVC cellular encoder"
        );

        Ok(Self {
            va,
            config,
            coded_width,
            coded_height,
            ctu_cols,
            ctu_rows,
            header_params,
            packed_vps,
            packed_sps,
            packed_pps,
            vpp_cfg,
            vpp_ctx,
            vpp_out_surface,
            enc_cfg,
            enc_ctx,
            recon_surfaces,
            coded_buf,
            supports_rir: caps.supports_rolling_intra_refresh,
            supports_roi_qp_delta: caps.roi_rc_qp_delta,
            max_roi_regions: usize::from(caps.max_roi_regions),
            frame_idx: 0,
            refs: RefManager::new(),
            rir_step: 0,
            seq_dirty: false,
            current_qp: cqp_initial_qp(coded_width, coded_height, config.bitrate_kbps, config.fps),
            idr_qp_extra: IDR_QP_EXTRA_MIN,
            recovery_qp_extra: RECOVERY_QP_EXTRA_MIN,
        })
    }

    fn import_dmabuf_surface(&self, frame: &DmaBufFrame) -> Result<VASurfaceID, EncodeError> {
        if frame.planes.is_empty() || frame.planes.len() > 4 {
            return Err(EncodeError::Pipeline(format!(
                "invalid DMA-BUF plane count: {}",
                frame.planes.len()
            )));
        }

        let (va_fourcc, rt_format) = drm_fourcc_to_va_fourcc(frame.drm_fourcc)?;
        let mut desc = VADRMPRIMESurfaceDescriptor {
            fourcc: va_fourcc,
            width: frame.width,
            height: frame.height,
            num_objects: frame.planes.len() as u32,
            num_layers: 1,
            ..Default::default()
        };

        for (i, plane) in frame.planes.iter().enumerate() {
            let size = query_dmabuf_size(plane, frame.width, frame.height);
            desc.objects[i].fd = plane.fd.as_raw_fd();
            desc.objects[i].size = size;
            desc.objects[i].drm_format_modifier = frame.drm_modifier;

            desc.layers[0].object_index[i] = i as u32;
            desc.layers[0].offset[i] = plane.offset;
            desc.layers[0].pitch[i] = plane.stride;
        }
        desc.layers[0].drm_format = frame.drm_fourcc;
        desc.layers[0].num_planes = frame.planes.len() as u32;

        let mut attrs = [
            VASurfaceAttrib {
                type_: VASurfaceAttribType_VASurfaceAttribMemoryType,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VAGenericValue {
                    type_: VAGenericValueType_VAGenericValueTypeInteger,
                    value: _VAGenericValue__bindgen_ty_1 {
                        i: VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32,
                    },
                },
            },
            VASurfaceAttrib {
                type_: VASurfaceAttribType_VASurfaceAttribExternalBufferDescriptor,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VAGenericValue {
                    type_: VAGenericValueType_VAGenericValueTypePointer,
                    value: _VAGenericValue__bindgen_ty_1 {
                        p: (&mut desc as *mut VADRMPRIMESurfaceDescriptor).cast::<c_void>(),
                    },
                },
            },
        ];

        let mut surf: VASurfaceID = VA_INVALID_SURFACE;
        let st = unsafe {
            vaCreateSurfaces(
                self.va.dpy,
                rt_format,
                frame.width,
                frame.height,
                &mut surf,
                1,
                attrs.as_mut_ptr(),
                attrs.len() as u32,
            )
        };
        va_check(st, "vaCreateSurfaces(DRM_PRIME_2 import)")?;
        Ok(surf)
    }

    fn run_vpp_to_target(&self, src_surface: VASurfaceID, src_w: u32, src_h: u32) -> Result<(), EncodeError> {
        let src_rect = VARectangle {
            x: 0,
            y: 0,
            width: src_w as u16,
            height: src_h as u16,
        };
        let dst_rect = VARectangle {
            x: 0,
            y: 0,
            width: self.config.width,
            height: self.config.height,
        };

        let mut vpp_param = VAProcPipelineParameterBuffer {
            surface: src_surface,
            surface_region: &src_rect,
            surface_color_standard: _VAProcColorStandardType_VAProcColorStandardBT709,
            output_region: &dst_rect,
            output_color_standard: _VAProcColorStandardType_VAProcColorStandardBT709,
            filter_flags: VA_FILTER_SCALING_DEFAULT | VA_SRC_BT709,
            ..Default::default()
        };
        if self.header_params.hdr.is_some() {
            // The compositor already rendered BT.2020 + PQ RGB: only the YCbCr
            // matrix changes (BT.2020 non-constant luminance, limited range).
            // Tag the input identically so the driver doesn't apply a
            // transfer/gamut conversion (Mesa does when they differ).
            vpp_param.surface_color_standard = _VAProcColorStandardType_VAProcColorStandardBT2020;
            vpp_param.input_color_properties.colour_primaries = 9;
            vpp_param.input_color_properties.transfer_characteristics = 16;
            vpp_param.output_color_standard = _VAProcColorStandardType_VAProcColorStandardBT2020;
            vpp_param.filter_flags = VA_FILTER_SCALING_DEFAULT;
            vpp_param.output_color_properties.color_range = VA_SOURCE_RANGE_REDUCED as u8;
            vpp_param.output_color_properties.colour_primaries = 9;
            vpp_param.output_color_properties.transfer_characteristics = 16;
            vpp_param.output_color_properties.matrix_coefficients = 9;
        }

        let buf = create_buffer_with_data(
            self.va.dpy,
            self.vpp_ctx,
            VABufferType_VAProcPipelineParameterBufferType,
            &mut vpp_param,
        )?;

        let res = (|| -> Result<(), EncodeError> {
            va_check(
                unsafe { vaBeginPicture(self.va.dpy, self.vpp_ctx, self.vpp_out_surface) },
                "vaBeginPicture(VPP)",
            )?;
            let mut b = buf;
            va_check(
                unsafe { vaRenderPicture(self.va.dpy, self.vpp_ctx, &mut b, 1) },
                "vaRenderPicture(VPP)",
            )?;
            va_check(
                unsafe { vaEndPicture(self.va.dpy, self.vpp_ctx) },
                "vaEndPicture(VPP)",
            )?;
            va_check(
                unsafe { vaSyncSurface(self.va.dpy, self.vpp_out_surface) },
                "vaSyncSurface(VPP)",
            )?;
            Ok(())
        })();

        unsafe { vaDestroyBuffer(self.va.dpy, buf) };
        res
    }

    fn build_sequence_param(&self) -> VAEncSequenceParameterBufferHEVC {
        let mut seq = VAEncSequenceParameterBufferHEVC {
            general_profile_idc: self.header_params.profile_idc,
            general_level_idc: self.header_params.level_idc,
            general_tier_flag: 0,
            intra_period: 9999,
            intra_idr_period: 9999,
            ip_period: 1,
            bits_per_second: 0,
            pic_width_in_luma_samples: self.coded_width,
            pic_height_in_luma_samples: self.coded_height,
            log2_min_luma_coding_block_size_minus3: 0, // 8
            log2_diff_max_min_luma_coding_block_size: 3, // 64
            log2_min_transform_block_size_minus2: 0, // 4
            log2_diff_max_min_transform_block_size: 3, // 32
            max_transform_hierarchy_depth_inter: 2,
            max_transform_hierarchy_depth_intra: 2,
            vui_parameters_present_flag: 1,
            vui_num_units_in_tick: 1,
            vui_time_scale: u32::from(self.config.fps.max(1)),
            ..Default::default()
        };

        unsafe {
            let bits = &mut seq.seq_fields.bits;
            bits.set_chroma_format_idc(1);
            bits.set_bit_depth_luma_minus8(u32::from(self.header_params.bit_depth.saturating_sub(8)));
            bits.set_bit_depth_chroma_minus8(u32::from(self.header_params.bit_depth.saturating_sub(8)));
            bits.set_strong_intra_smoothing_enabled_flag(1);
            bits.set_low_delay_seq(0);

            let vui = &mut seq.vui_fields.bits;
            vui.set_vui_timing_info_present_flag(1);
            vui.set_bitstream_restriction_flag(1);
            vui.set_motion_vectors_over_pic_boundaries_flag(1);
            vui.set_restricted_ref_pic_lists_flag(1);
            vui.set_log2_max_mv_length_horizontal(15);
            vui.set_log2_max_mv_length_vertical(15);
        }

        seq
    }

    fn read_coded_buffer(&self) -> Result<Vec<u8>, EncodeError> {
        let mut raw_ptr: *mut c_void = ptr::null_mut();
        va_check(
            unsafe { vaMapBuffer(self.va.dpy, self.coded_buf, &mut raw_ptr) },
            "vaMapBuffer(coded_buf)",
        )?;

        let mut out = Vec::with_capacity(64 * 1024);
        let mut seg_ptr = raw_ptr.cast::<VACodedBufferSegment>();
        while !seg_ptr.is_null() {
            let seg = unsafe { &*seg_ptr };
            if !seg.buf.is_null() && seg.size > 0 {
                let slice = unsafe {
                    std::slice::from_raw_parts(seg.buf.cast::<u8>(), seg.size as usize)
                };
                out.extend_from_slice(slice);
            }
            seg_ptr = seg.next.cast::<VACodedBufferSegment>();
        }

        let st_unmap = unsafe { vaUnmapBuffer(self.va.dpy, self.coded_buf) };
        va_check(st_unmap, "vaUnmapBuffer(coded_buf)")?;
        Ok(out)
    }
}

impl VideoEncoder for VaapiHevcEncoder {
    fn config(&self) -> &VideoStreamConfig {
        &self.config
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), EncodeError> {
        let clamped = bitrate_kbps.max(200);
        if clamped != self.config.bitrate_kbps {
            let old_kbps = f64::from(self.config.bitrate_kbps.max(200));
            let ff_delta = (-6.0 * (f64::from(clamped) / old_kbps).log2()).clamp(-6.0, 10.0);
            self.current_qp = (self.current_qp + ff_delta).clamp(16.0, 51.0);
            self.config.bitrate_kbps = clamped;
        }
        Ok(())
    }

    fn set_fps(&mut self, fps: u16) -> Result<(), EncodeError> {
        let clamped = fps.clamp(1, 240);
        if clamped != self.config.fps {
            let old_fps = f64::from(self.config.fps.max(1));
            let ff_delta = (6.0 * (f64::from(clamped) / old_fps).log2()).clamp(-6.0, 10.0);
            self.current_qp = (self.current_qp + ff_delta).clamp(16.0, 51.0);
            self.config.fps = clamped;
            self.header_params.fps = clamped;
            self.header_params.level_idc =
                HevcHeaderParams::choose_level_idc(self.coded_width, self.coded_height, clamped);
            self.packed_vps = pack_vps(&self.header_params);
            self.packed_sps = pack_sps(&self.header_params);
            self.seq_dirty = true;
        }
        Ok(())
    }

    fn on_frame_acked(&mut self, frame_id: u32) {
        self.refs.on_clean_ack(frame_id);
    }

    fn set_ack_latency_frames(&mut self, frames: u32) {
        self.refs.set_ack_latency_frames(frames);
    }

    fn can_recover_cheaply(&self) -> bool {
        self.refs.has_usable_anchor()
    }

    fn encode_dmabuf(
        &mut self,
        frame: &DmaBufFrame,
        params: FrameParams,
    ) -> Result<EncodedFrame, EncodeError> {
        let FrameParams {
            frame_id,
            ack_input_seq,
            host_encode_ts_us,
            refresh,
        } = params;
        let t_start = Instant::now();

        // 1. Zero-copy DMA-BUF import + VPP into VRAM NV12/P010 surface.
        let imported = self.import_dmabuf_surface(frame)?;
        let vpp_res = self.run_vpp_to_target(imported, frame.width, frame.height);
        unsafe {
            let mut s = imported;
            let _ = vaDestroySurfaces(self.va.dpy, &mut s, 1);
        }
        vpp_res?;

        let refresh = if self.frame_idx == 0 {
            RefreshRequest::Idr
        } else {
            refresh
        };
        let plan = self.refs.plan(refresh);
        let is_idr = plan.is_idr;
        if is_idr {
            self.rir_step = 0;
        }

        let curr_recon = self.recon_surfaces[plan.cur_slot];
        // Full POC to VAAPI; only the 8-bit LSB goes into the slice header.
        let curr_poc = plan.cur_poc;
        let reference = plan.reference();

        let mut frame_buffers: Vec<VABufferID> = Vec::with_capacity(16);
        // Keep VAEncROI slice alive until after vaEndPicture.
        let mut va_rois: Vec<VAEncROI> = Vec::new();

        let encode_res = (|| -> Result<Vec<u8>, EncodeError> {
            va_check(
                unsafe { vaBeginPicture(self.va.dpy, self.enc_ctx, self.vpp_out_surface) },
                "vaBeginPicture(HEVC)",
            )?;

            // Under VA_RC_CQP, only re-emit sequence/framerate parameters on IDR or FPS changes.
            if is_idr || self.seq_dirty {
                let mut seq = self.build_sequence_param();
                frame_buffers.push(create_buffer_with_data(
                    self.va.dpy,
                    self.enc_ctx,
                    VABufferType_VAEncSequenceParameterBufferType,
                    &mut seq,
                )?);

                let fr = VAEncMiscParameterFrameRate {
                    framerate: (1u32 << 16) | u32::from(self.config.fps.max(1)),
                    ..Default::default()
                };
                frame_buffers.push(create_misc_buffer(
                    self.va.dpy,
                    self.enc_ctx,
                    VAEncMiscParameterType_VAEncMiscParameterTypeFrameRate,
                    fr,
                )?);
                self.seq_dirty = false;
            }

            // Rolling Intra-Refresh spread evenly across `cycle` non-IDR frames (Bresenham
            // distribution across 64x64 CTU rows so e.g. cycle=45 refreshes 12 rows over all
            // 45 frames instead of collapsing to a 12-frame cycle).
            if !is_idr && self.supports_rir && self.config.intra_refresh_frames > 0 {
                let cycle = u32::from(self.config.intra_refresh_frames.max(1));
                let rows = u32::from(self.ctu_rows.max(1));
                let step = u32::from(self.rir_step) % cycle;
                let row_start = (step * rows) / cycle;
                let row_end = ((step + 1) * rows) / cycle;
                if row_end > row_start {
                    let row_loc = row_start.min(rows - 1) as u16;
                    let row_count =
                        (row_end - row_start).min(rows - u32::from(row_loc)).max(1) as u16;
                    let mut rir = VAEncMiscParameterRIR {
                        intra_insertion_location: row_loc,
                        intra_insert_size: row_count,
                        qp_delta_for_inserted_intra: 0,
                        ..Default::default()
                    };
                    unsafe {
                        rir.rir_flags.bits.set_enable_rir_row(1);
                    }
                    frame_buffers.push(create_misc_buffer(
                        self.va.dpy,
                        self.enc_ctx,
                        VAEncMiscParameterType_VAEncMiscParameterTypeRIR,
                        rir,
                    )?);
                }
                self.rir_step = ((step + 1) % cycle) as u16;
            }

            let base_qp = self.current_qp.round() as i32;
            let frame_qp = if is_idr {
                (base_qp + self.idr_qp_extra.round() as i32).clamp(24, 51)
            } else if plan.is_recovery {
                (base_qp + self.recovery_qp_extra.round() as i32).clamp(16, 51)
            } else {
                base_qp.clamp(16, 51)
            };
            let qp_delta = (frame_qp - i32::from(PIC_INIT_QP)).clamp(-26, 25);

            // Per-frame ROI QP delta map (center reticle + bottom subtitles vs skybox/borders).
            if self.supports_roi_qp_delta
                && self.config.roi_preset != RoiPreset::Off
                && self.max_roi_regions > 0
                && self.current_qp < 42.0
            {
                let rects = build_roi_map(
                    self.coded_width,
                    self.coded_height,
                    self.config.roi_preset,
                    HEVC_CTU_SIZE,
                );
                for r in rects.into_iter().take(self.max_roi_regions) {
                    va_rois.push(VAEncROI {
                        roi_rectangle: VARectangle {
                            x: r.x as i16,
                            y: r.y as i16,
                            width: r.width,
                            height: r.height,
                        },
                        roi_value: r.qp_delta,
                    });
                }
                if !va_rois.is_empty() {
                    let mut roi_param = VAEncMiscParameterBufferROI {
                        num_roi: va_rois.len() as u32,
                        max_delta_qp: 12,
                        min_delta_qp: -12,
                        roi: va_rois.as_mut_ptr(),
                        ..Default::default()
                    };
                    unsafe {
                        roi_param.roi_flags.bits.set_roi_value_is_qp_delta(1);
                    }
                    frame_buffers.push(create_misc_buffer(
                        self.va.dpy,
                        self.enc_ctx,
                        VAEncMiscParameterType_VAEncMiscParameterTypeROI,
                        roi_param,
                    )?);
                }
            }

            // Picture parameter buffer
            let invalid_pic = VAPictureHEVC {
                picture_id: VA_INVALID_SURFACE,
                pic_order_cnt: 0,
                flags: VA_PICTURE_HEVC_INVALID,
                ..Default::default()
            };
            let mut pic = VAEncPictureParameterBufferHEVC {
                decoded_curr_pic: VAPictureHEVC {
                    picture_id: curr_recon,
                    pic_order_cnt: curr_poc,
                    flags: 0,
                    ..Default::default()
                },
                reference_frames: [invalid_pic; 15],
                coded_buf: self.coded_buf,
                collocated_ref_pic_index: 0xFF,
                pic_init_qp: PIC_INIT_QP,
                diff_cu_qp_delta_depth: 0,
                num_ref_idx_l0_default_active_minus1: 0,
                num_ref_idx_l1_default_active_minus1: 0,
                slice_pic_parameter_set_id: 0,
                nal_unit_type: if is_idr { 19 } else { 1 }, // IDR_W_RADL : TRAIL_R
                ..Default::default()
            };
            // DPB = every picture in this frame's RPS; only the chosen reference is
            // marked as used by the current picture.
            for (i, r) in plan.rps.iter().enumerate() {
                pic.reference_frames[i] = VAPictureHEVC {
                    picture_id: self.recon_surfaces[r.slot],
                    pic_order_cnt: r.poc,
                    flags: if r.used { VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE } else { 0 },
                    ..Default::default()
                };
            }
            unsafe {
                let pbits = &mut pic.pic_fields.bits;
                pbits.set_idr_pic_flag(u32::from(is_idr));
                pbits.set_coding_type(if is_idr { 1 } else { 2 }); // 1=I, 2=P
                pbits.set_reference_pic_flag(1);
                pbits.set_cu_qp_delta_enabled_flag(1);
                pbits.set_pps_loop_filter_across_slices_enabled_flag(1);
            }
            frame_buffers.push(create_buffer_with_data(
                self.va.dpy,
                self.enc_ctx,
                VABufferType_VAEncPictureParameterBufferType,
                &mut pic,
            )?);

            if is_idr {
                let mut combined_headers =
                    Vec::with_capacity(self.packed_vps.len() + self.packed_sps.len() + self.packed_pps.len());
                combined_headers.extend_from_slice(&self.packed_vps);
                combined_headers.extend_from_slice(&self.packed_sps);
                combined_headers.extend_from_slice(&self.packed_pps);

                let [hdr_p, hdr_d] = create_packed_header_buffers(
                    self.va.dpy,
                    self.enc_ctx,
                    VAEncPackedHeaderType_VAEncPackedHeaderSequence,
                    &combined_headers,
                )?;
                frame_buffers.push(hdr_p);
                frame_buffers.push(hdr_d);
            }

            let rps_deltas: Vec<(i32, bool)> =
                plan.rps.iter().map(|r| (r.poc - curr_poc, r.used)).collect();
            let packed_slice =
                pack_slice_header_rps(is_idr, (curr_poc & 0xFF) as u8, &rps_deltas, qp_delta);
            let [slice_hdr_p, slice_hdr_d] = create_packed_header_buffers(
                self.va.dpy,
                self.enc_ctx,
                VAEncPackedHeaderType_VAEncPackedHeaderSlice,
                &packed_slice,
            )?;
            frame_buffers.push(slice_hdr_p);
            frame_buffers.push(slice_hdr_d);

            // Single-slice parameter buffer covering all 64x64 CTUs.
            let mut slice = VAEncSliceParameterBufferHEVC {
                slice_segment_address: 0,
                num_ctu_in_slice: u32::from(self.ctu_cols) * u32::from(self.ctu_rows),
                slice_type: if is_idr { 2 } else { 1 }, // 2=I, 1=P
                slice_pic_parameter_set_id: 0,
                num_ref_idx_l0_active_minus1: 0,
                num_ref_idx_l1_active_minus1: 0,
                ref_pic_list0: [invalid_pic; 15],
                ref_pic_list1: [invalid_pic; 15],
                max_num_merge_cand: 5,
                slice_qp_delta: i8::try_from(qp_delta).unwrap_or(0),
                ..Default::default()
            };
            if let Some(r) = reference {
                slice.ref_pic_list0[0] = VAPictureHEVC {
                    picture_id: self.recon_surfaces[r.slot],
                    pic_order_cnt: r.poc,
                    flags: VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                    ..Default::default()
                };
            }
            unsafe {
                let sbits = &mut slice.slice_fields.bits;
                sbits.set_last_slice_of_pic_flag(1);
                sbits.set_slice_loop_filter_across_slices_enabled_flag(1);
            }
            frame_buffers.push(create_buffer_with_data(
                self.va.dpy,
                self.enc_ctx,
                VABufferType_VAEncSliceParameterBufferType,
                &mut slice,
            )?);

            va_check(
                unsafe {
                    vaRenderPicture(
                        self.va.dpy,
                        self.enc_ctx,
                        frame_buffers.as_mut_ptr(),
                        frame_buffers.len() as i32,
                    )
                },
                "vaRenderPicture(HEVC)",
            )?;
            va_check(
                unsafe { vaEndPicture(self.va.dpy, self.enc_ctx) },
                "vaEndPicture(HEVC)",
            )?;
            let st_sync =
                unsafe { vaSyncBuffer(self.va.dpy, self.coded_buf, VA_TIMEOUT_INFINITE as u64) };
            if st_sync == VA_STATUS_ERROR_UNIMPLEMENTED as VAStatus {
                va_check(
                    unsafe { vaSyncSurface(self.va.dpy, self.vpp_out_surface) },
                    "vaSyncSurface(HEVC)",
                )?;
            } else {
                va_check(st_sync, "vaSyncBuffer(HEVC)")?;
            }

            let bitstream = self.read_coded_buffer()?;
            Ok(bitstream)
        })();

        for id in frame_buffers {
            unsafe { vaDestroyBuffer(self.va.dpy, id) };
        }
        drop(va_rois);

        let data = match encode_res {
            Ok(d) => d,
            Err(e) => {
                self.refs.abort(&plan);
                return Err(e);
            }
        };
        self.refs.commit(&plan, frame_id);
        // Recovery frames reference an older anchor, so their size says little
        // about steady-state QP; keep them out of the CQP feedback loop.
        if is_idr && self.frame_idx > 0 {
            self.idr_qp_extra = next_idr_qp_extra(self.idr_qp_extra, data.len(), self.config.bitrate_kbps);
        }
        if plan.is_recovery {
            self.recovery_qp_extra =
                next_recovery_qp_extra(self.recovery_qp_extra, data.len(), self.config.bitrate_kbps);
        }
        if !is_idr && !plan.is_recovery && data.len() >= 400 {
            let target_bytes = cqp_target_frame_bytes(self.config.bitrate_kbps, self.config.fps);
            let err_qp = 6.0 * ((data.len() as f64) / target_bytes.max(512.0)).log2();
            let gain = if err_qp > 0.0 { 0.40 } else { 0.22 };
            let step = (err_qp * gain).clamp(-2.0, 4.0);
            self.current_qp = (self.current_qp + step).clamp(16.0, 51.0);
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);
        let data = match (&self.header_params.hdr, is_idr) {
            (Some(meta), true) => insert_before_first_vcl(&data, &pack_hdr_sei(meta)),
            _ => data,
        };

        Ok(EncodedFrame {
            frame_id,
            ack_input_seq,
            host_encode_ts_us,
            is_idr,
            recovery: plan.is_recovery,
            intra_refresh: !is_idr && self.supports_rir && self.config.intra_refresh_frames > 0,
            data,
            encode_duration: t_start.elapsed(),
        })
    }
}

impl Drop for VaapiHevcEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = vaDestroyBuffer(self.va.dpy, self.coded_buf);
            let _ = vaDestroyContext(self.va.dpy, self.enc_ctx);
            let _ = vaDestroyConfig(self.va.dpy, self.enc_cfg);
            let _ = vaDestroySurfaces(
                self.va.dpy,
                self.recon_surfaces.as_mut_ptr(),
                DPB_SURFACES as i32,
            );

            let _ = vaDestroyContext(self.va.dpy, self.vpp_ctx);
            let _ = vaDestroyConfig(self.va.dpy, self.vpp_cfg);
            let mut vpp_surf = self.vpp_out_surface;
            let _ = vaDestroySurfaces(self.va.dpy, &mut vpp_surf, 1);
        }
    }
}

const TEST_PATTERN_SLOTS: usize = 8;

struct GbmSlot {
    bo: *mut gbm_bo,
    stride: u32,
    offset: u32,
    modifier: u64,
    size: u32,
}

/// Pre-allocates real VRAM `GBM_FORMAT_XRGB8888` `DMA-BUF` frames with an animated
/// test pattern (moving bar + center reticle + bottom subtitle strip) for testing
/// the zero-copy VAAPI pipeline without per-frame CPU allocation/painting spikes.
pub struct GbmTestPatternSource {
    fourcc: u32,
    _drm_file: File,
    gbm: *mut gbm_device,
    slots: Vec<GbmSlot>,
    width: u32,
    height: u32,
    frame_counter: u32,
}

unsafe impl Send for GbmTestPatternSource {}

impl GbmTestPatternSource {
    pub fn new(drm_device: &Path, width: u32, height: u32) -> Result<Self, EncodeError> {
        Self::with_format(drm_device, width, height, false)
    }

    /// Like [`Self::new`], but `ten_bit` allocates `XRGB2101010` buffers (the
    /// compositor's HDR10 format) with the same pattern at 10-bit precision.
    pub fn with_format(drm_device: &Path, width: u32, height: u32, ten_bit: bool) -> Result<Self, EncodeError> {
        let fourcc = if ten_bit { DRM_FORMAT_XRGB2101010 } else { DRM_FORMAT_XRGB8888 };
        let drm_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(drm_device)
            .map_err(|e| EncodeError::Device(format!("failed opening {}: {e}", drm_device.display())))?;

        let gbm = unsafe { gbm_create_device(drm_file.as_raw_fd()) };
        if gbm.is_null() {
            return Err(EncodeError::Device("gbm_create_device returned null".to_string()));
        }

        let mut slots: Vec<GbmSlot> = Vec::with_capacity(TEST_PATTERN_SLOTS);
        let cx = width as usize / 2;
        let cy = height as usize / 2;

        for t in 0..TEST_PATTERN_SLOTS {
            let linear_mod = 0u64;
            let mut bo = unsafe {
                gbm_bo_create_with_modifiers(
                    gbm,
                    width,
                    height,
                    fourcc,
                    &linear_mod,
                    1,
                )
            };
            if bo.is_null() {
                bo = unsafe {
                    gbm_bo_create(
                        gbm,
                        width,
                        height,
                        fourcc,
                        gbm_bo_flags_GBM_BO_USE_RENDERING | gbm_bo_flags_GBM_BO_USE_LINEAR,
                    )
                };
            }
            if bo.is_null() {
                unsafe {
                    for slot in &slots {
                        gbm_bo_destroy(slot.bo);
                    }
                    gbm_device_destroy(gbm);
                }
                return Err(EncodeError::Device("gbm_bo_create returned null".to_string()));
            }

            let mut map_stride = 0u32;
            let mut map_data: *mut c_void = ptr::null_mut();
            let mapped = unsafe {
                gbm_bo_map(
                    bo,
                    0,
                    0,
                    width,
                    height,
                    gbm_bo_transfer_flags_GBM_BO_TRANSFER_WRITE,
                    &mut map_stride,
                    &mut map_data,
                )
            };
            if mapped.is_null() {
                unsafe {
                    gbm_bo_destroy(bo);
                    for slot in &slots {
                        gbm_bo_destroy(slot.bo);
                    }
                    gbm_device_destroy(gbm);
                }
                return Err(EncodeError::Device("gbm_bo_map returned null".to_string()));
            }

            let bar_x = (t * (width as usize)) / TEST_PATTERN_SLOTS;
            for y in 0..height as usize {
                let row = unsafe {
                    std::slice::from_raw_parts_mut(
                        mapped.cast::<u8>().add(y * map_stride as usize).cast::<u32>(),
                        width as usize,
                    )
                };
                let in_sub_strip = y > (height as usize * 85) / 100
                    && y < (height as usize * 93) / 100;
                for (x, px) in row.iter_mut().enumerate() {
                    let mut r = ((x * 255) / width.max(1) as usize) as u32;
                    let mut g = ((y * 255) / height.max(1) as usize) as u32;
                    let mut b = ((t * 31) & 0xFF) as u32;

                    if x.abs_diff(bar_x) < 20 {
                        r = 250;
                        g = 210;
                        b = 40;
                    }
                    if (x.abs_diff(cx) < 2 && y.abs_diff(cy) < 24)
                        || (y.abs_diff(cy) < 2 && x.abs_diff(cx) < 24)
                    {
                        r = 255;
                        g = 255;
                        b = 255;
                    }
                    if in_sub_strip
                        && x > (width as usize * 20) / 100
                        && x < (width as usize * 80) / 100
                        && (x / 16 + y / 8) % 2 == 0
                    {
                        r = 240;
                        g = 240;
                        b = 240;
                    }
                    *px = if ten_bit {
                        0xC000_0000 | ((r * 1023 / 255) << 20) | ((g * 1023 / 255) << 10) | (b * 1023 / 255)
                    } else {
                        0xFF00_0000 | (r << 16) | (g << 8) | b
                    };
                }
            }

            unsafe {
                gbm_bo_unmap(bo, map_data);
            }

            let stride = unsafe { gbm_bo_get_stride(bo) };
            let offset = unsafe { gbm_bo_get_offset(bo, 0) };
            let modifier = unsafe { gbm_bo_get_modifier(bo) };
            let size = stride.saturating_mul(height);

            slots.push(GbmSlot {
                bo,
                stride,
                offset,
                modifier,
                size,
            });
        }

        Ok(Self {
            fourcc,
            _drm_file: drm_file,
            gbm,
            slots,
            width,
            height,
            frame_counter: 0,
        })
    }

    pub fn next_frame(&mut self) -> Result<DmaBufFrame, EncodeError> {
        let slot = &self.slots[(self.frame_counter as usize) % self.slots.len()];
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let fd_raw = unsafe { gbm_bo_get_fd(slot.bo) };
        if fd_raw < 0 {
            return Err(EncodeError::Device("gbm_bo_get_fd failed".to_string()));
        }

        Ok(DmaBufFrame::new(
            self.width,
            self.height,
            self.fourcc,
            slot.modifier,
            vec![DmaBufPlane {
                fd: unsafe { OwnedFd::from_raw_fd(fd_raw) },
                offset: slot.offset,
                stride: slot.stride,
                size: slot.size,
            }],
            Instant::now(),
            None,
        ))
    }
}

impl Drop for GbmTestPatternSource {
    fn drop(&mut self) {
        unsafe {
            for slot in &self.slots {
                gbm_bo_destroy(slot.bo);
            }
            gbm_device_destroy(self.gbm);
        }
    }
}

/// Interactive panning-world + stationary-HUD test source backed by zero-copy `DRM_FORMAT_MOD_LINEAR`
/// GBM buffers, driven live by incoming host right-stick coordinates for Phase 4 verification.
pub struct GbmInteractiveSceneSource {
    _drm_file: File,
    gbm: *mut gbm_device,
    slots: Vec<GbmSlot>,
    width: u32,
    height: u32,
    nominal_width: u32,
    nominal_height: u32,
    world_w: usize,
    world_h: usize,
    world_pixels: Vec<u32>,
    cam_x_px: f32,
    cam_y_px: f32,
    gain_uv_per_s: (f32, f32),
    last_frame: Option<Instant>,
    stick_shared: std::sync::Arc<crate::input_rx::HostRightStickShared>,
    freeze_override: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    frame_counter: u64,
}

unsafe impl Send for GbmInteractiveSceneSource {}

impl GbmInteractiveSceneSource {
    pub fn new(
        drm_device: &Path,
        width: u32,
        height: u32,
        nominal_width: u32,
        nominal_height: u32,
        stick_shared: std::sync::Arc<crate::input_rx::HostRightStickShared>,
        freeze_override: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Self, EncodeError> {
        let drm_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(drm_device)
            .map_err(|e| EncodeError::Device(format!("failed opening {}: {e}", drm_device.display())))?;
        let gbm = unsafe { gbm_create_device(drm_file.as_raw_fd()) };
        if gbm.is_null() {
            return Err(EncodeError::Device("gbm_create_device returned null".to_string()));
        }

        let mut slots: Vec<GbmSlot> = Vec::with_capacity(4);
        let linear_mod = 0u64;
        for _ in 0..4 {
            let mut bo = unsafe {
                gbm_bo_create_with_modifiers(
                    gbm,
                    width,
                    height,
                    DRM_FORMAT_XRGB8888,
                    &linear_mod,
                    1,
                )
            };
            if bo.is_null() {
                bo = unsafe {
                    gbm_bo_create(
                        gbm,
                        width,
                        height,
                        DRM_FORMAT_XRGB8888,
                        gbm_bo_flags_GBM_BO_USE_RENDERING | gbm_bo_flags_GBM_BO_USE_LINEAR,
                    )
                };
            }
            if bo.is_null() {
                unsafe {
                    for s in &slots {
                        gbm_bo_destroy(s.bo);
                    }
                    gbm_device_destroy(gbm);
                }
                return Err(EncodeError::Device("gbm_bo_create failed".to_string()));
            }
            let stride = unsafe { gbm_bo_get_stride(bo) };
            let offset = unsafe { gbm_bo_get_offset(bo, 0) };
            let modifier = unsafe { gbm_bo_get_modifier(bo) };
            let size = stride.saturating_mul(height);
            slots.push(GbmSlot {
                bo,
                stride,
                offset,
                modifier,
                size,
            });
        }

        let world_w = 2560usize;
        let world_h = 1440usize;
        let mut world_pixels = vec![0xFF_00_00_00u32; world_w * world_h];
        for y in 0..world_h {
            for x in 0..world_w {
                // High-contrast rich 3D-like multi-scale landmarks for crisp optical flow everywhere.
                let tx = (x / 64) as u32;
                let ty = (y / 64) as u32;
                let checker = (tx ^ ty) & 1;
                let grid_line = (x % 64 < 3) || (y % 64 < 3);
                let wave = (((x as f32 * 0.045).sin() * (y as f32 * 0.045).cos()) * 42.0) as i32;
                let base_r = if checker == 0 { 65i32 } else { 118i32 } + wave;
                let base_g = if checker == 0 { 95i32 } else { 145i32 } + wave;
                let base_b = if checker == 0 { 70i32 } else { 105i32 } - wave / 2;
                let (r, g, b) = if grid_line {
                    (205u32, 220u32, 165u32)
                } else {
                    (
                        base_r.clamp(15, 240) as u32,
                        base_g.clamp(15, 240) as u32,
                        base_b.clamp(15, 240) as u32,
                    )
                };
                world_pixels[y * world_w + x] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
            }
        }

        Ok(Self {
            _drm_file: drm_file,
            gbm,
            slots,
            width,
            height,
            nominal_width: nominal_width.min(width),
            nominal_height: nominal_height.min(height),
            world_w,
            world_h,
            world_pixels,
            cam_x_px: 0.0,
            cam_y_px: 0.0,
            gain_uv_per_s: (0.75, 0.45),
            last_frame: None,
            stick_shared,
            freeze_override,
            frame_counter: 0,
        })
    }

    pub fn next_frame(&mut self) -> Result<DmaBufFrame, EncodeError> {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map(|p| now.duration_since(p).as_secs_f32().clamp(0.004, 0.05))
            .unwrap_or(1.0 / 60.0);
        self.last_frame = Some(now);

        let frozen = self
            .freeze_override
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire));
        if !frozen {
            let (rx, ry) = self.stick_shared.latest_raw_xy();
            let sx = f32::from(rx) / 32767.0;
            let sy = f32::from(ry) / 32767.0;
            // Camera turning right (sx > 0) shifts sampled world pixels left -> world origin shifts +right.
            self.cam_x_px += sx * self.gain_uv_per_s.0 * (self.nominal_width as f32) * dt;
            self.cam_y_px += sy * self.gain_uv_per_s.1 * (self.nominal_height as f32) * dt;
        }

        let ox = (self.cam_x_px.round() as isize).rem_euclid(self.world_w as isize) as usize;
        let oy = (self.cam_y_px.round() as isize).rem_euclid(self.world_h as isize) as usize;

        let slot = &self.slots[(self.frame_counter as usize) % self.slots.len()];
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let mut map_stride = 0u32;
        let mut map_data: *mut c_void = ptr::null_mut();
        let mapped = unsafe {
            gbm_bo_map(
                slot.bo,
                0,
                0,
                self.width,
                self.height,
                gbm_bo_transfer_flags_GBM_BO_TRANSFER_WRITE,
                &mut map_stride,
                &mut map_data,
            )
        };
        if mapped.is_null() {
            return Err(EncodeError::Device("gbm_bo_map failed in interactive scene".to_string()));
        }

        let w = self.width as usize;
        let h = self.height as usize;
        let nom_w = self.nominal_width as usize;
        let nom_h = self.nominal_height as usize;
        let margin_x = w.saturating_sub(nom_w) / 2;
        let margin_y = h.saturating_sub(nom_h) / 2;

        // Top-left minimap, top-right ammo badge, bottom subtitle strip, and center crosshair
        // positioned strictly inside the nominal viewport `[margin_x..margin_x+nom_w, margin_y..margin_y+nom_h]`.
        let tl_x0 = margin_x + (nom_w * 3) / 100;
        let tl_x1 = margin_x + (nom_w * 20) / 100;
        let tl_y0 = margin_y + (nom_h * 4) / 100;
        let tl_y1 = margin_y + (nom_h * 19) / 100;

        let tr_x0 = margin_x + (nom_w * 80) / 100;
        let tr_x1 = margin_x + (nom_w * 96) / 100;
        let tr_y0 = margin_y + (nom_h * 4) / 100;
        let tr_y1 = margin_y + (nom_h * 16) / 100;

        let sub_x0 = margin_x + (nom_w * 24) / 100;
        let sub_x1 = margin_x + (nom_w * 76) / 100;
        let sub_y0 = margin_y + (nom_h * 84) / 100;
        let sub_y1 = margin_y + (nom_h * 94) / 100;

        let cx = margin_x + nom_w / 2;
        let cy = margin_y + nom_h / 2;

        for y in 0..h {
            let wy = (oy + y) % self.world_h;
            let row_src = &self.world_pixels[wy * self.world_w..(wy + 1) * self.world_w];
            let dst_row = unsafe {
                std::slice::from_raw_parts_mut(
                    mapped.cast::<u8>().add(y * map_stride as usize).cast::<u32>(),
                    w,
                )
            };

            let first_part = (self.world_w - ox).min(w);
            dst_row[..first_part].copy_from_slice(&row_src[ox..ox + first_part]);
            if first_part < w {
                dst_row[first_part..].copy_from_slice(&row_src[..w - first_part]);
            }

            // Stamp static corner HUDs cleanly.
            if y >= tl_y0 && y < tl_y1 {
                let border = y < tl_y0 + 3 || y + 3 >= tl_y1;
                for (x, px) in dst_row[tl_x0..tl_x1].iter_mut().enumerate() {
                    let bx = x < 3 || x + 3 >= (tl_x1 - tl_x0);
                    *px = if border || bx { 0xFF_FA_FA_FA } else { 0xFF_18_22_2E };
                }
            }
            if y >= tr_y0 && y < tr_y1 {
                let border = y < tr_y0 + 3 || y + 3 >= tr_y1;
                for (x, px) in dst_row[tr_x0..tr_x1].iter_mut().enumerate() {
                    let bx = x < 3 || x + 3 >= (tr_x1 - tr_x0);
                    *px = if border || bx { 0xFF_F5_D0_42 } else { 0xFF_1A_18_26 };
                }
            }
            if y >= sub_y0 && y < sub_y1 {
                let border = y < sub_y0 + 2 || y + 2 >= sub_y1;
                for (x, px) in dst_row[sub_x0..sub_x1].iter_mut().enumerate() {
                    let glyph = ((x / 12) ^ (y / 8)) % 2 == 0;
                    *px = if border {
                        0xFF_E0_E0_E0
                    } else if glyph {
                        0xFF_F4_F4_F4
                    } else {
                        0xFF_14_14_14
                    };
                }
            }
            if y.abs_diff(cy) <= 16 && w > cx + 16 {
                if y.abs_diff(cy) <= 2 {
                    for px in &mut dst_row[cx - 16..cx + 16] {
                        *px = 0xFF_FF_FF_FF;
                    }
                } else {
                    for px in &mut dst_row[cx - 2..cx + 2] {
                        *px = 0xFF_FF_FF_FF;
                    }
                }
            }
        }

        unsafe {
            gbm_bo_unmap(slot.bo, map_data);
        }

        let fd_raw = unsafe { gbm_bo_get_fd(slot.bo) };
        if fd_raw < 0 {
            return Err(EncodeError::Device("gbm_bo_get_fd failed".to_string()));
        }

        Ok(DmaBufFrame::new(
            self.width,
            self.height,
            DRM_FORMAT_XRGB8888,
            slot.modifier,
            vec![DmaBufPlane {
                fd: unsafe { OwnedFd::from_raw_fd(fd_raw) },
                offset: slot.offset,
                stride: slot.stride,
                size: slot.size,
            }],
            now,
            None,
        ))
    }
}

impl Drop for GbmInteractiveSceneSource {
    fn drop(&mut self) {
        unsafe {
            for s in &self.slots {
                gbm_bo_destroy(s.bo);
            }
            gbm_device_destroy(self.gbm);
        }
    }
}

#[cfg(test)]
mod idr_budget_tests {
    use super::*;

    #[test]
    fn idr_qp_extra_learns_toward_budget() {
        // 1 Mbps -> ~18.75 KB budget. A 46 KB IDR pushes the offset up hard.
        let up = next_idr_qp_extra(4.0, 46_000, 1_000);
        assert!(up > 9.0 && up <= 12.0, "{up}");
        // A tiny IDR relaxes it slowly, never below the floor.
        let down = next_idr_qp_extra(up, 4_000, 1_000);
        assert!(down < up && down >= up - 2.0, "{down}");
        assert_eq!(next_idr_qp_extra(4.0, 100, 50_000), IDR_QP_EXTRA_MIN);
        assert_eq!(next_idr_qp_extra(15.0, 500_000, 500), IDR_QP_EXTRA_MAX);
        // 40 KB recovery frame at 1.2 Mbit (22.5 KB budget) raises its offset.
        let r = next_recovery_qp_extra(0.0, 40_000, 1_200);
        assert!(r > 3.0 && r < 5.0, "{r}");
        assert_eq!(next_recovery_qp_extra(0.0, 2_000, 1_200), RECOVERY_QP_EXTRA_MIN);
    }
}
