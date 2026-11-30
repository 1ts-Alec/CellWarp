//! Linux hardware VAAPI video decoder and Vulkan (`ash` + `winit`) window viewer.

#[cfg(target_os = "linux")]
pub mod audio;
#[cfg(target_os = "linux")]
pub mod decode;
#[cfg(target_os = "linux")]
pub mod gamepad;
#[cfg(target_os = "linux")]
pub mod render;
