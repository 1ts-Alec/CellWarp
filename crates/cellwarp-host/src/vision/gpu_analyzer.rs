//! Headless Vulkan Compute (`ash`) 256px thumbnail downsampler, 3×3 grid block-matching
//! optical flow estimator, and high-contrast stationary HUD mask generator.

use std::ffi::CStr;
use std::fs::OpenOptions;
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr;

use ash::vk;
use cellwarp_protocol::hud_mask::{HUD_MASK_DEFAULT_GRID_H, HUD_MASK_DEFAULT_GRID_W};

use crate::capture::DmaBufFrame;

// Built by build.rs via glslc.
const THUMB_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/thumb_luma.comp.spv"));
const FLOW_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/flow_3x3.comp.spv"));
const HUD_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hud_detect.comp.spv"));

const THUMB_W: u32 = 256;
const THUMB_H: u32 = 144;
const HUD_W: u32 = HUD_MASK_DEFAULT_GRID_W as u32;
const HUD_H: u32 = HUD_MASK_DEFAULT_GRID_H as u32;
const HUD_TILES: usize = (HUD_W as usize) * (HUD_H as usize);

const DRM_FOURCC_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FOURCC_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FOURCC_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const DRM_FOURCC_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const DRM_FOURCC_P010: u32 = u32::from_le_bytes(*b"P010");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Result of analyzing one frame pair in [`GpuVisionAnalyzer`].
#[derive(Clone, Debug)]
pub struct FrameVisionOutput {
    /// 3×3 grid of optical flow vectors `(dx_uv, dy_uv)` relative to nominal viewport `[0, 1]`.
    pub grid_flows_uv: [(f32, f32); 9],
    /// Mean grid flow confidence `[0, 1]`.
    pub flow_confidence: f32,
    /// True if direct zero-copy Vulkan DMA-BUF import was used (false = VPP 256x144 fallback).
    pub zero_copy_dmabuf: bool,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct ThumbPush {
    crop_uv_min: [f32; 2],
    crop_uv_max: [f32; 2],
    is_y_only: f32,
    _pad: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct HudPush {
    med_flow_uv: [f32; 2],
    grid_w: u32,
    grid_h: u32,
    is_panning: f32,
    reset_accum: u32,
}

fn bytes_to_words(bytes: &[u8]) -> Vec<u32> {
    assert!(bytes.len().is_multiple_of(4), "SPIR-V not 4-byte aligned");
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn find_memory_type(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_filter: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| {
        (type_filter & (1 << i)) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(required)
    })
}

fn map_fourcc(fourcc: u32) -> Option<(vk::Format, bool, bool)> {
    // Returns (vk_format, is_y_only, single_plane_only)
    match fourcc {
        DRM_FOURCC_XRGB8888 | DRM_FOURCC_ARGB8888 => Some((vk::Format::B8G8R8A8_UNORM, false, false)),
        DRM_FOURCC_XBGR8888 | DRM_FOURCC_ABGR8888 => Some((vk::Format::R8G8B8A8_UNORM, false, false)),
        DRM_FOURCC_NV12 => Some((vk::Format::R8_UNORM, true, true)),
        DRM_FOURCC_P010 => Some((vk::Format::R16_UNORM, true, true)),
        _ => None,
    }
}

struct GpuBuffer {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u8,
}

// Safety: `ptr` points into persistent coherent host-visible Vulkan device memory guarded by fence waits
// and owned exclusively by `GpuVisionAnalyzer` on the video encoding thread.
unsafe impl Send for GpuBuffer {}

struct GpuImage {
    image: vk::Image,
    mem: vk::DeviceMemory,
    view: vk::ImageView,
    initialized: bool,
}

/// Lightweight VAAPI VPP fallback producing a `256x144` NV12 luma plane when an incoming
/// `DmaBufFrame` uses an opaque `DRM_FORMAT_MOD_INVALID` or unsupported tiling modifier.
#[allow(dead_code)]
mod va_thumb_fallback {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::ptr;

    use crate::capture::DmaBufFrame;
    use crate::encode::vaapi::bindings::*;

    pub struct VaThumbFallback {
        _drm_file: File,
        dpy: VADisplay,
        vpp_cfg: VAConfigID,
        vpp_ctx: VAContextID,
        out_surf: VASurfaceID,
    }

    unsafe impl Send for VaThumbFallback {}

    impl VaThumbFallback {
        pub fn new(drm_device: &Path) -> Result<Self, String> {
            let drm_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(drm_device)
                .map_err(|e| format!("open {}: {e}", drm_device.display()))?;
            let dpy = unsafe { vaGetDisplayDRM(drm_file.as_raw_fd()) };
            if dpy.is_null() {
                return Err("vaGetDisplayDRM returned null".to_string());
            }
            let mut maj = 0;
            let mut min = 0;
            let st = unsafe { vaInitialize(dpy, &mut maj, &mut min) };
            if st != VA_STATUS_SUCCESS as i32 {
                return Err(format!("vaInitialize failed: {st}"));
            }

            let mut vpp_cfg = VA_INVALID_ID;
            let st = unsafe {
                vaCreateConfig(
                    dpy,
                    VAProfile_VAProfileNone,
                    VAEntrypoint_VAEntrypointVideoProc,
                    ptr::null_mut(),
                    0,
                    &mut vpp_cfg,
                )
            };
            if st != VA_STATUS_SUCCESS as i32 {
                unsafe { vaTerminate(dpy) };
                return Err(format!("vaCreateConfig(VPP) failed: {st}"));
            }

            let mut out_surf = VA_INVALID_SURFACE;
            let mut attr = VASurfaceAttrib {
                type_: VASurfaceAttribType_VASurfaceAttribPixelFormat,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VAGenericValue {
                    type_: VAGenericValueType_VAGenericValueTypeInteger,
                    value: _VAGenericValue__bindgen_ty_1 {
                        i: VA_FOURCC_NV12 as i32,
                    },
                },
            };
            let st = unsafe {
                vaCreateSurfaces(
                    dpy,
                    VA_RT_FORMAT_YUV420,
                    super::THUMB_W,
                    super::THUMB_H,
                    &mut out_surf,
                    1,
                    &mut attr,
                    1,
                )
            };
            if st != VA_STATUS_SUCCESS as i32 {
                unsafe {
                    vaDestroyConfig(dpy, vpp_cfg);
                    vaTerminate(dpy);
                }
                return Err(format!("vaCreateSurfaces failed: {st}"));
            }

            let mut vpp_ctx = VA_INVALID_ID;
            let st = unsafe {
                vaCreateContext(
                    dpy,
                    vpp_cfg,
                    super::THUMB_W as i32,
                    super::THUMB_H as i32,
                    VA_PROGRESSIVE as i32,
                    &mut out_surf,
                    1,
                    &mut vpp_ctx,
                )
            };
            if st != VA_STATUS_SUCCESS as i32 {
                unsafe {
                    vaDestroySurfaces(dpy, &mut out_surf, 1);
                    vaDestroyConfig(dpy, vpp_cfg);
                    vaTerminate(dpy);
                }
                return Err(format!("vaCreateContext failed: {st}"));
            }

            Ok(Self {
                _drm_file: drm_file,
                dpy,
                vpp_cfg,
                vpp_ctx,
                out_surf,
            })
        }

        /// Downscales `frame` strictly to `256x144` NV12 in VRAM and copies the cropped
        /// `256x144` Y-plane into `dst_rg8` (`r = Y`, `g = local gradient`) for GPU flow/HUD.
        pub fn downscale_luma_cropped(
            &self,
            frame: &DmaBufFrame,
            crop_uv_min: [f32; 2],
            crop_uv_max: [f32; 2],
            dst_rgba_bytes: &mut [u8],
        ) -> Result<(), String> {
            let mut desc = VADRMPRIMESurfaceDescriptor {
                fourcc: frame.drm_fourcc,
                width: frame.width,
                height: frame.height,
                num_objects: frame.planes.len().min(4) as u32,
                num_layers: 1,
                ..Default::default()
            };
            for (i, plane) in frame.planes.iter().take(4).enumerate() {
                desc.objects[i].fd = plane.fd.as_raw_fd();
                desc.objects[i].size = if plane.size > 0 {
                    plane.size
                } else {
                    plane.stride.saturating_mul(frame.height)
                };
                desc.objects[i].drm_format_modifier = frame.drm_modifier;
                desc.layers[0].object_index[i] = i as u32;
                desc.layers[0].offset[i] = plane.offset;
                desc.layers[0].pitch[i] = plane.stride;
            }
            desc.layers[0].drm_format = frame.drm_fourcc;
            desc.layers[0].num_planes = frame.planes.len().min(4) as u32;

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

            let rt_format = if frame.drm_fourcc == super::DRM_FOURCC_NV12 {
                VA_RT_FORMAT_YUV420
            } else {
                VA_RT_FORMAT_RGB32
            };
            let mut src_surf = VA_INVALID_SURFACE;
            let st = unsafe {
                vaCreateSurfaces(
                    self.dpy,
                    rt_format,
                    frame.width,
                    frame.height,
                    &mut src_surf,
                    1,
                    attrs.as_mut_ptr(),
                    attrs.len() as u32,
                )
            };
            if st != VA_STATUS_SUCCESS as i32 {
                return Err(format!("vaCreateSurfaces import failed: {st}"));
            }

            let sx = ((crop_uv_min[0] * frame.width as f32).round() as i16).max(0);
            let sy = ((crop_uv_min[1] * frame.height as f32).round() as i16).max(0);
            let sw = (((crop_uv_max[0] - crop_uv_min[0]) * frame.width as f32).round() as u16)
                .max(16)
                .min(frame.width as u16);
            let sh = (((crop_uv_max[1] - crop_uv_min[1]) * frame.height as f32).round() as u16)
                .max(16)
                .min(frame.height as u16);

            let src_rect = VARectangle {
                x: sx,
                y: sy,
                width: sw,
                height: sh,
            };
            let dst_rect = VARectangle {
                x: 0,
                y: 0,
                width: super::THUMB_W as u16,
                height: super::THUMB_H as u16,
            };

            let mut param = VAProcPipelineParameterBuffer {
                surface: src_surf,
                surface_region: &src_rect,
                output_region: &dst_rect,
                filter_flags: VA_FILTER_SCALING_FAST | VA_SRC_BT709,
                ..Default::default()
            };
            let mut buf_id = VA_INVALID_ID;
            let res = (|| -> Result<(), String> {
                let st = unsafe {
                    vaCreateBuffer(
                        self.dpy,
                        self.vpp_ctx,
                        VABufferType_VAProcPipelineParameterBufferType,
                        std::mem::size_of::<VAProcPipelineParameterBuffer>() as u32,
                        1,
                        (&mut param as *mut VAProcPipelineParameterBuffer).cast::<c_void>(),
                        &mut buf_id,
                    )
                };
                if st != VA_STATUS_SUCCESS as i32 {
                    return Err(format!("vaCreateBuffer(VPP) failed: {st}"));
                }
                if unsafe { vaBeginPicture(self.dpy, self.vpp_ctx, self.out_surf) } != VA_STATUS_SUCCESS as i32 {
                    return Err("vaBeginPicture failed".to_string());
                }
                let mut b = buf_id;
                if unsafe { vaRenderPicture(self.dpy, self.vpp_ctx, &mut b, 1) } != VA_STATUS_SUCCESS as i32 {
                    return Err("vaRenderPicture failed".to_string());
                }
                if unsafe { vaEndPicture(self.dpy, self.vpp_ctx) } != VA_STATUS_SUCCESS as i32 {
                    return Err("vaEndPicture failed".to_string());
                }
                if unsafe { vaSyncSurface(self.dpy, self.out_surf) } != VA_STATUS_SUCCESS as i32 {
                    return Err("vaSyncSurface failed".to_string());
                }

                let mut img = VAImage::default();
                if unsafe { vaDeriveImage(self.dpy, self.out_surf, &mut img) } != VA_STATUS_SUCCESS as i32 {
                    return Err("vaDeriveImage(256x144) failed".to_string());
                }
                let mut raw: *mut c_void = ptr::null_mut();
                let map_st = unsafe { vaMapBuffer(self.dpy, img.buf, &mut raw) };
                if map_st == VA_STATUS_SUCCESS as i32 && !raw.is_null() {
                    let y_off = img.offsets[0] as usize;
                    let pitch = img.pitches[0] as usize;
                    let w = super::THUMB_W as usize;
                    let h = super::THUMB_H as usize;
                    let base = unsafe { raw.cast::<u8>().add(y_off) };
                    for y in 0..h {
                        for x in 0..w {
                            let c = unsafe { *base.add(y * pitch + x) };
                            let xr = unsafe { *base.add(y * pitch + (x + 1).min(w - 1)) };
                            let xl = unsafe { *base.add(y * pitch + x.saturating_sub(1)) };
                            let yd = unsafe { *base.add((y + 1).min(h - 1) * pitch + x) };
                            let yu = unsafe { *base.add(y.saturating_sub(1) * pitch + x) };
                            let edge = xr.abs_diff(xl).max(yd.abs_diff(yu)).saturating_mul(2);
                            let idx = (y * w + x) * 2;
                            dst_rgba_bytes[idx] = c;
                            dst_rgba_bytes[idx + 1] = edge;
                        }
                    }
                    unsafe { vaUnmapBuffer(self.dpy, img.buf) };
                }
                unsafe { vaDestroyImage(self.dpy, img.image_id) };
                Ok(())
            })();

            if buf_id != VA_INVALID_ID {
                unsafe { vaDestroyBuffer(self.dpy, buf_id) };
            }
            unsafe {
                let mut s = src_surf;
                vaDestroySurfaces(self.dpy, &mut s, 1);
            }
            res
        }
    }

    impl Drop for VaThumbFallback {
        fn drop(&mut self) {
            unsafe {
                vaDestroyContext(self.dpy, self.vpp_ctx);
                let mut s = self.out_surf;
                vaDestroySurfaces(self.dpy, &mut s, 1);
                vaDestroyConfig(self.dpy, self.vpp_cfg);
                vaTerminate(self.dpy);
            }
        }
    }
}

/// GPU Compute optical-flow & static HUD detector bound to the host render GPU.
pub struct GpuVisionAnalyzer {
    drm_path: std::path::PathBuf,
    _entry: ash::Entry,
    instance: ash::Instance,
    phys_device: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    device: ash::Device,
    queue: vk::Queue,
    sampler: vk::Sampler,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,

    // Pipelines & descriptor layouts.
    dsl_thumb: vk::DescriptorSetLayout,
    pl_thumb: vk::PipelineLayout,
    pipe_thumb: vk::Pipeline,

    dsl_flow: vk::DescriptorSetLayout,
    pl_flow: vk::PipelineLayout,
    pipe_flow: vk::Pipeline,

    dsl_hud: vk::DescriptorSetLayout,
    pl_hud: vk::PipelineLayout,
    pipe_hud: vk::Pipeline,

    desc_pool: vk::DescriptorPool,
    ds_thumb: vk::DescriptorSet,
    ds_flow: vk::DescriptorSet,
    ds_hud: vk::DescriptorSet,

    // Ping-pong 256x144 rg8 thumbnails + buffers.
    thumbs: [GpuImage; 2],
    curr_thumb_idx: usize,
    has_prev: bool,

    flow_out_buf: GpuBuffer,
    hud_accum_buf: GpuBuffer,
    hud_out_buf: GpuBuffer,
    fallback_stage_buf: GpuBuffer,

    va_fallback: Option<va_thumb_fallback::VaThumbFallback>,
}

impl GpuVisionAnalyzer {
    pub fn new(drm_device: &Path) -> Result<Self, String> {
        // Sanity check DRM device is accessible.
        let _f = OpenOptions::new()
            .read(true)
            .open(drm_device)
            .map_err(|e| format!("failed opening {}: {e}", drm_device.display()))?;

        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("ash Entry::load: {e}"))?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"CellWarpHostVision")
            .engine_name(c"CellWarp")
            .api_version(vk::API_VERSION_1_2);
        let inst_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance =
            unsafe { entry.create_instance(&inst_ci, None) }.map_err(|e| format!("vkCreateInstance: {e}"))?;

        let pdevs = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("enumerate_physical_devices: {e}"))?;
        let required_exts: [&CStr; 4] = [
            ash::khr::external_memory::NAME,
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
        ];

