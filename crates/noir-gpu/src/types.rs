use ash::vk;
use bitflags::bitflags;
use noir_core::config::PresentModeSetting;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct InstanceFlags: u32 {
        const VALIDATION = 1 << 0;
        const DEBUG_UTILS = 1 << 1;
        const DIRECT_DISPLAY = 1 << 2;
    }

    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct BufferUsages: u32 {
        const MAP_READ = 1 << 0;
        const MAP_WRITE = 1 << 1;
        const COPY_SOURCE = 1 << 2;
        const COPY_DESTINATION = 1 << 3;
        const INDEX = 1 << 4;
        const VERTEX = 1 << 5;
        const UNIFORM = 1 << 6;
        const STORAGE = 1 << 7;
        const INDIRECT = 1 << 8;
        const EXTERNAL_OPAQUE_FD = 1 << 9;
    }

    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TextureUsages: u32 {
        const COPY_SOURCE = 1 << 0;
        const COPY_DESTINATION = 1 << 1;
        const TEXTURE_BINDING = 1 << 2;
        const STORAGE_BINDING = 1 << 3;
        const COLOR_ATTACHMENT = 1 << 4;
        const EXTERNAL_DMA_BUF = 1 << 5;
    }

    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct ShaderStages: u32 {
        const VERTEX = 1 << 0;
        const FRAGMENT = 1 << 1;
        const COMPUTE = 1 << 2;
        const VERTEX_FRAGMENT = Self::VERTEX.bits() | Self::FRAGMENT.bits();
    }

    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct ColorWrites: u32 {
        const RED = 1 << 0;
        const GREEN = 1 << 1;
        const BLUE = 1 << 2;
        const ALPHA = 1 << 3;
        const ALL = Self::RED.bits() | Self::GREEN.bits() | Self::BLUE.bits() | Self::ALPHA.bits();
    }
}

impl BufferUsages {
    pub(crate) fn to_vk(self) -> vk::BufferUsageFlags {
        let mut f = vk::BufferUsageFlags::empty();
        if self.contains(Self::COPY_SOURCE) {
            f |= vk::BufferUsageFlags::TRANSFER_SRC;
        }
        if self.contains(Self::COPY_DESTINATION) {
            f |= vk::BufferUsageFlags::TRANSFER_DST;
        }
        if self.contains(Self::INDEX) {
            f |= vk::BufferUsageFlags::INDEX_BUFFER;
        }
        if self.contains(Self::VERTEX) {
            f |= vk::BufferUsageFlags::VERTEX_BUFFER;
        }
        if self.contains(Self::UNIFORM) {
            f |= vk::BufferUsageFlags::UNIFORM_BUFFER;
        }
        if self.contains(Self::STORAGE) {
            f |= vk::BufferUsageFlags::STORAGE_BUFFER;
        }
        if self.contains(Self::INDIRECT) {
            f |= vk::BufferUsageFlags::INDIRECT_BUFFER;
        }
        f
    }
}

