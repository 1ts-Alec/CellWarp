//! Host-side zero-copy GPU optical flow & static HUD mask analysis.
//!
//! Imports `DMA-BUF` frames directly into headless Vulkan Compute (`ash`) on
//! `/dev/dri/renderD128` via `VK_EXT_external_memory_dma_buf` +
//! `VK_EXT_image_drm_format_modifier` (with a lightweight VAAPI VPP `256x144`
//! thumbnail fallback when opaque/invalid modifiers are encountered).

pub mod gpu_analyzer;

pub use gpu_analyzer::{FrameVisionOutput, GpuVisionAnalyzer};