        let (phys_device, q_family) = pdevs
            .into_iter()
            .find_map(|pd| {
                let exts = unsafe { instance.enumerate_device_extension_properties(pd) }.ok()?;
                let has_all = required_exts.iter().all(|req| {
                    exts.iter().any(|p| {
                        let name = unsafe { CStr::from_ptr(p.extension_name.as_ptr()) };
                        name == *req
                    })
                });
                if !has_all {
                    return None;
                }
                let qfs = unsafe { instance.get_physical_device_queue_family_properties(pd) };
                qfs.iter()
                    .enumerate()
                    .find(|(_, p)| p.queue_flags.contains(vk::QueueFlags::COMPUTE))
                    .map(|(idx, _)| (pd, idx as u32))
            })
            .ok_or_else(|| "no Vulkan compute GPU with DMA-BUF + DRM modifier extensions".to_string())?;

        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys_device) };
        let prio = [1.0f32];
        let q_ci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(q_family)
            .queue_priorities(&prio)];
        let ext_ptrs: Vec<*const i8> = required_exts.iter().map(|c| c.as_ptr()).collect();
        let dev_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_ci)
            .enabled_extension_names(&ext_ptrs);
        let device = unsafe { instance.create_device(phys_device, &dev_ci, None) }
            .map_err(|e| format!("vkCreateDevice: {e}"))?;
        let queue = unsafe { device.get_device_queue(q_family, 0) };

        let sampler_ci = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        let sampler = unsafe { device.create_sampler(&sampler_ci, None) }
            .map_err(|e| format!("create_sampler: {e}"))?;

        let pool_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(q_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&pool_ci, None) }
            .map_err(|e| format!("create_command_pool: {e}"))?;
        let cb_ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cmd_buf = unsafe { device.allocate_command_buffers(&cb_ai) }
            .map_err(|e| format!("allocate_command_buffers: {e}"))?[0];
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|e| format!("create_fence: {e}"))?;

        // Build descriptor layouts, pipelines, and descriptors.
        let dsl_thumb = create_dsl(
            &device,
            &[
                (0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (1, vk::DescriptorType::STORAGE_IMAGE),
            ],
        )?;
        let (pl_thumb, pipe_thumb) =
            create_compute_pipeline(&device, dsl_thumb, THUMB_SPV, size_of::<ThumbPush>() as u32)?;

        let dsl_flow = create_dsl(
            &device,
            &[
                (0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (1, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (2, vk::DescriptorType::STORAGE_BUFFER),
            ],
        )?;
        let (pl_flow, pipe_flow) = create_compute_pipeline(&device, dsl_flow, FLOW_SPV, 0)?;

        let dsl_hud = create_dsl(
            &device,
            &[
                (0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (1, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
                (2, vk::DescriptorType::STORAGE_BUFFER),
                (3, vk::DescriptorType::STORAGE_BUFFER),
            ],
        )?;
        let (pl_hud, pipe_hud) =
            create_compute_pipeline(&device, dsl_hud, HUD_SPV, size_of::<HudPush>() as u32)?;

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(8),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(2),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(4),
        ];
        let dp_ci = vk::DescriptorPoolCreateInfo::default()
            .max_sets(4)
            .pool_sizes(&pool_sizes);
        let desc_pool = unsafe { device.create_descriptor_pool(&dp_ci, None) }
            .map_err(|e| format!("create_descriptor_pool: {e}"))?;
        let layouts = [dsl_thumb, dsl_flow, dsl_hud];
        let ds_ai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(desc_pool)
            .set_layouts(&layouts);
        let sets = unsafe { device.allocate_descriptor_sets(&ds_ai) }
            .map_err(|e| format!("allocate_descriptor_sets: {e}"))?;
        let ds_thumb = sets[0];
        let ds_flow = sets[1];
        let ds_hud = sets[2];

        let thumb0 = create_storage_image(&device, &mem_props, THUMB_W, THUMB_H, vk::Format::R8G8_UNORM)?;
        let thumb1 = create_storage_image(&device, &mem_props, THUMB_W, THUMB_H, vk::Format::R8G8_UNORM)?;
        let flow_out_buf = create_mapped_buffer(&device, &mem_props, 9 * 16)?;
        let hud_accum_buf = create_mapped_buffer(&device, &mem_props, (HUD_TILES * 4) as vk::DeviceSize)?;
        let hud_out_buf = create_mapped_buffer(&device, &mem_props, (HUD_TILES * 4) as vk::DeviceSize)?;
        // Fallback buffer holds `256 * 144 * 2` bytes (`R8G8_UNORM`) when VPP path is needed.
        let fallback_stage_buf =
            create_mapped_buffer(&device, &mem_props, u64::from(THUMB_W * THUMB_H * 2))?;

        unsafe {
            ptr::write_bytes(hud_accum_buf.ptr, 0, HUD_TILES * 4);
            ptr::write_bytes(hud_out_buf.ptr, 0, HUD_TILES * 4);
        }

        Ok(Self {
            drm_path: drm_device.to_path_buf(),
            _entry: entry,
            instance,
            phys_device,
            mem_props,
            device,
            queue,
            sampler,
            cmd_pool,
            cmd_buf,
            fence,
            dsl_thumb,
            pl_thumb,
            pipe_thumb,
            dsl_flow,
            pl_flow,
            pipe_flow,
            dsl_hud,
            pl_hud,
            pipe_hud,
            desc_pool,
            ds_thumb,
            ds_flow,
            ds_hud,
            thumbs: [thumb0, thumb1],
            curr_thumb_idx: 0,
            has_prev: false,
            flow_out_buf,
            hud_accum_buf,
            hud_out_buf,
            fallback_stage_buf,
            va_fallback: None,
        })
    }

    /// Downsample `frame` (cropped cleanly to `[crop_uv_min, crop_uv_max]`), compute 3×3 optical
    /// flow against previous frame, and return `(FrameVisionOutput)` without full-frame CPU readback.
    pub fn process_frame(
        &mut self,
        frame: &DmaBufFrame,
        crop_uv_min: [f32; 2],
        crop_uv_max: [f32; 2],
    ) -> Result<FrameVisionOutput, String> {
        let curr_idx = self.curr_thumb_idx;
        let prev_idx = 1 - curr_idx;

        let imported = self.try_import_dmabuf(frame);
        let zero_copy_dmabuf = imported.is_ok();

        match imported {
            Ok(src_img) => {
                self.run_thumb_and_flow_vk(&src_img, curr_idx, prev_idx, crop_uv_min, crop_uv_max)?;
                self.destroy_imported_image(src_img);
            }
            Err(err) => {
                tracing::debug!(
                    modifier = format_args!("0x{:x}", frame.drm_modifier),
                    planes = frame.planes.len(),
                    "zero-copy Vulkan DMA-BUF import skipped ({err}); using VPP 256x144 fallback"
                );
                // Opaque/unsupported DRM modifier fallback -> VAAPI VPP 256x144 luma upload -> GPU flow.
            if self.va_fallback.is_none() {
                self.va_fallback = Some(va_thumb_fallback::VaThumbFallback::new(&self.drm_path)?);
            }
            let stage = unsafe {
                std::slice::from_raw_parts_mut(
                    self.fallback_stage_buf.ptr,
                    (THUMB_W * THUMB_H * 2) as usize,
                )
            };
            self.va_fallback
                .as_ref()
                .unwrap()
                .downscale_luma_cropped(frame, crop_uv_min, crop_uv_max, stage)?;
            self.upload_thumb_and_run_flow(curr_idx, prev_idx)?;
            }
        }

        let mut grid_flows = [(0.0f32, 0.0f32); 9];
        let mut conf_sum = 0.0f32;
        if self.has_prev {
            let flow_floats = unsafe {
                std::slice::from_raw_parts(self.flow_out_buf.ptr.cast::<f32>(), 9 * 4)
            };
            for i in 0..9 {
                grid_flows[i] = (flow_floats[i * 4], flow_floats[i * 4 + 1]);
                conf_sum += flow_floats[i * 4 + 3];
            }
        }
        let flow_confidence = if self.has_prev { conf_sum / 9.0 } else { 0.0 };

        self.curr_thumb_idx = 1 - curr_idx;
        self.has_prev = true;

        Ok(FrameVisionOutput {
            grid_flows_uv: grid_flows,
            flow_confidence,
            zero_copy_dmabuf,
        })
    }

    /// Update GPU static-HUD score accumulation using the two latest thumbnails and return
    /// the current binary tile mask (`HUD_W * HUD_H`). Call on active frames (and read mask at ~1–2 Hz).
    pub fn update_hud_mask(
        &mut self,
        med_flow_uv: (f32, f32),
        is_panning: bool,
        read_mask: bool,
    ) -> Result<Option<Vec<bool>>, String> {
        if !self.has_prev {
            return Ok(None);
        }
        // Notice after `process_frame` flipped `curr_thumb_idx`, the just-written thumb is at `1 - self.curr_thumb_idx`.
        let just_written = 1 - self.curr_thumb_idx;
        let older = self.curr_thumb_idx;

        let prev_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[older].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let curr_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[just_written].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let accum_info = [vk::DescriptorBufferInfo::default()
            .buffer(self.hud_accum_buf.buf)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let out_info = [vk::DescriptorBufferInfo::default()
            .buffer(self.hud_out_buf.buf)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_hud)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&prev_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_hud)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&curr_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_hud)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&accum_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_hud)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&out_info),
        ];
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let push = HudPush {
            med_flow_uv: [med_flow_uv.0, med_flow_uv.1],
            grid_w: HUD_W,
            grid_h: HUD_H,
            is_panning: if is_panning { 1.0 } else { 0.0 },
            reset_accum: 0,
        };
        let push_bytes = unsafe {
            std::slice::from_raw_parts((&push as *const HudPush).cast::<u8>(), size_of::<HudPush>())
        };

        self.begin_cmd()?;
        unsafe {
            self.device
                .cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipe_hud);
            self.device.cmd_bind_descriptor_sets(
                self.cmd_buf,
                vk::PipelineBindPoint::COMPUTE,
                self.pl_hud,
                0,
                &[self.ds_hud],
                &[],
            );
            self.device.cmd_push_constants(
                self.cmd_buf,
                self.pl_hud,
                vk::ShaderStageFlags::COMPUTE,
                0,
                push_bytes,
            );
            self.device.cmd_dispatch(self.cmd_buf, HUD_W / 16, HUD_H / 8, 1);
        }
        self.submit_and_wait()?;

        if !read_mask {
            return Ok(None);
        }
        let words = unsafe {
            std::slice::from_raw_parts(self.hud_out_buf.ptr.cast::<u32>(), HUD_TILES)
        };
        Ok(Some(words.iter().map(|&w| w != 0).collect()))
    }

    fn try_import_dmabuf(&self, frame: &DmaBufFrame) -> Result<(GpuImage, bool), String> {
        let (vk_fmt, is_y_only, single_plane_only) =
            map_fourcc(frame.drm_fourcc).ok_or_else(|| "unsupported fourcc".to_string())?;
        if frame.drm_modifier == DRM_FORMAT_MOD_INVALID || frame.planes.is_empty() {
            return Err("invalid/opaque DRM modifier".to_string());
        }

        let expected_planes = if single_plane_only {
            1
        } else {
            frame.planes.len()
        };

        // Query supported DRM modifiers & verify exact plane count match cleanly on RADV.
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance
                .get_physical_device_format_properties2(self.phys_device, vk_fmt, &mut fmt_props);
        }
        if mod_list.drm_format_modifier_count == 0 {
            return Err("no DRM modifiers exposed".to_string());
        }
        let mut props_vec =
            vec![vk::DrmFormatModifierPropertiesEXT::default(); mod_list.drm_format_modifier_count as usize];
        let mut mod_list2 = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props_vec);
        let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list2);
        unsafe {
            self.instance
                .get_physical_device_format_properties2(self.phys_device, vk_fmt, &mut fmt_props2);
        }
        let matched = props_vec.iter().find(|p| {
            p.drm_format_modifier == frame.drm_modifier
                && p.drm_format_modifier_plane_count == expected_planes as u32
                && p.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        });
        if matched.is_none() {
            return Err("modifier/plane mismatch in RADV".to_string());
        }

        // Verify all planes share one single BO or import plane 0 (multi-object requires disjoint).
        let layouts: Vec<vk::SubresourceLayout> = frame.planes[..expected_planes]
            .iter()
            .map(|p| vk::SubresourceLayout {
                offset: u64::from(p.offset),
                row_pitch: u64::from(p.stride),
                size: 0,
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();

        let mut ext_mem = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(frame.drm_modifier)
            .plane_layouts(&layouts);
        let img_ci = vk::ImageCreateInfo::default()
            .push_next(&mut ext_mem)
            .push_next(&mut mod_explicit)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_fmt)
            .extent(vk::Extent3D {
                width: frame.width,
                height: frame.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { self.device.create_image(&img_ci, None) }
            .map_err(|e| format!("vkCreateImage(DRM_MOD): {e}"))?;

        let mem_req = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type) = find_memory_type(
            &self.mem_props,
            mem_req.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        ) else {
            unsafe { self.device.destroy_image(image, None) };
            return Err("no compatible memory type for DMA-BUF".to_string());
        };

        let dup_fd = unsafe { libc::dup(frame.planes[0].fd.as_raw_fd()) };
        if dup_fd < 0 {
            unsafe { self.device.destroy_image(image, None) };
            return Err("libc::dup(dma_buf_fd) failed".to_string());
        }

        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dup_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_fd)
            .push_next(&mut dedicated)
            .allocation_size(mem_req.size)
            .memory_type_index(mem_type);

        let mem = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe {
                    libc::close(dup_fd);
                    self.device.destroy_image(image, None);
                }
                return Err(format!("vkAllocateMemory(DMA_BUF) failed: {e}"));
            }
        };

        if let Err(e) = unsafe { self.device.bind_image_memory(image, mem, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(mem, None);
            }
            return Err(format!("vkBindImageMemory: {e}"));
        }

        let view_ci = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk_fmt)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            );
        let view = match unsafe { self.device.create_image_view(&view_ci, None) } {
            Ok(v) => v,
            Err(e) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(mem, None);
                }
                return Err(format!("create_image_view: {e}"));
            }
        };

        Ok((
            GpuImage {
                image,
                mem,
                view,
                initialized: false,
            },
            is_y_only,
        ))
    }

    fn destroy_imported_image(&self, (img, _): (GpuImage, bool)) {
        unsafe {
            self.device.destroy_image_view(img.view, None);
            self.device.destroy_image(img.image, None);
            self.device.free_memory(img.mem, None);
        }
    }

    fn run_thumb_and_flow_vk(
        &mut self,
        src_img: &(GpuImage, bool),
        curr_idx: usize,
        prev_idx: usize,
        crop_uv_min: [f32; 2],
        crop_uv_max: [f32; 2],
    ) -> Result<(), String> {
        let (ref src, is_y_only) = *src_img;
        let src_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(src.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let dst_info = [vk::DescriptorImageInfo::default()
            .image_view(self.thumbs[curr_idx].view)
            .image_layout(vk::ImageLayout::GENERAL)];

        let mut writes = vec![
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_thumb)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&src_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.ds_thumb)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&dst_info),
        ];

        let prev_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[prev_idx].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let curr_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[curr_idx].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let flow_info = [vk::DescriptorBufferInfo::default()
            .buffer(self.flow_out_buf.buf)
            .offset(0)
            .range(vk::WHOLE_SIZE)];

        if self.has_prev {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&prev_info),
            );
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&curr_info),
            );
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&flow_info),
            );
        }
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };

        let push = ThumbPush {
            crop_uv_min,
            crop_uv_max,
            is_y_only: if is_y_only { 1.0 } else { 0.0 },
            _pad: 0.0,
        };
        let push_bytes = unsafe {
            std::slice::from_raw_parts((&push as *const ThumbPush).cast::<u8>(), size_of::<ThumbPush>())
        };

        self.begin_cmd()?;
        unsafe {
            // Transition imported DMA-BUF image + destination thumbnail image into compute layouts.
            let mut barriers = vec![image_barrier(
                src.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::SHADER_READ,
            )];
            if !self.thumbs[curr_idx].initialized {
                barriers.push(image_barrier(
                    self.thumbs[curr_idx].image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_WRITE,
                ));
                self.thumbs[curr_idx].initialized = true;
            }
            self.device.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers,
            );

            self.device
                .cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipe_thumb);
            self.device.cmd_bind_descriptor_sets(
                self.cmd_buf,
                vk::PipelineBindPoint::COMPUTE,
                self.pl_thumb,
                0,
                &[self.ds_thumb],
                &[],
            );
            self.device.cmd_push_constants(
                self.cmd_buf,
                self.pl_thumb,
                vk::ShaderStageFlags::COMPUTE,
                0,
                push_bytes,
            );
            self.device
                .cmd_dispatch(self.cmd_buf, THUMB_W / 16, THUMB_H / 8, 1);

            if self.has_prev {
                let thumb_barrier = [image_barrier(
                    self.thumbs[curr_idx].image,
                    vk::ImageLayout::GENERAL,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                )];
                self.device.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &thumb_barrier,
                );
                self.device
                    .cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipe_flow);
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.pl_flow,
                    0,
                    &[self.ds_flow],
                    &[],
                );
                self.device.cmd_dispatch(self.cmd_buf, 9, 1, 1);
            }
        }
        self.submit_and_wait()
    }

    fn upload_thumb_and_run_flow(&mut self, curr_idx: usize, prev_idx: usize) -> Result<(), String> {
        let prev_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[prev_idx].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let curr_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.thumbs[curr_idx].view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let flow_info = [vk::DescriptorBufferInfo::default()
            .buffer(self.flow_out_buf.buf)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        if self.has_prev {
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&prev_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&curr_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(self.ds_flow)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&flow_info),
            ];
            unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        }

        self.begin_cmd()?;
        unsafe {
            let old_layout = if self.thumbs[curr_idx].initialized {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::UNDEFINED
            };
            let to_dst = [image_barrier(
                self.thumbs[curr_idx].image,
                old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::TRANSFER_WRITE,
            )];
            self.device.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );
            let region = [vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_extent(vk::Extent3D {
                    width: THUMB_W,
                    height: THUMB_H,
                    depth: 1,
                })];
            self.device.cmd_copy_buffer_to_image(
                self.cmd_buf,
                self.fallback_stage_buf.buf,
                self.thumbs[curr_idx].image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            let to_gen = [image_barrier(
                self.thumbs[curr_idx].image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            )];
            self.device.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_gen,
            );
            self.thumbs[curr_idx].initialized = true;

            if self.has_prev {
                self.device
                    .cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipe_flow);
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    self.pl_flow,
                    0,
                    &[self.ds_flow],
                    &[],
                );
                self.device.cmd_dispatch(self.cmd_buf, 9, 1, 1);
            }
        }
        self.submit_and_wait()
    }

    fn begin_cmd(&self) -> Result<(), String> {
        unsafe {
            self.device
                .reset_fences(&[self.fence])
                .map_err(|e| format!("reset_fences: {e}"))?;
            self.device
                .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("reset_command_buffer: {e}"))?;
            let bi = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device
                .begin_command_buffer(self.cmd_buf, &bi)
                .map_err(|e| format!("begin_command_buffer: {e}"))
        }
    }

    fn submit_and_wait(&self) -> Result<(), String> {
        unsafe {
            self.device
                .end_command_buffer(self.cmd_buf)
                .map_err(|e| format!("end_command_buffer: {e}"))?;
            let bufs = [self.cmd_buf];
            let sub = [vk::SubmitInfo::default().command_buffers(&bufs)];
            self.device
                .queue_submit(self.queue, &sub, self.fence)
                .map_err(|e| format!("queue_submit: {e}"))?;
            self.device
                .wait_for_fences(&[self.fence], true, 1_000_000_000)
                .map_err(|e| format!("wait_for_fences: {e}"))
        }
    }
}

