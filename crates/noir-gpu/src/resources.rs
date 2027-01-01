use super::device::Device;
use super::error::GpuError;
use super::types::{
    AddressMode, BufferUsages, Extent3D, FilterMode, ImageTilingMode, TextureAspect,
    TextureDimension, TextureFormat, TextureLayout, TextureUsages, TextureViewDimension,
};
use ash::vk;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::ioctl::{self, opcode};
use std::io::{Seek, SeekFrom};
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, slice};

#[derive(Clone, Debug)]
pub struct BufferDescriptor<'a> {
    pub label: Option<&'a str>,
    pub size: u64,
    pub usage: BufferUsages,
    pub mapped_at_creation: bool,
}

#[derive(Clone, Debug)]
pub struct BufferInitDescriptor<'a> {
    pub label: Option<&'a str>,
    pub contents: &'a [u8],
    pub usage: BufferUsages,
}

pub(crate) struct BufferInner {
    pub device: Device,
    pub raw: vk::Buffer,
    pub memory: vk::DeviceMemory,
    pub size: u64,
    pub usage: BufferUsages,
    pub host_visible: bool,
}

impl Drop for BufferInner {
    fn drop(&mut self) {
        unsafe {
            self.device.raw().destroy_buffer(self.raw, None);
            self.device.raw().free_memory(self.memory, None);
        }
    }
}

#[derive(Clone)]
pub struct Buffer {
    pub(crate) inner: Arc<BufferInner>,
}

impl Buffer {
    pub(crate) fn new(device: &Device, desc: &BufferDescriptor<'_>) -> Result<Self, GpuError> {
        if desc.size == 0 {
            return Err(GpuError::BufferValidation("Buffer size cannot be 0".into()));
        }
        let want_host = desc.mapped_at_creation
            || desc
                .usage
                .intersects(BufferUsages::MAP_READ | BufferUsages::MAP_WRITE);
        let raw = unsafe {
            device.raw().create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(desc.size)
                    .usage(desc.usage.to_vk())
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?
        };
        let req = unsafe { device.raw().get_buffer_memory_requirements(raw) };
        let pref = if desc.usage.contains(BufferUsages::MAP_READ) {
            vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::HOST_COHERENT
                | vk::MemoryPropertyFlags::HOST_CACHED
        } else if want_host {
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
        } else {
            vk::MemoryPropertyFlags::DEVICE_LOCAL
        };
        let fallback = if want_host {
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
        } else {
            vk::MemoryPropertyFlags::empty()
        };
        let mem_idx = device
            .adapter()
            .find_memory_type(req.memory_type_bits, pref)
            .or_else(|| {
                device
                    .adapter()
                    .find_memory_type(req.memory_type_bits, fallback)
            })
            .ok_or_else(|| {
                unsafe { device.raw().destroy_buffer(raw, None) };
                GpuError::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            })?;
        let host_visible = device.adapter().inner.memory_properties.memory_types[mem_idx as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::HOST_VISIBLE);
        let memory = unsafe {
            device.raw().allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            )
        }
        .map_err(|e| {
            unsafe { device.raw().destroy_buffer(raw, None) };
            GpuError::from(e)
        })?;
        unsafe { device.raw().bind_buffer_memory(raw, memory, 0) }.map_err(|e| {
            unsafe {
                device.raw().destroy_buffer(raw, None);
                device.raw().free_memory(memory, None);
            }
            GpuError::from(e)
        })?;
        if let Some(l) = desc.label {
            device.set_debug_name(raw, l);
        }
        Ok(Self {
            inner: Arc::new(BufferInner {
                device: device.clone(),
                raw,
                memory,
                size: desc.size,
                usage: desc.usage,
                host_visible,
            }),
        })
    }

    pub fn size(&self) -> u64 {
        self.inner.size
    }
    pub fn is_host_visible(&self) -> bool {
        self.inner.host_visible
    }
    pub fn map(&self) -> Result<MappedBuffer<'_>, GpuError> {
        self.map_range_mut(0, self.inner.size)
    }
    pub fn map_mut(&self) -> Result<MappedBuffer<'_>, GpuError> {
        self.map_range_mut(0, self.inner.size)
    }
    pub fn map_range_mut(&self, offset: u64, size: u64) -> Result<MappedBuffer<'_>, GpuError> {
        if !self.inner.host_visible {
            return Err(GpuError::BufferValidation("Buffer not host-visible".into()));
        }
        let ptr = unsafe {
            self.inner.device.raw().map_memory(
                self.inner.memory,
                offset,
                size,
                vk::MemoryMapFlags::empty(),
            )?
        };
        Ok(MappedBuffer {
            buffer: self,
            ptr: ptr.cast(),
            len: size as usize,
            _m: PhantomData,
        })
    }
}

