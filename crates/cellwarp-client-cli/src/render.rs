//! Vulkan (`ash`) + `winit` hardware presentation window ready for Phase 4's
//! 120 Hz right-stick UV reprojection and HUD masking shaders.

use std::ffi::CStr;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use ash::khr::{surface, swapchain, wayland_surface, xcb_surface, xlib_surface};
use ash::vk;
use cellwarp_client::{
    ClientError, ClientWarpController, DecodedFrame, DecodedFrameData, InputRingBuffer,
    VideoRenderError, VideoRenderer, WarpRenderParams,
};
use cellwarp_protocol::video::{VideoStreamConfig, WarpStreamConfig};
use cellwarp_protocol::wire::{DownlinkHudMaskHeader, DownlinkWarpTelemetryDatagram};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use tracing::{debug, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId};

const VERT_SPV_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.vert.spv"));
const FRAG_SPV_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.frag.spv"));

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct WarpPushConstants {
    h_col0: [f32; 4],
    h_col1: [f32; 4],
    h_col2: [f32; 4],
    overscan_min: [f32; 2],
    overscan_max: [f32; 2],
    hud_mask_enabled: f32,
    _pad: f32,
}

impl From<WarpRenderParams> for WarpPushConstants {
    fn from(p: WarpRenderParams) -> Self {
        Self {
            h_col0: p.inv_homography_cols[0],
            h_col1: p.inv_homography_cols[1],
            h_col2: p.inv_homography_cols[2],
            overscan_min: p.overscan_min_uv,
            overscan_max: p.overscan_max_uv,
            hud_mask_enabled: p.hud_mask_enabled,
            _pad: 0.0,
        }
    }
}

/// Thread-safe size-1 decoded frame slot & Phase 4 warp state waking the 120 Hz `winit` loop.
pub struct VulkanFrameMailbox {
    latest: Mutex<Option<DecodedFrame>>,
    warp_ctrl: Mutex<ClientWarpController>,
    input_ring: Mutex<Option<(Arc<Mutex<InputRingBuffer>>, Instant)>>,
    proxy: EventLoopProxy<()>,
    closed: AtomicBool,
    warp_ticks: AtomicU32,
    last_uv_shift: Mutex<[f32; 2]>,
}

impl VulkanFrameMailbox {
    fn new(proxy: EventLoopProxy<()>) -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            warp_ctrl: Mutex::new(ClientWarpController::new()),
            input_ring: Mutex::new(None),
            proxy,
            closed: AtomicBool::new(false),
            warp_ticks: AtomicU32::new(0),
            last_uv_shift: Mutex::new([0.0, 0.0]),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// [`VideoRenderer`] handle forwarding decoded frames and Phase 4 telemetry to the 120 Hz Vulkan viewer.
pub struct VulkanWindowSink {
    mailbox: Arc<VulkanFrameMailbox>,
}

impl VulkanWindowSink {
    pub fn is_closed(&self) -> bool {
        self.mailbox.is_closed()
    }

    pub fn attach_warp_sources(
        &self,
        ring: Arc<Mutex<InputRingBuffer>>,
        start: Instant,
        warp_cfg: &WarpStreamConfig,
        video_cfg: &VideoStreamConfig,
    ) {
        if let Ok(mut guard) = self.mailbox.input_ring.lock() {
            *guard = Some((ring, start));
        }
        if let Ok(mut w) = self.mailbox.warp_ctrl.lock() {
            w.configure(warp_cfg, video_cfg);
        }
    }

    pub fn on_warp_telemetry(&self, msg: &DownlinkWarpTelemetryDatagram) {
        if let Ok(mut w) = self.mailbox.warp_ctrl.lock() {
            w.on_warp_telemetry(msg);
        }
    }

    pub fn on_hud_mask_datagram(
        &self,
        hdr: &DownlinkHudMaskHeader,
        payload: &[u8],
    ) -> Result<(), ClientError> {
        let mut w = self
            .mailbox
            .warp_ctrl
            .lock()
            .expect("warp_ctrl mutex poisoned");
        w.on_hud_mask_datagram(hdr, payload)
    }