impl Drop for GpuVisionAnalyzer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            for img in &self.thumbs {
                self.device.destroy_image_view(img.view, None);
                self.device.destroy_image(img.image, None);
                self.device.free_memory(img.mem, None);
            }
            for buf in [
                &self.flow_out_buf,
                &self.hud_accum_buf,
                &self.hud_out_buf,
                &self.fallback_stage_buf,
            ] {
                self.device.unmap_memory(buf.mem);
                self.device.destroy_buffer(buf.buf, None);
                self.device.free_memory(buf.mem, None);
            }
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_pipeline(self.pipe_hud, None);
            self.device.destroy_pipeline_layout(self.pl_hud, None);
            self.device.destroy_descriptor_set_layout(self.dsl_hud, None);
            self.device.destroy_pipeline(self.pipe_flow, None);
            self.device.destroy_pipeline_layout(self.pl_flow, None);
            self.device.destroy_descriptor_set_layout(self.dsl_flow, None);
            self.device.destroy_pipeline(self.pipe_thumb, None);
            self.device.destroy_pipeline_layout(self.pl_thumb, None);
            self.device.destroy_descriptor_set_layout(self.dsl_thumb, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn image_barrier(
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .image(image)
        .subresource_range(
            vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1),
        )
}

fn create_dsl(
    device: &ash::Device,
    entries: &[(u32, vk::DescriptorType)],
) -> Result<vk::DescriptorSetLayout, String> {
    let bindings: Vec<_> = entries
        .iter()
        .map(|&(b, ty)| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(b)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        })
        .collect();
    let ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    unsafe { device.create_descriptor_set_layout(&ci, None) }
        .map_err(|e| format!("create_descriptor_set_layout: {e}"))
}

