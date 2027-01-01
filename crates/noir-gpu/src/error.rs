use super::types::TextureFormat;
use ash::vk;
use std::fmt;

#[derive(Debug)]
pub enum GpuError {
    Vulkan(vk::Result),
    NoSuitableAdapter,
    NoGraphicsQueueFamily,
    UnsupportedExtension(&'static str),
    UnsupportedFormat(TextureFormat),
    WgslParse(String),
    ShaderValidation(String),
    SpirvCompilation(String),
    PipelineValidation(String),
    BindGroupValidation(String),
    BufferValidation(String),
    TextureValidation(String),
    DmaBufImportFailed(String),
    DisplayError(String),
    Io(std::io::Error),
    SwapchainOutOfDate,
    DeviceLost,
    Timeout,
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vulkan(r) => write!(f, "Vulkan error: {r:?}"),
            Self::NoSuitableAdapter => write!(f, "No suitable Vulkan physical device"),
            Self::NoGraphicsQueueFamily => write!(f, "No graphics queue family"),
            Self::UnsupportedExtension(n) => write!(f, "Unsupported extension: {n}"),
            Self::UnsupportedFormat(fmt) => write!(f, "Unsupported format: {fmt:?}"),
            Self::WgslParse(m) => write!(f, "WGSL parse error:\n{m}"),
            Self::ShaderValidation(m) => write!(f, "Shader validation:\n{m}"),
            Self::SpirvCompilation(m) => write!(f, "SPIR-V compile:\n{m}"),
            Self::PipelineValidation(m) => write!(f, "Pipeline validation: {m}"),
            Self::BindGroupValidation(m) => write!(f, "BindGroup validation: {m}"),
            Self::BufferValidation(m) => write!(f, "Buffer validation: {m}"),
            Self::TextureValidation(m) => write!(f, "Texture validation: {m}"),
            Self::DmaBufImportFailed(m) => write!(f, "DMA-BUF import failed: {m}"),
            Self::DisplayError(m) => write!(f, "KMS display error: {m}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::SwapchainOutOfDate => write!(f, "Swapchain out of date"),
            Self::DeviceLost => write!(f, "Vulkan device lost"),
            Self::Timeout => write!(f, "GPU timeout"),
        }
    }
}

impl std::error::Error for GpuError {}

impl From<vk::Result> for GpuError {
    fn from(r: vk::Result) -> Self {
        match r {
            vk::Result::ERROR_OUT_OF_DATE_KHR => Self::SwapchainOutOfDate,
            vk::Result::ERROR_DEVICE_LOST => Self::DeviceLost,
            vk::Result::TIMEOUT => Self::Timeout,
            other => Self::Vulkan(other),
        }
    }
}

impl From<std::io::Error> for GpuError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