impl TextureUsages {
    pub(crate) fn to_vk(self) -> vk::ImageUsageFlags {
        let mut f = vk::ImageUsageFlags::empty();
        if self.contains(Self::COPY_SOURCE) {
            f |= vk::ImageUsageFlags::TRANSFER_SRC;
        }
        if self.contains(Self::COPY_DESTINATION) {
            f |= vk::ImageUsageFlags::TRANSFER_DST;
        }
        if self.contains(Self::TEXTURE_BINDING) {
            f |= vk::ImageUsageFlags::SAMPLED;
        }
        if self.contains(Self::STORAGE_BINDING) {
            f |= vk::ImageUsageFlags::STORAGE;
        }
        if self.contains(Self::COLOR_ATTACHMENT) {
            f |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        f
    }
}

impl ShaderStages {
    pub(crate) fn to_vk(self) -> vk::ShaderStageFlags {
        let mut f = vk::ShaderStageFlags::empty();
        if self.contains(Self::VERTEX) {
            f |= vk::ShaderStageFlags::VERTEX;
        }
        if self.contains(Self::FRAGMENT) {
            f |= vk::ShaderStageFlags::FRAGMENT;
        }
        if self.contains(Self::COMPUTE) {
            f |= vk::ShaderStageFlags::COMPUTE;
        }
        f
    }
}

impl ColorWrites {
    pub(crate) fn to_vk(self) -> vk::ColorComponentFlags {
        let mut f = vk::ColorComponentFlags::empty();
        if self.contains(Self::RED) {
            f |= vk::ColorComponentFlags::R;
        }
        if self.contains(Self::GREEN) {
            f |= vk::ColorComponentFlags::G;
        }
        if self.contains(Self::BLUE) {
            f |= vk::ColorComponentFlags::B;
        }
        if self.contains(Self::ALPHA) {
            f |= vk::ColorComponentFlags::A;
        }
        f
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PowerPreference {
    #[default]
    HighPerformance,
    LowPower,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Extent2D {
    pub width: u32,
    pub height: u32,
}

impl Extent2D {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
    pub const fn to_3d(self) -> Extent3D {
        Extent3D {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }
    pub const fn to_core(self) -> noir_core::damage::Extent2D {
        noir_core::damage::Extent2D::new(self.width, self.height)
    }
    pub(crate) const fn to_vk(self) -> vk::Extent2D {
        vk::Extent2D {
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Extent3D {
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
}

impl Default for Extent3D {
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Origin3D {
    pub x: u32,
    pub y: u32,
    pub z: u32,
}

impl Origin3D {
    pub const ZERO: Self = Self { x: 0, y: 0, z: 0 };
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Rect2D {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect2D {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub const fn from_damage(r: noir_core::damage::DamageRect) -> Self {
        Self {
            x: r.x as i32,
            y: r.y as i32,
            width: r.width,
            height: r.height,
        }
    }
    pub(crate) const fn to_vk(self) -> vk::Rect2D {
        vk::Rect2D {
            offset: vk::Offset2D {
                x: self.x,
                y: self.y,
            },
            extent: vk::Extent2D {
                width: self.width,
                height: self.height,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_depth: f32,
    pub max_depth: f32,
}

impl Viewport {
    pub const fn from_extent(e: Extent2D) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: e.width as f32,
            height: e.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }
    }
    pub(crate) const fn to_vk(self) -> vk::Viewport {
        vk::Viewport {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            min_depth: self.min_depth,
            max_depth: self.max_depth,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
}

impl Color {
    pub const fn from_f32_array(rgba: [f32; 4]) -> Self {
        Self {
            red: rgba[0] as f64,
            green: rgba[1] as f64,
            blue: rgba[2] as f64,
            alpha: rgba[3] as f64,
        }
    }
    pub(crate) const fn to_vk_clear_color(self) -> vk::ClearColorValue {
        vk::ClearColorValue {
            float32: [
                self.red as f32,
                self.green as f32,
                self.blue as f32,
                self.alpha as f32,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum TextureDimension {
    D1,
    #[default]
    D2,
    D3,
}
impl TextureDimension {
    pub(crate) const fn to_vk(self) -> vk::ImageType {
        match self {
            Self::D1 => vk::ImageType::TYPE_1D,
            Self::D2 => vk::ImageType::TYPE_2D,
            Self::D3 => vk::ImageType::TYPE_3D,
        }
    }
    pub const fn default_view_dimension(self, layers: u32) -> TextureViewDimension {
        match self {
            Self::D1 => TextureViewDimension::D1,
            Self::D2 if layers > 1 => TextureViewDimension::D2Array,
            Self::D2 => TextureViewDimension::D2,
            Self::D3 => TextureViewDimension::D3,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum TextureViewDimension {
    D1,
    #[default]
    D2,
    D2Array,
    Cube,
    CubeArray,
    D3,
}
impl TextureViewDimension {
    pub(crate) const fn to_vk(self) -> vk::ImageViewType {
        match self {
            Self::D1 => vk::ImageViewType::TYPE_1D,
            Self::D2 => vk::ImageViewType::TYPE_2D,
            Self::D2Array => vk::ImageViewType::TYPE_2D_ARRAY,
            Self::Cube => vk::ImageViewType::CUBE,
            Self::CubeArray => vk::ImageViewType::CUBE_ARRAY,
            Self::D3 => vk::ImageViewType::TYPE_3D,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum TextureAspect {
    #[default]
    All,
}
impl TextureAspect {
    pub(crate) const fn to_vk(self) -> vk::ImageAspectFlags {
        vk::ImageAspectFlags::COLOR
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum TextureLayout {
    #[default]
    Undefined,
    General,
    ColorAttachment,
    ShaderReadOnly,
    TransferSource,
    TransferDestination,
    PresentSource,
}

const fn comb_access(a: vk::AccessFlags2, b: vk::AccessFlags2) -> vk::AccessFlags2 {
    vk::AccessFlags2::from_raw(a.as_raw() | b.as_raw())
}
const fn comb_stage(
    a: vk::PipelineStageFlags2,
    b: vk::PipelineStageFlags2,
) -> vk::PipelineStageFlags2 {
    vk::PipelineStageFlags2::from_raw(a.as_raw() | b.as_raw())
}

impl TextureLayout {
    pub const fn to_vk(self) -> vk::ImageLayout {
        match self {
            Self::Undefined => vk::ImageLayout::UNDEFINED,
            Self::General => vk::ImageLayout::GENERAL,
            Self::ColorAttachment => vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            Self::ShaderReadOnly => vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            Self::TransferSource => vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            Self::TransferDestination => vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            Self::PresentSource => vk::ImageLayout::PRESENT_SRC_KHR,
        }
    }
    pub(crate) const fn default_stage_and_access(
        self,
    ) -> (vk::PipelineStageFlags2, vk::AccessFlags2) {
        match self {
            Self::Undefined => (vk::PipelineStageFlags2::TOP_OF_PIPE, vk::AccessFlags2::NONE),
            Self::General => (
                vk::PipelineStageFlags2::ALL_COMMANDS,
                comb_access(
                    vk::AccessFlags2::MEMORY_READ,
                    vk::AccessFlags2::MEMORY_WRITE,
                ),
            ),
            Self::ColorAttachment => (
                vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
                comb_access(
                    vk::AccessFlags2::COLOR_ATTACHMENT_READ,
                    vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
                ),
            ),
            Self::ShaderReadOnly => (
                comb_stage(
                    vk::PipelineStageFlags2::FRAGMENT_SHADER,
                    vk::PipelineStageFlags2::COMPUTE_SHADER,
                ),
                vk::AccessFlags2::SHADER_SAMPLED_READ,
            ),
            Self::TransferSource => (
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_READ,
            ),
            Self::TransferDestination => (
                vk::PipelineStageFlags2::TRANSFER,
                vk::AccessFlags2::TRANSFER_WRITE,
            ),
            Self::PresentSource => (
                vk::PipelineStageFlags2::BOTTOM_OF_PIPE,
                vk::AccessFlags2::NONE,
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ImageTilingMode {
    #[default]
    Optimal,
    Linear,
    DrmModifier(u64),
}
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum FilterMode {
    Nearest,
    #[default]
    Linear,
}
impl FilterMode {
    pub(crate) const fn to_vk(self) -> vk::Filter {
        match self {
            Self::Nearest => vk::Filter::NEAREST,
            Self::Linear => vk::Filter::LINEAR,
        }
    }
    pub(crate) const fn to_vk_mipmap(self) -> vk::SamplerMipmapMode {
        match self {
            Self::Nearest => vk::SamplerMipmapMode::NEAREST,
            Self::Linear => vk::SamplerMipmapMode::LINEAR,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum AddressMode {
    #[default]
    ClampToEdge,
}
impl AddressMode {
    pub(crate) const fn to_vk(self) -> vk::SamplerAddressMode {
        vk::SamplerAddressMode::CLAMP_TO_EDGE
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PrimitiveTopology {
    #[default]
    TriangleList,
    TriangleStrip,
}
impl PrimitiveTopology {
    pub(crate) const fn to_vk(self) -> vk::PrimitiveTopology {
        match self {
            Self::TriangleList => vk::PrimitiveTopology::TRIANGLE_LIST,
            Self::TriangleStrip => vk::PrimitiveTopology::TRIANGLE_STRIP,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BlendFactor {
    Zero,
    One,
    SrcAlpha,
    OneMinusSrcAlpha,
    OneMinusDst,
    OneMinusSrc,
}
impl BlendFactor {
    pub(crate) const fn to_vk(self) -> vk::BlendFactor {
        match self {
            Self::Zero => vk::BlendFactor::ZERO,
            Self::One => vk::BlendFactor::ONE,
            Self::SrcAlpha => vk::BlendFactor::SRC_ALPHA,
            Self::OneMinusSrcAlpha => vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            Self::OneMinusDst => vk::BlendFactor::ONE_MINUS_DST_COLOR,
            Self::OneMinusSrc => vk::BlendFactor::ONE_MINUS_SRC_COLOR,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum BlendOperation {
    #[default]
    Add,
}
impl BlendOperation {
    pub(crate) const fn to_vk(self) -> vk::BlendOp {
        vk::BlendOp::ADD
    }
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlendComponent {
    pub source: BlendFactor,
    pub destination: BlendFactor,
    pub operation: BlendOperation,
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlendState {
    pub color: BlendComponent,
    pub alpha: BlendComponent,
}
impl BlendState {
    pub const ALPHA_BLENDING: Self = Self {
        color: BlendComponent {
            source: BlendFactor::SrcAlpha,
            destination: BlendFactor::OneMinusSrcAlpha,
            operation: BlendOperation::Add,
        },
        alpha: BlendComponent {
            source: BlendFactor::One,
            destination: BlendFactor::OneMinusSrcAlpha,
            operation: BlendOperation::Add,
        },
    };
    pub const INVERT_COLOR: Self = Self {
        color: BlendComponent {
            source: BlendFactor::OneMinusDst,
            destination: BlendFactor::OneMinusSrc,
            operation: BlendOperation::Add,
        },
        alpha: BlendComponent {
            source: BlendFactor::One,
            destination: BlendFactor::Zero,
            operation: BlendOperation::Add,
        },
    };
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ColorTargetState {
    pub format: TextureFormat,
    pub blend: Option<BlendState>,
    pub write_mask: ColorWrites,
}
impl ColorTargetState {
    pub const fn new(format: TextureFormat) -> Self {
        Self {
            format,
            blend: None,
            write_mask: ColorWrites::ALL,
        }
    }
    pub const fn with_blend(mut self, blend: BlendState) -> Self {
        self.blend = Some(blend);
        self
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoadOp<V> {
    Clear(V),
    Load,
    DontCare,
}
impl<V> LoadOp<V> {
    pub(crate) const fn to_vk(&self) -> vk::AttachmentLoadOp {
        match self {
            Self::Clear(_) => vk::AttachmentLoadOp::CLEAR,
            Self::Load => vk::AttachmentLoadOp::LOAD,
            Self::DontCare => vk::AttachmentLoadOp::DONT_CARE,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StoreOp {
    #[default]
    Store,
    Discard,
}
impl StoreOp {
    pub(crate) const fn to_vk(self) -> vk::AttachmentStoreOp {
        match self {
            Self::Store => vk::AttachmentStoreOp::STORE,
            Self::Discard => vk::AttachmentStoreOp::DONT_CARE,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Operations<V> {
    pub load: LoadOp<V>,
    pub store: StoreOp,
}

pub const VK_PRESENT_MODE_FIFO_LATEST_READY_KHR_RAW: i32 = 1000361000;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PresentMode {
    #[default]
    FifoLatestReady,
    Fifo,
    FifoRelaxed,
    Mailbox,
    Immediate,
}
impl PresentMode {
    pub fn from_setting(s: PresentModeSetting) -> Self {
        match s {
            PresentModeSetting::FifoLatestReady => Self::FifoLatestReady,
            PresentModeSetting::Fifo => Self::Fifo,
            PresentModeSetting::FifoRelaxed => Self::FifoRelaxed,
            PresentModeSetting::Mailbox => Self::Mailbox,
            PresentModeSetting::Immediate => Self::Immediate,
        }
    }
    pub const fn to_vk(self) -> vk::PresentModeKHR {
        match self {
            Self::FifoLatestReady => {
                vk::PresentModeKHR::from_raw(VK_PRESENT_MODE_FIFO_LATEST_READY_KHR_RAW)
            }
            Self::Fifo => vk::PresentModeKHR::FIFO,
            Self::FifoRelaxed => vk::PresentModeKHR::FIFO_RELAXED,
            Self::Mailbox => vk::PresentModeKHR::MAILBOX,
            Self::Immediate => vk::PresentModeKHR::IMMEDIATE,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TextureFormat {
    R8Unorm,
    Rgba8Unorm,
    Rgba8UnormSrgb,
    Rgbx8Unorm,
    Rgbx8UnormSrgb,
    Bgra8Unorm,
    Bgra8UnormSrgb,
    Bgrx8Unorm,
    Bgrx8UnormSrgb,
    Rgb10a2Unorm,
    Rgb10x2Unorm,
    Bgr10a2Unorm,
    Bgr10x2Unorm,
    Rgba16Float,
    Rgbx16Float,
}

const SWZ_ID: vk::ComponentMapping = vk::ComponentMapping {
    r: vk::ComponentSwizzle::IDENTITY,
    g: vk::ComponentSwizzle::IDENTITY,
    b: vk::ComponentSwizzle::IDENTITY,
    a: vk::ComponentSwizzle::IDENTITY,
};
const SWZ_ONE_A: vk::ComponentMapping = vk::ComponentMapping {
    r: vk::ComponentSwizzle::IDENTITY,
    g: vk::ComponentSwizzle::IDENTITY,
    b: vk::ComponentSwizzle::IDENTITY,
    a: vk::ComponentSwizzle::ONE,
};

impl TextureFormat {
    pub const fn to_vk_format_and_swizzle(self) -> (vk::Format, vk::ComponentMapping) {
        match self {
            Self::R8Unorm => (vk::Format::R8_UNORM, SWZ_ID),
            Self::Rgba8Unorm => (vk::Format::R8G8B8A8_UNORM, SWZ_ID),
            Self::Rgba8UnormSrgb => (vk::Format::R8G8B8A8_SRGB, SWZ_ID),
            Self::Rgbx8Unorm => (vk::Format::R8G8B8A8_UNORM, SWZ_ONE_A),
            Self::Rgbx8UnormSrgb => (vk::Format::R8G8B8A8_SRGB, SWZ_ONE_A),
            Self::Bgra8Unorm => (vk::Format::B8G8R8A8_UNORM, SWZ_ID),
            Self::Bgra8UnormSrgb => (vk::Format::B8G8R8A8_SRGB, SWZ_ID),
            Self::Bgrx8Unorm => (vk::Format::B8G8R8A8_UNORM, SWZ_ONE_A),
            Self::Bgrx8UnormSrgb => (vk::Format::B8G8R8A8_SRGB, SWZ_ONE_A),
            Self::Rgb10a2Unorm => (vk::Format::A2B10G10R10_UNORM_PACK32, SWZ_ID),
            Self::Rgb10x2Unorm => (vk::Format::A2B10G10R10_UNORM_PACK32, SWZ_ONE_A),
            Self::Bgr10a2Unorm => (vk::Format::A2R10G10B10_UNORM_PACK32, SWZ_ID),
            Self::Bgr10x2Unorm => (vk::Format::A2R10G10B10_UNORM_PACK32, SWZ_ONE_A),
            Self::Rgba16Float => (vk::Format::R16G16B16A16_SFLOAT, SWZ_ID),
            Self::Rgbx16Float => (vk::Format::R16G16B16A16_SFLOAT, SWZ_ONE_A),
        }
    }
    pub const fn to_vk_format(self) -> vk::Format {
        self.to_vk_format_and_swizzle().0
    }
    pub const fn srgb_equivalent(self) -> Option<Self> {
        match self {
            Self::Rgba8Unorm | Self::Rgba8UnormSrgb => Some(Self::Rgba8UnormSrgb),
            Self::Rgbx8Unorm | Self::Rgbx8UnormSrgb => Some(Self::Rgbx8UnormSrgb),
            Self::Bgra8Unorm | Self::Bgra8UnormSrgb => Some(Self::Bgra8UnormSrgb),
            Self::Bgrx8Unorm | Self::Bgrx8UnormSrgb => Some(Self::Bgrx8UnormSrgb),
            _ => None,
        }
    }
    pub const fn is_srgb(self) -> bool {
        matches!(
            self,
            Self::Rgba8UnormSrgb
                | Self::Rgbx8UnormSrgb
                | Self::Bgra8UnormSrgb
                | Self::Bgrx8UnormSrgb
        )
    }
    pub const fn is_linear_float(self) -> bool {
        matches!(self, Self::Rgba16Float | Self::Rgbx16Float)
    }
    pub const fn from_drm_fourcc(v: u32) -> Option<Self> {
        match v {
            noir_wayland::DRM_FORMAT_ARGB8888 => Some(Self::Bgra8Unorm),
            noir_wayland::DRM_FORMAT_XRGB8888 => Some(Self::Bgrx8Unorm),
            noir_wayland::DRM_FORMAT_ABGR8888 => Some(Self::Rgba8Unorm),
            noir_wayland::DRM_FORMAT_XBGR8888 => Some(Self::Rgbx8Unorm),
            noir_wayland::DRM_FORMAT_ARGB2101010 => Some(Self::Bgr10a2Unorm),
            noir_wayland::DRM_FORMAT_XRGB2101010 => Some(Self::Bgr10x2Unorm),
            noir_wayland::DRM_FORMAT_ABGR2101010 => Some(Self::Rgb10a2Unorm),
            noir_wayland::DRM_FORMAT_XBGR2101010 => Some(Self::Rgb10x2Unorm),
            noir_wayland::DRM_FORMAT_ABGR16161616F => Some(Self::Rgba16Float),
            noir_wayland::DRM_FORMAT_XBGR16161616F => Some(Self::Rgbx16Float),
            _ => None,
        }
    }
    pub const fn from_wl_shm_format(v: u32) -> Option<Self> {
        match v {
            noir_wayland::WL_SHM_FORMAT_ARGB8888 => Some(Self::Bgra8Unorm),
            noir_wayland::WL_SHM_FORMAT_XRGB8888 => Some(Self::Bgrx8Unorm),
            other => Self::from_drm_fourcc(other),
        }
    }
    pub const fn bytes_per_pixel(self) -> Option<u32> {
        match self {
            Self::R8Unorm => Some(1),
            Self::Rgba16Float | Self::Rgbx16Float => Some(8),
            _ => Some(4),
        }
    }
}