    /// Take accumulated reprojection ticks since last query and the latest UV shift.
    pub fn take_warp_snapshot(&self) -> (u32, [f32; 2]) {
        let ticks = self.mailbox.warp_ticks.swap(0, Ordering::AcqRel);
        let uv = *self
            .mailbox
            .last_uv_shift
            .lock()
            .expect("last_uv_shift mutex");
        (ticks, uv)
    }
}

impl VideoRenderer for VulkanWindowSink {
    fn present(&mut self, frame: &DecodedFrame) -> Result<(), VideoRenderError> {
        if self.mailbox.is_closed() {
            return Err(VideoRenderError::Present("viewer window closed".to_string()));
        }
        {
            let mut guard = self.mailbox.latest.lock().expect("frame slot poisoned");
            *guard = Some(frame.clone());
        }
        let _ = self.mailbox.proxy.send_event(());
        Ok(())
    }
}

fn bytes_to_spirv_words(bytes: &[u8]) -> Vec<u32> {
    assert!(bytes.len().is_multiple_of(4), "SPIR-V must be 4-byte aligned");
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

struct SwapchainState {
    handle: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
}

struct TextureState {
    width: u32,
    height: u32,
    image: vk::Image,
    image_mem: vk::DeviceMemory,
    image_view: vk::ImageView,
    staging_buf: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    staging_ptr: *mut u8,
    staging_size: vk::DeviceSize,
    layout_initialized: bool,
}

struct VulkanRenderer {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_loader: surface::Instance,
    surface: vk::SurfaceKHR,
    phys_device: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_loader: swapchain::Device,
    render_pass: vk::RenderPass,
    desc_set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
    sampler: vk::Sampler,
    hud_sampler: vk::Sampler,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    sem_img_avail: vk::Semaphore,
    sem_render_done: vk::Semaphore,
    fence_in_flight: vk::Fence,
    swapchain: Option<SwapchainState>,
    texture: Option<TextureState>,
    hud_texture: Option<TextureState>,
    active_ack_seq: u32,
}

impl VulkanRenderer {
    fn new(window: &Window) -> Result<Self, VideoRenderError> {
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| VideoRenderError::Init(format!("failed loading Vulkan library: {e}")))?;

        let raw_display = window
            .display_handle()
            .map_err(|e| VideoRenderError::Init(format!("display_handle error: {e}")))?
            .as_raw();
        let raw_window = window
            .window_handle()
            .map_err(|e| VideoRenderError::Init(format!("window_handle error: {e}")))?
            .as_raw();

        let platform_ext: &CStr = match raw_display {
            RawDisplayHandle::Wayland(_) => wayland_surface::NAME,
            RawDisplayHandle::Xlib(_) => xlib_surface::NAME,
            RawDisplayHandle::Xcb(_) => xcb_surface::NAME,
            other => {
                return Err(VideoRenderError::Init(format!(
                    "unsupported display handle: {other:?}"
                )));
            }
        };

        let instance_exts = [surface::NAME.as_ptr(), platform_ext.as_ptr()];
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"CellWarp")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"CellWarp")
            .api_version(vk::API_VERSION_1_2);