pub struct MappedBuffer<'a> {
    buffer: &'a Buffer,
    ptr: *mut u8,
    len: usize,
    _m: PhantomData<&'a mut [u8]>,
}
impl MappedBuffer<'_> {
    pub fn as_bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}
impl Drop for MappedBuffer<'_> {
    fn drop(&mut self) {
        unsafe {
            self.buffer
                .inner
                .device
                .raw()
                .unmap_memory(self.buffer.inner.memory)
        };
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextureSyncState {
    pub layout: TextureLayout,
    pub stage: vk::PipelineStageFlags2,
    pub access: vk::AccessFlags2,
}
impl TextureSyncState {
    pub const fn undefined() -> Self {
        Self {
            layout: TextureLayout::Undefined,
            stage: vk::PipelineStageFlags2::TOP_OF_PIPE,
            access: vk::AccessFlags2::NONE,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextureDescriptor<'a> {
    pub label: Option<&'a str>,
    pub size: Extent3D,
    pub mip_level_count: u32,
    pub dimension: TextureDimension,
    pub format: TextureFormat,
    pub usage: TextureUsages,
    pub tiling: ImageTilingMode,
}
impl<'a> TextureDescriptor<'a> {
    pub fn new_2d(
        label: Option<&'a str>,
        w: u32,
        h: u32,
        format: TextureFormat,
        usage: TextureUsages,
    ) -> Self {
        Self {
            label,
            size: Extent3D {
                width: w.max(1),
                height: h.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage,
            tiling: ImageTilingMode::Optimal,
        }
    }
}

pub(crate) struct TextureInner {
    pub device: Device,
    pub raw: vk::Image,
    pub memories: Vec<vk::DeviceMemory>,
    pub owns_image: bool,
    pub format: TextureFormat,
    pub swizzle: vk::ComponentMapping,
    pub dimension: TextureDimension,
    pub extent: Extent3D,
    pub mip_level_count: u32,
    pub sync: Mutex<TextureSyncState>,
}
impl Drop for TextureInner {
    fn drop(&mut self) {
        if !self.owns_image {
            return;
        }
        unsafe {
            self.device.raw().destroy_image(self.raw, None);
            for &m in &self.memories {
                self.device.raw().free_memory(m, None);
            }
        }
    }
}

#[derive(Clone)]
pub struct Texture {
    pub(crate) inner: Arc<TextureInner>,
}
impl Texture {
    pub(crate) fn new(device: &Device, desc: &TextureDescriptor<'_>) -> Result<Self, GpuError> {
        let (vk_fmt, swizzle) = desc.format.to_vk_format_and_swizzle();
        let tiling = match desc.tiling {
            ImageTilingMode::Optimal => vk::ImageTiling::OPTIMAL,
            ImageTilingMode::Linear => vk::ImageTiling::LINEAR,
            ImageTilingMode::DrmModifier(_) => vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT,
        };
        let raw = unsafe {
            device.raw().create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(desc.dimension.to_vk())
                    .format(vk_fmt)
                    .extent(vk::Extent3D {
                        width: desc.size.width,
                        height: desc.size.height,
                        depth: 1,
                    })
                    .mip_levels(desc.mip_level_count.max(1))
                    .array_layers(desc.size.depth_or_array_layers)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(tiling)
                    .usage(desc.usage.to_vk())
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let req = unsafe { device.raw().get_image_memory_requirements(raw) };
        let mem_idx = device
            .adapter()
            .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .ok_or_else(|| {
                unsafe { device.raw().destroy_image(raw, None) };
                GpuError::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            })?;
        let memory = unsafe {
            device.raw().allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            )?
        };
        unsafe { device.raw().bind_image_memory(raw, memory, 0)? };
        if let Some(l) = desc.label {
            device.set_debug_name(raw, l);
        }
        Ok(Self {
            inner: Arc::new(TextureInner {
                device: device.clone(),
                raw,
                memories: vec![memory],
                owns_image: true,
                format: desc.format,
                swizzle,
                dimension: desc.dimension,
                extent: desc.size,
                mip_level_count: desc.mip_level_count.max(1),
                sync: Mutex::new(TextureSyncState::undefined()),
            }),
        })
    }
    pub fn format(&self) -> TextureFormat {
        self.inner.format
    }
    pub fn extent(&self) -> Extent3D {
        self.inner.extent
    }
    pub fn create_view(&self, desc: &TextureViewDescriptor<'_>) -> Result<TextureView, GpuError> {
        let fmt = desc.format.unwrap_or(self.inner.format);
        let dim = desc.dimension.unwrap_or_else(|| {
            self.inner
                .dimension
                .default_view_dimension(self.inner.extent.depth_or_array_layers)
        });
        let raw = unsafe {
            self.inner.device.raw().create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.inner.raw)
                    .view_type(dim.to_vk())
                    .format(fmt.to_vk_format())
                    .components(self.inner.swizzle)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: desc.aspect.to_vk(),
                        base_mip_level: 0,
                        level_count: self.inner.mip_level_count,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )?
        };
        if let Some(l) = desc.label {
            self.inner.device.set_debug_name(raw, l);
        }
        Ok(TextureView {
            inner: Arc::new(TextureViewInner {
                texture: self.clone(),
                raw,
            }),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct TextureViewDescriptor<'a> {
    pub label: Option<&'a str>,
    pub format: Option<TextureFormat>,
    pub dimension: Option<TextureViewDimension>,
    pub aspect: TextureAspect,
}
pub(crate) struct TextureViewInner {
    pub texture: Texture,
    pub raw: vk::ImageView,
}
impl Drop for TextureViewInner {
    fn drop(&mut self) {
        unsafe {
            self.texture
                .inner
                .device
                .raw()
                .destroy_image_view(self.raw, None)
        };
    }
}
#[derive(Clone)]
pub struct TextureView {
    pub(crate) inner: Arc<TextureViewInner>,
}
impl TextureView {
    pub fn texture(&self) -> &Texture {
        &self.inner.texture
    }
}

#[derive(Clone, Debug)]
pub struct SamplerDescriptor<'a> {
    pub label: Option<&'a str>,
    pub address_mode_u: AddressMode,
    pub address_mode_v: AddressMode,
    pub address_mode_w: AddressMode,
    pub mag_filter: FilterMode,
    pub min_filter: FilterMode,
    pub mipmap_filter: FilterMode,
    pub anisotropy_clamp: u16,
}
impl Default for SamplerDescriptor<'_> {
    fn default() -> Self {
        Self {
            label: None,
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            address_mode_w: AddressMode::ClampToEdge,
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            mipmap_filter: FilterMode::Linear,
            anisotropy_clamp: 1,
        }
    }
}
pub(crate) struct SamplerInner {
    pub device: Device,
    pub raw: vk::Sampler,
}
impl Drop for SamplerInner {
    fn drop(&mut self) {
        unsafe { self.device.raw().destroy_sampler(self.raw, None) };
    }
}
#[derive(Clone)]
pub struct Sampler {
    pub(crate) inner: Arc<SamplerInner>,
}
impl Sampler {
    pub(crate) fn new(device: &Device, desc: &SamplerDescriptor<'_>) -> Result<Self, GpuError> {
        let lim = device.adapter().limits();
        let aniso = lim.sampler_anisotropy_supported && desc.anisotropy_clamp > 1;
        let max_aniso = if aniso {
            f32::from(desc.anisotropy_clamp).min(lim.max_sampler_anisotropy)
        } else {
            1.0
        };
        let raw = unsafe {
            device.raw().create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(desc.mag_filter.to_vk())
                    .min_filter(desc.min_filter.to_vk())
                    .mipmap_mode(desc.mipmap_filter.to_vk_mipmap())
                    .address_mode_u(desc.address_mode_u.to_vk())
                    .address_mode_v(desc.address_mode_v.to_vk())
                    .address_mode_w(desc.address_mode_w.to_vk())
                    .max_lod(32.0)
                    .anisotropy_enable(aniso)
                    .max_anisotropy(max_aniso),
                None,
            )?
        };
        if let Some(l) = desc.label {
            device.set_debug_name(raw, l);
        }
        Ok(Self {
            inner: Arc::new(SamplerInner {
                device: device.clone(),
                raw,
            }),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalMemoryHandleKind {
    OpaqueFd,
    DmaBufFd,
}
impl ExternalMemoryHandleKind {
    pub(crate) const fn to_vk(self) -> vk::ExternalMemoryHandleTypeFlags {
        match self {
            Self::OpaqueFd => vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD,
            Self::DmaBufFd => vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DmaBufPlaneDescriptor<'a> {
    pub fd: BorrowedFd<'a>,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}
#[derive(Clone, Debug)]
pub struct DmaBufImportDescriptor<'a> {
    pub label: Option<&'a str>,
    pub width: u32,
    pub height: u32,
    pub format: TextureFormat,
    pub planes: &'a [DmaBufPlaneDescriptor<'a>],
    pub usage: TextureUsages,
}
#[derive(Clone, Debug)]
pub struct DmaBufExportDescriptor<'a> {
    pub label: Option<&'a str>,
    pub width: u32,
    pub height: u32,
    pub format: TextureFormat,
    pub usage: TextureUsages,
    pub modifiers: &'a [u64],
}
#[derive(Clone, Copy, Debug)]
pub struct ExportedPlaneLayout {
    pub stride: u32,
}
pub struct ExportedDmaBuf {
    pub texture: Texture,
    pub fd: OwnedFd,
    pub planes: Vec<ExportedPlaneLayout>,
}
#[derive(Clone, Debug)]
pub struct ExternalBufferExportDescriptor<'a> {
    pub label: Option<&'a str>,
    pub size: u64,
    pub usage: BufferUsages,
    pub handle_type: ExternalMemoryHandleKind,
}
pub struct ExportedBuffer {
    pub buffer: Buffer,
    pub fd: OwnedFd,
    pub allocation_size: u64,
}

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

/// Waits for pending implicit write fences on a DMA-BUF (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`).
/// Safe to call on every frame reuse so clients like `mpv` cannot be sampled mid-clear.
pub fn wait_dmabuf_ready(fd: BorrowedFd<'_>) {
    let mut arg = DmaBufExportSyncFile { flags: 1, fd: -1 };
    let res = unsafe {
        ioctl::ioctl(
            fd,
            ioctl::Updater::<{ opcode::read_write::<DmaBufExportSyncFile>(b'b', 2) }, _>::new(
                &mut arg,
            ),
        )
    };
    if res.is_ok() && arg.fd >= 0 {
        let sfd = unsafe { OwnedFd::from_raw_fd(arg.fd) };
        let mut pfds = [PollFd::new(&sfd, PollFlags::IN)];
        let ts = rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: Duration::from_millis(16).as_nanos() as i64,
        };
        let _ = poll(&mut pfds, Some(&ts));
    }
}

fn query_dmabuf_features(
    inst: &ash::Instance,
    pd: vk::PhysicalDevice,
    fmt: vk::Format,
    modifier: u64,
    usage: vk::ImageUsageFlags,
) -> Option<vk::ExternalMemoryFeatureFlags> {
    let mut mod_info =
        vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default().drm_format_modifier(modifier);
    let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(fmt)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .push_next(&mut ext_info)
        .push_next(&mut mod_info);
    let mut ext_props = vk::ExternalImageFormatProperties::default();
    let mut props2 = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
    unsafe {
        inst.get_physical_device_image_format_properties2(pd, &fmt_info, &mut props2)
            .ok()?
    };
    let f = ext_props
        .external_memory_properties
        .external_memory_features;
    f.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        .then_some(f)
}

impl super::device::Adapter {
    pub fn query_supported_drm_modifiers(&self, fmt: TextureFormat) -> Vec<u64> {
        if !self.limits().supports_drm_modifiers || !self.limits().supports_dmabuf {
            return Vec::new();
        }
        let vk_fmt = fmt.to_vk_format();
        let inst = self.instance().raw();
        let pd = self.inner.physical_device;
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        unsafe {
            inst.get_physical_device_format_properties2(
                pd,
                vk_fmt,
                &mut vk::FormatProperties2::default().push_next(&mut list),
            );
        }
        if list.drm_format_modifier_count == 0 {
            return Vec::new();
        }
        let mut entries = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        list.p_drm_format_modifier_properties = entries.as_mut_ptr();
        unsafe {
            inst.get_physical_device_format_properties2(
                pd,
                vk_fmt,
                &mut vk::FormatProperties2::default().push_next(&mut list),
            );
        }
        entries
            .into_iter()
            .filter(|e| {
                e.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
            })
            .filter(|e| {
                query_dmabuf_features(
                    inst,
                    pd,
                    vk_fmt,
                    e.drm_format_modifier,
                    vk::ImageUsageFlags::SAMPLED,
                )
                .is_some()
            })
            .map(|e| e.drm_format_modifier)
            .collect()
    }
}

impl Device {
    pub fn import_dmabuf_texture(
        &self,
        desc: &DmaBufImportDescriptor<'_>,
    ) -> Result<Texture, GpuError> {
        let ext_mem = self
            .inner
            .external_memory_fd
            .as_ref()
            .ok_or(GpuError::UnsupportedExtension("VK_KHR_external_memory_fd"))?;
        let first = desc
            .planes
            .first()
            .ok_or_else(|| GpuError::DmaBufImportFailed("no planes".into()))?;
        if first.modifier == 0x00ff_ffff_ffff_ffff {
            return Err(GpuError::DmaBufImportFailed(
                "DRM_FORMAT_MOD_INVALID".into(),
            ));
        }
        for p in desc.planes {
            wait_dmabuf_ready(p.fd);
        }
        let (vk_fmt, swizzle) = desc.format.to_vk_format_and_swizzle();
        let vk_usage = desc.usage.to_vk() | vk::ImageUsageFlags::SAMPLED;
        let feats = query_dmabuf_features(
            self.adapter().instance().raw(),
            self.adapter().inner.physical_device,
            vk_fmt,
            first.modifier,
            vk_usage,
        )
        .ok_or_else(|| {
            GpuError::DmaBufImportFailed(format!("modifier {:#x} unsupported", first.modifier))
        })?;
        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mods = [first.modifier];
        let mut mod_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);
        let info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_img)
            .push_next(&mut mod_list)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_fmt)
            .extent(vk::Extent3D {
                width: desc.width,
                height: desc.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let vk_dev = self.raw();
        let raw_img = unsafe { vk_dev.create_image(&info, None)? };
        let req = unsafe { vk_dev.get_image_memory_requirements(raw_img) };
        let dup = first.fd.try_clone_to_owned()?;
        let mut f = std::fs::File::from(dup);
        let fsz = f.seek(SeekFrom::End(0)).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(0));
        let owned = OwnedFd::from(f);
        if fsz > 0 && fsz < req.size {
            unsafe { vk_dev.destroy_image(raw_img, None) };
            return Err(GpuError::DmaBufImportFailed("DMA-BUF too small".into()));
        }
        let mut fdp = vk::MemoryFdPropertiesKHR::default();
        unsafe {
            ext_mem.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                owned.as_raw_fd(),
                &mut fdp,
            )?
        };
        let bits = req.memory_type_bits & fdp.memory_type_bits;
        let mem_idx = self
            .adapter()
            .find_memory_type(bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.adapter()
                    .find_memory_type(bits, vk::MemoryPropertyFlags::empty())
            })
            .ok_or_else(|| {
                unsafe { vk_dev.destroy_image(raw_img, None) };
                GpuError::DmaBufImportFailed("no memory type".into())
            })?;
        let mut imp = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(owned.as_raw_fd());
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(raw_img);
        let mut alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(mem_idx)
            .push_next(&mut imp);
        if feats.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY) {
            alloc = alloc.push_next(&mut ded);
        }
        let mem = unsafe { vk_dev.allocate_memory(&alloc, None) }.map_err(|e| {
            unsafe { vk_dev.destroy_image(raw_img, None) };
            GpuError::from(e)
        })?;
        let _ = owned.into_raw_fd();
        unsafe { vk_dev.bind_image_memory(raw_img, mem, 0)? };
        if let Some(l) = desc.label {
            self.set_debug_name(raw_img, l);
        }
        Ok(Texture {
            inner: Arc::new(TextureInner {
                device: self.clone(),
                raw: raw_img,
                memories: vec![mem],
                owns_image: true,
                format: desc.format,
                swizzle,
                dimension: TextureDimension::D2,
                extent: Extent3D {
                    width: desc.width,
                    height: desc.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sync: Mutex::new(TextureSyncState::undefined()),
            }),
        })
    }

    pub fn create_exported_dmabuf_texture(
        &self,
        desc: &DmaBufExportDescriptor<'_>,
    ) -> Result<ExportedDmaBuf, GpuError> {
        let ext_mem = self
            .inner
            .external_memory_fd
            .as_ref()
            .ok_or(GpuError::UnsupportedExtension("VK_KHR_external_memory_fd"))?;
        let (vk_fmt, swizzle) = desc.format.to_vk_format_and_swizzle();
        let mods = if desc.modifiers.is_empty() {
            &[0u64][..]
        } else {
            desc.modifiers
        };
        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(mods);
        let vk_dev = self.raw();
        let raw_img = unsafe {
            vk_dev.create_image(
                &vk::ImageCreateInfo::default()
                    .push_next(&mut ext_img)
                    .push_next(&mut mod_list)
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk_fmt)
                    .extent(vk::Extent3D {
                        width: desc.width,
                        height: desc.height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(desc.usage.to_vk())
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let req = unsafe { vk_dev.get_image_memory_requirements(raw_img) };
        let mem_idx = self
            .adapter()
            .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.adapter()
                    .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
            .ok_or_else(|| {
                unsafe { vk_dev.destroy_image(raw_img, None) };
                GpuError::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            })?;
        let mut exp = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(raw_img);
        let mem = unsafe {
            vk_dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx)
                    .push_next(&mut exp)
                    .push_next(&mut ded),
                None,
            )?
        };
        unsafe { vk_dev.bind_image_memory(raw_img, mem, 0)? };
        let layout = unsafe {
            vk_dev.get_image_subresource_layout(
                raw_img,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };
        let raw_fd = unsafe {
            ext_mem.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(mem)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )?
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw_img, l);
        }
        Ok(ExportedDmaBuf {
            texture: Texture {
                inner: Arc::new(TextureInner {
                    device: self.clone(),
                    raw: raw_img,
                    memories: vec![mem],
                    owns_image: true,
                    format: desc.format,
                    swizzle,
                    dimension: TextureDimension::D2,
                    extent: Extent3D {
                        width: desc.width,
                        height: desc.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sync: Mutex::new(TextureSyncState::undefined()),
                }),
            },
            fd: unsafe { OwnedFd::from_raw_fd(raw_fd) },
            planes: vec![ExportedPlaneLayout {
                stride: layout.row_pitch as u32,
            }],
        })
    }

    pub fn create_exported_buffer(
        &self,
        desc: &ExternalBufferExportDescriptor<'_>,
    ) -> Result<ExportedBuffer, GpuError> {
        let ext_mem = self
            .inner
            .external_memory_fd
            .as_ref()
            .ok_or(GpuError::UnsupportedExtension("VK_KHR_external_memory_fd"))?;
        let ht = desc.handle_type.to_vk();
        let mut ext_buf = vk::ExternalMemoryBufferCreateInfo::default().handle_types(ht);
        let vk_dev = self.raw();
        let raw_buf = unsafe {
            vk_dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .push_next(&mut ext_buf)
                    .size(desc.size)
                    .usage(desc.usage.to_vk())
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )?
        };
        let req = unsafe { vk_dev.get_buffer_memory_requirements(raw_buf) };
        let mem_idx = self
            .adapter()
            .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .ok_or_else(|| {
                unsafe { vk_dev.destroy_buffer(raw_buf, None) };
                GpuError::Vulkan(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            })?;
        let mut exp = vk::ExportMemoryAllocateInfo::default().handle_types(ht);
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().buffer(raw_buf);
        let mem = unsafe {
            vk_dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx)
                    .push_next(&mut exp)
                    .push_next(&mut ded),
                None,
            )?
        };
        unsafe { vk_dev.bind_buffer_memory(raw_buf, mem, 0)? };
        let raw_fd = unsafe {
            ext_mem.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(mem)
                    .handle_type(ht),
            )?
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw_buf, l);
        }
        Ok(ExportedBuffer {
            buffer: Buffer {
                inner: Arc::new(BufferInner {
                    device: self.clone(),
                    raw: raw_buf,
                    memory: mem,
                    size: desc.size,
                    usage: desc.usage,
                    host_visible: false,
                }),
            },
            fd: unsafe { OwnedFd::from_raw_fd(raw_fd) },
            allocation_size: req.size,
        })
    }
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("size", &self.inner.size)
            .finish()
    }
}
