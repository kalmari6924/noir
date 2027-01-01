pub mod command;
pub mod device;
pub mod error;
pub mod pipeline;
pub mod resources;
pub mod types;

pub use self::command::{
    ColorAttachment, CommandBuffer, CommandEncoder, ComputePass, ComputePassDescriptor,
    ImageCopyBuffer, ImageCopyTexture, RenderPass, RenderPassDescriptor,
};
pub use self::device::{
    AcquireOutcome, Adapter, AdapterLimits, AdapterOptions, Device, DeviceDescriptor, DisplayMode,
    DisplaySurfaceDescriptor, Instance, InstanceDescriptor, PhysicalDisplay, PresentStatus, Queue,
    Surface, SurfaceConfiguration, Swapchain, SwapchainFrame,
};
pub use self::error::GpuError;
pub use self::pipeline::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, BufferBinding, BufferBindingType,
    ComputePipeline, ComputePipelineDescriptor, FragmentState, ImmediateDataRange,
    MultisampleState, PipelineLayout, PipelineLayoutDescriptor, PrimitiveState, RenderPipeline,
    RenderPipelineDescriptor, SamplerBindingType, ShaderModule, ShaderModuleDescriptor,
    ShaderSource, ShaderStage, StorageTextureAccess, TextureSampleType, VertexAttribute,
    VertexBufferLayout, VertexFormat, VertexState,
};
pub use self::resources::{
    Buffer, BufferDescriptor, BufferInitDescriptor, DmaBufExportDescriptor, DmaBufImportDescriptor,
    DmaBufPlaneDescriptor, ExportedBuffer, ExportedDmaBuf, ExternalBufferExportDescriptor,
    ExternalMemoryHandleKind, Sampler, SamplerDescriptor, Texture, TextureDescriptor, TextureView,
    TextureViewDescriptor, wait_dmabuf_ready,
};
pub use self::types::{
    AddressMode, BlendComponent, BlendFactor, BlendOperation, BlendState, BufferUsages, Color,
    ColorTargetState, ColorWrites, Extent2D, Extent3D, FilterMode, ImageTilingMode, InstanceFlags,
    LoadOp, Operations, Origin3D, PowerPreference, PresentMode, PrimitiveTopology, Rect2D,
    ShaderStages, StoreOp, TextureAspect, TextureDimension, TextureFormat, TextureLayout,
    TextureUsages, TextureViewDimension, Viewport,
};
pub use noir_gpu_reflex::{LatencyMarker, LatencyStats, ReflexController};

pub const SHADER_BACKGROUND_WGSL: &str = include_str!("shaders/background.wgsl");
pub const SHADER_WINDOW_3D_WGSL: &str = include_str!("shaders/window_3d.wgsl");
pub const SHADER_UI_OVERLAY_WGSL: &str = include_str!("shaders/ui_overlay.wgsl");
pub const SHADER_CURSOR_WGSL: &str = include_str!("shaders/cursor.wgsl");
pub const SHADER_BGRA_TO_NV12_WGSL: &str = include_str!("shaders/bgra_to_nv12.wgsl");