fn create_compute_pipeline(
    device: &ash::Device,
    dsl: vk::DescriptorSetLayout,
    spv_bytes: &[u8],
    push_size: u32,
) -> Result<(vk::PipelineLayout, vk::Pipeline), String> {
    let words = bytes_to_words(spv_bytes);
    let sm_ci = vk::ShaderModuleCreateInfo::default().code(&words);
    let sm = unsafe { device.create_shader_module(&sm_ci, None) }
        .map_err(|e| format!("create_shader_module: {e}"))?;

    let dsls = [dsl];
    let pc_ranges = if push_size > 0 {
        vec![vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: push_size,
        }]
    } else {
        Vec::new()
    };
    let pl_ci = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&dsls)
        .push_constant_ranges(&pc_ranges);
    let pl = unsafe { device.create_pipeline_layout(&pl_ci, None) }
        .map_err(|e| format!("create_pipeline_layout: {e}"))?;

    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(sm)
        .name(c"main");
    let cp_ci = [vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(pl)];
    let res = unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &cp_ci, None) };
    unsafe { device.destroy_shader_module(sm, None) };
    let pipes = res.map_err(|(_, e)| format!("create_compute_pipelines: {e}"))?;
    Ok((pl, pipes[0]))
}

fn create_storage_image(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<GpuImage, String> {
    let img_ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let image = unsafe { device.create_image(&img_ci, None) }
        .map_err(|e| format!("create_image(thumb): {e}"))?;
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(mem_props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .ok_or_else(|| "no DEVICE_LOCAL memory".to_string())?;
    let ai = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    let mem = unsafe { device.allocate_memory(&ai, None) }
        .map_err(|e| format!("allocate_memory(thumb): {e}"))?;
    unsafe { device.bind_image_memory(image, mem, 0) }
        .map_err(|e| format!("bind_image_memory: {e}"))?;
    let iv_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(
            vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1),
        );
    let view = unsafe { device.create_image_view(&iv_ci, None) }
        .map_err(|e| format!("create_image_view(thumb): {e}"))?;
    Ok(GpuImage {
        image,
        mem,
        view,
        initialized: false,
    })
}

fn create_mapped_buffer(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size: vk::DeviceSize,
) -> Result<GpuBuffer, String> {
    let ci = vk::BufferCreateInfo::default()
        .size(size)
        .usage(vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buf = unsafe { device.create_buffer(&ci, None) }.map_err(|e| format!("create_buffer: {e}"))?;
    let req = unsafe { device.get_buffer_memory_requirements(buf) };
    let mem_type = find_memory_type(
        mem_props,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .ok_or_else(|| "no HOST_VISIBLE|HOST_COHERENT memory".to_string())?;
    let ai = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    let mem = unsafe { device.allocate_memory(&ai, None) }.map_err(|e| format!("alloc buf: {e}"))?;
    unsafe { device.bind_buffer_memory(buf, mem, 0) }.map_err(|e| format!("bind buf: {e}"))?;
    let ptr = unsafe { device.map_memory(mem, 0, size, vk::MemoryMapFlags::empty()) }
        .map_err(|e| format!("map buf: {e}"))?
        .cast::<u8>();
    Ok(GpuBuffer { buf, mem, ptr })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::vaapi::GbmTestPatternSource;
    use std::path::Path;

    #[test]
    fn gpu_vision_analyzer_tracks_flow_zero_copy_on_rx6750xt() {
        let drm = Path::new("/dev/dri/renderD128");
        if !drm.exists() {
            return;
        }
        let mut src = GbmTestPatternSource::new(drm, 1280, 720).unwrap();
        let mut analyzer = GpuVisionAnalyzer::new(drm).unwrap();

        let f0 = src.next_frame().unwrap();
        let out0 = analyzer.process_frame(&f0, [0.0, 0.0], [1.0, 1.0]).unwrap();
        if !out0.zero_copy_dmabuf {
            let err = analyzer.try_import_dmabuf(&f0).err().unwrap_or_default();
            panic!(
                "expected zero-copy DRM_PRIME import into RADV (mod=0x{:x}, planes={}): {err}",
                f0.drm_modifier,
                f0.planes.len()
            );
        }

        let f1 = src.next_frame().unwrap();
        let out1 = analyzer.process_frame(&f1, [0.0, 0.0], [1.0, 1.0]).unwrap();
        assert!(out1.zero_copy_dmabuf);
        let mask = analyzer.update_hud_mask((0.01, 0.0), true, true).unwrap().unwrap();
        assert_eq!(mask.len(), HUD_TILES);

        // Also validate the DRM_FORMAT_MOD_INVALID -> VAAPI VPP 256x144 fallback path.
        let mut f_opaque = src.next_frame().unwrap();
        f_opaque.drm_modifier = DRM_FORMAT_MOD_INVALID;
        let out_fb = analyzer.process_frame(&f_opaque, [0.0, 0.0], [1.0, 1.0]).unwrap();
        assert!(!out_fb.zero_copy_dmabuf);
    }

    #[test]
    fn gpu_vision_measures_exact_interactive_scene_flow_and_hud() {
        let drm = Path::new("/dev/dri/renderD128");
        if !drm.exists() {
            return;
        }
        use crate::encode::vaapi::GbmInteractiveSceneSource;
        use crate::input_rx::HostRightStickShared;
        use cellwarp_protocol::camera_cal::compute_median_flow_and_coherence;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Instant;

        let stick = Arc::new(HostRightStickShared::new(Instant::now()));
        let freeze = Arc::new(AtomicBool::new(false));
        let mut src = GbmInteractiveSceneSource::new(
            drm,
            1488,
            848,
            1280,
            720,
            stick.clone(),
            Some(freeze.clone()),
        )
        .unwrap();
        let mut analyzer = GpuVisionAnalyzer::new(drm).unwrap();
        let crop_min = [104.0 / 1488.0, 64.0 / 848.0];
        let crop_max = [1.0 - crop_min[0], 1.0 - crop_min[1]];

        // Step cleanly at +16384 right stick (50% deflection => 0.375 UV/s).
        stick.record(16_384, 0);
        for i in 0..16 {
            std::thread::sleep(std::time::Duration::from_millis(16));
            let f = src.next_frame().unwrap();
            let out = analyzer.process_frame(&f, crop_min, crop_max).unwrap();
            let (mx, my, coh) = compute_median_flow_and_coherence(&out.grid_flows_uv);
            let _ = analyzer.update_hud_mask((mx, my), mx.abs() > 0.002, false);
            if i == 10 {
                assert!(out.zero_copy_dmabuf);
                assert!(coh >= 0.65, "expected high optical-flow coherence, got {coh}");
                assert!(mx < -0.002 && my.abs() < 0.003, "expected left world flow, got ({mx}, {my})");
            }
        }
        let mask = analyzer.update_hud_mask((-0.0075, 0.0), true, true).unwrap().unwrap();
        let count_rect = |x0: usize, x1: usize, y0: usize, y1: usize| -> usize {
            let mut c = 0;
            for y in y0..y1 {
                for x in x0..x1 {
                    if mask[y * 128 + x] {
                        c += 1;
                    }
                }
            }
            c
        };
        let tl = count_rect(2, 28, 1, 16);
        let tr = count_rect(100, 125, 1, 14);
        let sub = count_rect(28, 100, 58, 70);
        let clean_bg = count_rect(20, 48, 22, 34);
        assert!(tl > 0 && tr > 0 && sub > 100, "expected static HUD detections: tl={tl} tr={tr} sub={sub}");
        assert_eq!(clean_bg, 0, "expected moving background tiles to stay unmasked");
    }
}