        let instance_ci = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&instance_exts);

        let instance = unsafe { entry.create_instance(&instance_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("vkCreateInstance: {e}")))?;

        let surface_loader = surface::Instance::new(&entry, &instance);
        let vk_surface = unsafe {
            match (raw_display, raw_window) {
                (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => {
                    let wl = wayland_surface::Instance::new(&entry, &instance);
                    let ci = vk::WaylandSurfaceCreateInfoKHR::default()
                        .display(d.display.as_ptr().cast())
                        .surface(w.surface.as_ptr().cast());
                    wl.create_wayland_surface(&ci, None)
                }
                (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w)) => {
                    let xl = xlib_surface::Instance::new(&entry, &instance);
                    let dpy = d.display.map(|p| p.as_ptr()).unwrap_or(ptr::null_mut());
                    let ci = vk::XlibSurfaceCreateInfoKHR::default()
                        .dpy(dpy.cast())
                        .window(w.window);
                    xl.create_xlib_surface(&ci, None)
                }
                (RawDisplayHandle::Xcb(d), RawWindowHandle::Xcb(w)) => {
                    let xcb = xcb_surface::Instance::new(&entry, &instance);
                    let conn = d.connection.map(|p| p.as_ptr()).unwrap_or(ptr::null_mut());
                    let ci = vk::XcbSurfaceCreateInfoKHR::default()
                        .connection(conn.cast())
                        .window(w.window.get());
                    xcb.create_xcb_surface(&ci, None)
                }
                _ => {
                    return Err(VideoRenderError::Init(
                        "mismatched display/window handle pair".to_string(),
                    ));
                }
            }
        }
        .map_err(|e| VideoRenderError::Init(format!("create Vulkan surface: {e}")))?;

        let pdevs = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| VideoRenderError::Init(format!("enumerate_physical_devices: {e}")))?;
        let (phys_device, queue_family) = pdevs
            .into_iter()
            .find_map(|pd| {
                let qfs = unsafe { instance.get_physical_device_queue_family_properties(pd) };
                qfs.iter().enumerate().find_map(|(idx, props)| {
                    let supports_gfx = props.queue_flags.contains(vk::QueueFlags::GRAPHICS);
                    let supports_present = unsafe {
                        surface_loader
                            .get_physical_device_surface_support(pd, idx as u32, vk_surface)
                            .unwrap_or(false)
                    };
                    if supports_gfx && supports_present {
                        Some((pd, idx as u32))
                    } else {
                        None
                    }
                })
            })
            .ok_or_else(|| VideoRenderError::Init("no Vulkan GPU with graphics+present".to_string()))?;

        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys_device) };
        let queue_priorities = [1.0f32];
        let queue_ci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&queue_priorities)];
        let device_exts = [swapchain::NAME.as_ptr()];
        let device_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_ci)
            .enabled_extension_names(&device_exts);
        let device = unsafe { instance.create_device(phys_device, &device_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("vkCreateDevice: {e}")))?;
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let swapchain_loader = swapchain::Device::new(&instance, &device);

        let formats = unsafe {
            surface_loader.get_physical_device_surface_formats(phys_device, vk_surface)
        }
        .map_err(|e| VideoRenderError::Init(format!("surface formats: {e}")))?;
        let surface_fmt = formats
            .iter()
            .copied()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM || f.format == vk::Format::R8G8B8A8_UNORM)
            .unwrap_or(formats[0]);

        let attachment = [vk::AttachmentDescription::default()
            .format(surface_fmt.format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
        let color_ref = [vk::AttachmentReference::default()
            .attachment(0)
            .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref)];
        let rp_ci = vk::RenderPassCreateInfo::default()
            .attachments(&attachment)
            .subpasses(&subpass);
        let render_pass = unsafe { device.create_render_pass(&rp_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_render_pass: {e}")))?;

        let dsl_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_bindings);
        let desc_set_layout = unsafe { device.create_descriptor_set_layout(&dsl_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_descriptor_set_layout: {e}")))?;

        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(2)];
        let pool_ci = vk::DescriptorPoolCreateInfo::default()
            .pool_sizes(&pool_sizes)
            .max_sets(1);
        let desc_pool = unsafe { device.create_descriptor_pool(&pool_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_descriptor_pool: {e}")))?;
        let layouts = [desc_set_layout];
        let alloc_ci = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(desc_pool)
            .set_layouts(&layouts);
        let desc_set = unsafe { device.allocate_descriptor_sets(&alloc_ci) }
            .map_err(|e| VideoRenderError::Init(format!("allocate_descriptor_sets: {e}")))?[0];

        let sampler_ci = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        let sampler = unsafe { device.create_sampler(&sampler_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_sampler: {e}")))?;

        // Near-neighbor sampler prevents blurry 1-tile semi-warped halos around static HUD edges.
        let hud_sampler_ci = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::NEAREST)
            .min_filter(vk::Filter::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        let hud_sampler = unsafe { device.create_sampler(&hud_sampler_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_sampler(hud): {e}")))?;

        let pc_range = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(size_of::<WarpPushConstants>() as u32)];
        let pl_ci = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&layouts)
            .push_constant_ranges(&pc_range);
        let pipeline_layout = unsafe { device.create_pipeline_layout(&pl_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_pipeline_layout: {e}")))?;

        let vert_words = bytes_to_spirv_words(VERT_SPV_BYTES);
        let frag_words = bytes_to_spirv_words(FRAG_SPV_BYTES);
        let vert_mod = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vert_words), None)
        }
        .map_err(|e| VideoRenderError::Init(format!("vert shader module: {e}")))?;
        let frag_mod = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&frag_words), None)
        }
        .map_err(|e| VideoRenderError::Init(format!("frag shader module: {e}")))?;

        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert_mod)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag_mod)
                .name(c"main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let msaa = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dyn_ci = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);

        let gp_ci = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&msaa)
            .color_blend_state(&blend)
            .dynamic_state(&dyn_ci)
            .layout(pipeline_layout)
            .render_pass(render_pass)
            .subpass(0)];

        let pipeline = unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &gp_ci, None) }
            .map_err(|(_, e)| VideoRenderError::Init(format!("create_graphics_pipelines: {e}")))?[0];

        unsafe {
            device.destroy_shader_module(vert_mod, None);
            device.destroy_shader_module(frag_mod, None);
        }

        let cp_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&cp_ci, None) }
            .map_err(|e| VideoRenderError::Init(format!("create_command_pool: {e}")))?;
        let cmd_buf = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|e| VideoRenderError::Init(format!("allocate_command_buffers: {e}")))?[0];

        let sem_img_avail = unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
            .map_err(|e| VideoRenderError::Init(format!("create_semaphore: {e}")))?;
        let sem_render_done = unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
            .map_err(|e| VideoRenderError::Init(format!("create_semaphore: {e}")))?;
        let fence_in_flight = unsafe {
            device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )
        }
        .map_err(|e| VideoRenderError::Init(format!("create_fence: {e}")))?;

        let mut renderer = Self {
            _entry: entry,
            instance,
            surface_loader,
            surface: vk_surface,
            phys_device,
            mem_props,
            device,
            queue,
            swapchain_loader,
            render_pass,
            desc_set_layout,
            desc_pool,
            desc_set,
            sampler,
            hud_sampler,
            pipeline_layout,
            pipeline,
            cmd_pool,
            cmd_buf,
            sem_img_avail,
            sem_render_done,
            fence_in_flight,
            swapchain: None,
            texture: None,
            hud_texture: None,
            active_ack_seq: 0,
        };

        let sz = window.inner_size();
        renderer.recreate_swapchain(sz.width.max(1), sz.height.max(1))?;
        renderer.ensure_texture(1280, 720)?;
        renderer.ensure_hud_texture(128, 72)?;
        info!("initialized 120 Hz Phase 4 Vulkan warp renderer");
        Ok(renderer)
    }

    fn destroy_swapchain(&mut self) {
        if let Some(sc) = self.swapchain.take() {
            unsafe {
                for fb in sc.framebuffers {
                    self.device.destroy_framebuffer(fb, None);
                }
                for iv in sc.views {
                    self.device.destroy_image_view(iv, None);
                }
                self.swapchain_loader.destroy_swapchain(sc.handle, None);
            }
        }
    }

    fn recreate_swapchain(&mut self, width: u32, height: u32) -> Result<(), VideoRenderError> {
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_swapchain();

        let caps = unsafe {
            self.surface_loader
                .get_physical_device_surface_capabilities(self.phys_device, self.surface)
        }
        .map_err(|e| VideoRenderError::Present(format!("surface caps: {e}")))?;

        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: width.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                height: height.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
            }
        };
        if extent.width == 0 || extent.height == 0 {
            return Ok(());
        }

        let formats = unsafe {
            self.surface_loader
                .get_physical_device_surface_formats(self.phys_device, self.surface)
        }
        .map_err(|e| VideoRenderError::Present(format!("surface formats: {e}")))?;
        let surface_fmt = formats
            .iter()
            .copied()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM || f.format == vk::Format::R8G8B8A8_UNORM)
            .unwrap_or(formats[0]);

        let present_modes = unsafe {
            self.surface_loader
                .get_physical_device_surface_present_modes(self.phys_device, self.surface)
        }
        .map_err(|e| VideoRenderError::Present(format!("present modes: {e}")))?;
        let present_mode = if present_modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else {
            vk::PresentModeKHR::FIFO
        };

        let image_count = (caps.min_image_count + 1).min(if caps.max_image_count == 0 {
            u32::MAX
        } else {
            caps.max_image_count
        });

        let sc_ci = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(image_count)
            .image_color_space(surface_fmt.color_space)
            .image_format(surface_fmt.format)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true);

        let handle = unsafe { self.swapchain_loader.create_swapchain(&sc_ci, None) }
            .map_err(|e| VideoRenderError::Present(format!("create_swapchain: {e}")))?;
        let images = unsafe { self.swapchain_loader.get_swapchain_images(handle) }
            .map_err(|e| VideoRenderError::Present(format!("get_swapchain_images: {e}")))?;

        let mut views = Vec::with_capacity(images.len());
        let mut framebuffers = Vec::with_capacity(images.len());
        for &img in &images {
            let iv = unsafe {
                self.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(surface_fmt.format)
                        .subresource_range(
                            vk::ImageSubresourceRange::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .level_count(1)
                                .layer_count(1),
                        ),
                    None,
                )
            }
            .map_err(|e| VideoRenderError::Present(format!("create_image_view: {e}")))?;
            views.push(iv);

            let att = [iv];
            let fb = unsafe {
                self.device.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.render_pass)
                        .attachments(&att)
                        .width(extent.width)
                        .height(extent.height)
                        .layers(1),
                    None,
                )
            }
            .map_err(|e| VideoRenderError::Present(format!("create_framebuffer: {e}")))?;
            framebuffers.push(fb);
        }

        self.swapchain = Some(SwapchainState {
            handle,
            format: surface_fmt.format,
            extent,
            images,
            views,
            framebuffers,
        });
        let _ = (self.swapchain.as_ref().map(|s| (s.format, s.images.len())),);
        Ok(())
    }

    fn destroy_tex_slot(&self, slot: &mut Option<TextureState>) {
        if let Some(tex) = slot.take() {
            unsafe {
                self.device.unmap_memory(tex.staging_mem);
                self.device.destroy_buffer(tex.staging_buf, None);
                self.device.free_memory(tex.staging_mem, None);
                self.device.destroy_image_view(tex.image_view, None);
                self.device.destroy_image(tex.image, None);
                self.device.free_memory(tex.image_mem, None);
            }
        }
    }

    fn destroy_texture(&mut self) {
        let mut t = self.texture.take();
        self.destroy_tex_slot(&mut t);
        let mut h = self.hud_texture.take();
        self.destroy_tex_slot(&mut h);
    }

    fn ensure_texture(&mut self, width: u32, height: u32) -> Result<(), VideoRenderError> {
        if let Some(tex) = &self.texture {
            if tex.width == width && tex.height == height {
                return Ok(());
            }
        }
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        let mut old = self.texture.take();
        self.destroy_tex_slot(&mut old);
        let tex = self.create_texture_resource(
            width,
            height,
            vk::Format::R8G8B8A8_UNORM,
            4,
            0,
            self.sampler,
        )?;
        self.texture = Some(tex);
        Ok(())
    }

    fn ensure_hud_texture(&mut self, width: u32, height: u32) -> Result<(), VideoRenderError> {
        if let Some(tex) = &self.hud_texture {
            if tex.width == width && tex.height == height {
                return Ok(());
            }
        }
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        let mut old = self.hud_texture.take();
        self.destroy_tex_slot(&mut old);
        let tex = self.create_texture_resource(
            width,
            height,
            vk::Format::R8_UNORM,
            1,
            1,
            self.hud_sampler,
        )?;
        self.hud_texture = Some(tex);
        Ok(())
    }

    fn create_texture_resource(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
        bpp: u32,
        binding: u32,
        sampler: vk::Sampler,
    ) -> Result<TextureState, VideoRenderError> {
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
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { self.device.create_image(&img_ci, None) }
            .map_err(|e| VideoRenderError::Present(format!("create_image: {e}")))?;
        let img_reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let img_mem_type = find_memory_type(
            &self.mem_props,
            img_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .ok_or_else(|| VideoRenderError::Present("no DEVICE_LOCAL memory for image".to_string()))?;
        let image_mem = unsafe {
            self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(img_reqs.size)
                    .memory_type_index(img_mem_type),
                None,
            )
        }
        .map_err(|e| VideoRenderError::Present(format!("allocate_memory(image): {e}")))?;
        unsafe {
            self.device
                .bind_image_memory(image, image_mem, 0)
                .map_err(|e| VideoRenderError::Present(format!("bind_image_memory: {e}")))?;
        }
        let image_view = unsafe {
            self.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(
                        vk::ImageSubresourceRange::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .level_count(1)
                            .layer_count(1),
                    ),
                None,
            )
        }
        .map_err(|e| VideoRenderError::Present(format!("create_image_view(tex): {e}")))?;

        let staging_size = vk::DeviceSize::from(width) * vk::DeviceSize::from(height) * vk::DeviceSize::from(bpp);
        let buf_ci = vk::BufferCreateInfo::default()
            .size(staging_size)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC);
        let staging_buf = unsafe { self.device.create_buffer(&buf_ci, None) }
            .map_err(|e| VideoRenderError::Present(format!("create_buffer(staging): {e}")))?;
        let buf_reqs = unsafe { self.device.get_buffer_memory_requirements(staging_buf) };
        let buf_mem_type = find_memory_type(
            &self.mem_props,
            buf_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .ok_or_else(|| VideoRenderError::Present("no HOST_VISIBLE memory for staging".to_string()))?;
        let staging_mem = unsafe {
            self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(buf_reqs.size)
                    .memory_type_index(buf_mem_type),
                None,
            )
        }
        .map_err(|e| VideoRenderError::Present(format!("allocate_memory(staging): {e}")))?;
        unsafe {
            self.device
                .bind_buffer_memory(staging_buf, staging_mem, 0)
                .map_err(|e| VideoRenderError::Present(format!("bind_buffer_memory: {e}")))?;
        }
        let staging_ptr = unsafe {
            self.device
                .map_memory(staging_mem, 0, staging_size, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| VideoRenderError::Present(format!("map_memory: {e}")))?
        .cast::<u8>();

        unsafe {
            ptr::write_bytes(staging_ptr, 0, staging_size as usize);
        }

        let img_info = [vk::DescriptorImageInfo::default()
            .sampler(sampler)
            .image_view(image_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(self.desc_set)
            .dst_binding(binding)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&img_info)];
        unsafe {
            self.device.update_descriptor_sets(&write, &[]);
        }

        Ok(TextureState {
            width,
            height,
            image,
            image_mem,
            image_view,
            staging_buf,
            staging_mem,
            staging_ptr,
            staging_size,
            layout_initialized: false,
        })
    }

    fn record_texture_upload(device: &ash::Device, cmd_buf: vk::CommandBuffer, tex: &mut TextureState) {
        let old_layout = if tex.layout_initialized {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        } else {
            vk::ImageLayout::UNDEFINED
        };
        let to_dst = [vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(old_layout)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(tex.image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )];
        unsafe {
            device.cmd_pipeline_barrier(
                cmd_buf,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );
        }

        let region = [vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D {
                width: tex.width,
                height: tex.height,
                depth: 1,
            })];
        unsafe {
            device.cmd_copy_buffer_to_image(
                cmd_buf,
                tex.staging_buf,
                tex.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
        }

        let to_shader = [vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(tex.image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )];
        unsafe {
            device.cmd_pipeline_barrier(
                cmd_buf,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_shader,
            );
        }
        tex.layout_initialized = true;
    }

    fn render_frame(
        &mut self,
        pending: Option<DecodedFrame>,
        dirty_hud: Option<(u8, u8, Vec<u8>)>,
        warp_params: WarpRenderParams,
        window: &Window,
    ) -> Result<(), VideoRenderError> {
        if let Some(ref f) = pending {
            self.ensure_texture(f.meta.width.max(1), f.meta.height.max(1))?;
            self.active_ack_seq = f.meta.ack_input_seq;
        }
        if let Some((gw, gh, _)) = &dirty_hud {
            self.ensure_hud_texture(u32::from(*gw).max(1), u32::from(*gh).max(1))?;
        }

        let Some(sc) = self.swapchain.as_ref() else {
            return Ok(());
        };
        if sc.extent.width == 0 || sc.extent.height == 0 {
            return Ok(());
        }

        unsafe {
            self.device
                .wait_for_fences(&[self.fence_in_flight], true, u64::MAX)
                .map_err(|e| VideoRenderError::Present(format!("wait_for_fences: {e}")))?;
        }

        let acquire = unsafe {
            self.swapchain_loader.acquire_next_image(
                sc.handle,
                u64::MAX,
                self.sem_img_avail,
                vk::Fence::null(),
            )
        };
        let (img_idx, _suboptimal) = match acquire {
            Ok(v) => v,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                let sz = window.inner_size();
                return self.recreate_swapchain(sz.width.max(1), sz.height.max(1));
            }
            Err(e) => return Err(VideoRenderError::Present(format!("acquire_next_image: {e}"))),
        };

        unsafe {
            self.device
                .reset_fences(&[self.fence_in_flight])
                .map_err(|e| VideoRenderError::Present(format!("reset_fences: {e}")))?;
            self.device
                .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                .map_err(|e| VideoRenderError::Present(format!("reset_command_buffer: {e}")))?;
            self.device
                .begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|e| VideoRenderError::Present(format!("begin_command_buffer: {e}")))?;
        }

        if let Some(tex) = self.texture.as_mut() {
            let mut should_upload = !tex.layout_initialized;
            if let Some(ref frame) = pending {
                if let DecodedFrameData::Rgba8(ref rgba) = frame.data {
                    let copy_len = rgba.len().min(tex.staging_size as usize);
                    unsafe {
                        ptr::copy_nonoverlapping(rgba.as_ptr(), tex.staging_ptr, copy_len);
                    }
                    should_upload = true;
                }
            }
            if should_upload {
                Self::record_texture_upload(&self.device, self.cmd_buf, tex);
            }
        }

        if let Some(htex) = self.hud_texture.as_mut() {
            let mut should_upload = !htex.layout_initialized;
            if let Some((_, _, ref bytes)) = dirty_hud {
                let copy_len = bytes.len().min(htex.staging_size as usize);
                unsafe {
                    ptr::copy_nonoverlapping(bytes.as_ptr(), htex.staging_ptr, copy_len);
                }
                should_upload = true;
            }
            if should_upload {
                Self::record_texture_upload(&self.device, self.cmd_buf, htex);
            }
        }

        let sc = self.swapchain.as_ref().unwrap();
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];
        let rp_begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(sc.framebuffers[img_idx as usize])
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: sc.extent,
            })
            .clear_values(&clear);

        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: sc.extent.width as f32,
            height: sc.extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissor = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: sc.extent,
        }];
        let pc = WarpPushConstants::from(warp_params);
        let pc_bytes = unsafe {
            std::slice::from_raw_parts((&pc as *const WarpPushConstants).cast::<u8>(), size_of::<WarpPushConstants>())
        };

        unsafe {
            self.device
                .cmd_begin_render_pass(self.cmd_buf, &rp_begin, vk::SubpassContents::INLINE);
            self.device
                .cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            self.device.cmd_set_viewport(self.cmd_buf, 0, &viewport);
            self.device.cmd_set_scissor(self.cmd_buf, 0, &scissor);
            self.device.cmd_bind_descriptor_sets(
                self.cmd_buf,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.desc_set],
                &[],
            );
            self.device.cmd_push_constants(
                self.cmd_buf,
                self.pipeline_layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                pc_bytes,
            );
            self.device.cmd_draw(self.cmd_buf, 3, 1, 0, 0);
            self.device.cmd_end_render_pass(self.cmd_buf);
            self.device
                .end_command_buffer(self.cmd_buf)
                .map_err(|e| VideoRenderError::Present(format!("end_command_buffer: {e}")))?;
        }

        let wait_sems = [self.sem_img_avail];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let cmd_bufs = [self.cmd_buf];
        let sig_sems = [self.sem_render_done];
        let submit = [vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&cmd_bufs)
            .signal_semaphores(&sig_sems)];
        unsafe {
            self.device
                .queue_submit(self.queue, &submit, self.fence_in_flight)
                .map_err(|e| VideoRenderError::Present(format!("queue_submit: {e}")))?;
        }

        let swapchains = [sc.handle];
        let image_indices = [img_idx];
        let present_ci = vk::PresentInfoKHR::default()
            .wait_semaphores(&sig_sems)
            .swapchains(&swapchains)
            .image_indices(&image_indices);
        let present_res = unsafe { self.swapchain_loader.queue_present(self.queue, &present_ci) };
        match present_res {
            Ok(false) => {}
            Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                let sz = window.inner_size();
                self.recreate_swapchain(sz.width.max(1), sz.height.max(1))?;
            }
            Err(e) => {
                return Err(VideoRenderError::Present(format!("queue_present: {e}")));
            }
        }

        Ok(())
    }
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.destroy_texture();
            self.destroy_swapchain();
            self.device.destroy_fence(self.fence_in_flight, None);
            self.device.destroy_semaphore(self.sem_render_done, None);
            self.device.destroy_semaphore(self.sem_img_avail, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_sampler(self.hud_sampler, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.desc_set_layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

struct ViewerApp {
    initial_width: u32,
    initial_height: u32,
    mailbox: Arc<VulkanFrameMailbox>,
    window: Option<Window>,
    renderer: Option<VulkanRenderer>,
    next_refresh_at: Instant,
}

impl ApplicationHandler<()> for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("CellWarp Stream (120 Hz Warp)")
            .with_inner_size(LogicalSize::new(self.initial_width, self.initial_height));
        match event_loop.create_window(attrs) {
            Ok(win) => match VulkanRenderer::new(&win) {
                Ok(vk) => {
                    self.renderer = Some(vk);
                    self.window = Some(win);
                    self.next_refresh_at = Instant::now();
                }
                Err(e) => {
                    warn!("failed initializing Vulkan renderer: {e}");
                    self.mailbox.closed.store(true, Ordering::Release);
                    event_loop.exit();
                }
            },
            Err(e) => {
                warn!("failed creating window: {e}");
                self.mailbox.closed.store(true, Ordering::Release);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _: ()) {
        if self.mailbox.is_closed() {
            event_loop.exit();
            return;
        }
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.mailbox.is_closed() {
            event_loop.exit();
            return;
        }
        if let Some(win) = &self.window {
            let period = Duration::from_micros(8_333);
            let now = Instant::now();
            if now >= self.next_refresh_at {
                win.request_redraw();
                self.next_refresh_at = (self.next_refresh_at + period).max(now + Duration::from_micros(1_000));
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_refresh_at));
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.mailbox.closed.store(true, Ordering::Release);
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(vk) = &mut self.renderer {
                    if let Err(e) = vk.recreate_swapchain(size.width.max(1), size.height.max(1)) {
                        debug!("swapchain resize error: {e}");
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let pending = self.mailbox.latest.lock().expect("frame slot poisoned").take();
                if let (Some(vk), Some(win)) = (&mut self.renderer, &self.window) {
                    let ack_seq = pending
                        .as_ref()
                        .map(|f| f.meta.ack_input_seq)
                        .unwrap_or(vk.active_ack_seq);
                    let (dirty_hud, warp_params) = {
                        let ring_guard = self.mailbox.input_ring.lock().expect("ring slot poisoned");
                        let mut warp = self.mailbox.warp_ctrl.lock().expect("warp_ctrl poisoned");
                        let dirty = warp.take_dirty_hud_mask();
                        let params = if let Some((ref ring, start)) = *ring_guard {
                            let r = ring.lock().expect("ring mutex poisoned");
                            warp.compute_reprojection(&r, ack_seq, start.elapsed().as_micros() as u32)
                        } else {
                            WarpRenderParams::default()
                        };
                        (dirty, params)
                    };
                    self.mailbox.warp_ticks.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut uv) = self.mailbox.last_uv_shift.lock() {
                        *uv = warp_params.uv_shift;
                    }
                    if let Err(e) = vk.render_frame(pending, dirty_hud, warp_params, win) {
                        warn!("Vulkan render error: {e}");
                    }
                }
            }
            _ => {}
        }
    }
}

/// Run the 120 Hz `winit` + Vulkan presentation loop on the current (main) thread,
/// invoking `start_worker` with a [`VulkanWindowSink`] handle for the background
/// network/decoder thread.
pub fn run_vulkan_viewer<F>(
    initial_width: u32,
    initial_height: u32,
    start_worker: F,
) -> anyhow::Result<()>
where
    F: FnOnce(VulkanWindowSink) + Send + 'static,
{
    let event_loop = EventLoop::<()>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mailbox = VulkanFrameMailbox::new(proxy.clone());
    let sink = VulkanWindowSink {
        mailbox: mailbox.clone(),
    };

    let worker_mailbox = mailbox.clone();
    let worker_handle = std::thread::Builder::new()
        .name("cellwarp-client-net".to_string())
        .spawn(move || {
            start_worker(sink);
            worker_mailbox.closed.store(true, Ordering::Release);
            let _ = proxy.send_event(());
        })?;

    let mut app = ViewerApp {
        initial_width,
        initial_height,
        mailbox: mailbox.clone(),
        window: None,
        renderer: None,
        next_refresh_at: Instant::now(),
    };
    event_loop.run_app(&mut app)?;

    mailbox.closed.store(true, Ordering::Release);
    let _ = worker_handle.join();
    Ok(())
}
