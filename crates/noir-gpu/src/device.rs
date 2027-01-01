//! Vulkan 1.4 direct KMS device with:
//! - `VK_KHR_incremental_present` (`VkPresentRegionsKHR`)
//! - `VK_NV_low_latency2` (NVIDIA Reflex via `noir-gpu-reflex`, strictly gated on `ReflexMode != Off`)
//! - `VK_KHR_present_mode_fifo_latest_ready` & `VK_KHR_present_id`
//! - DRM/KMS direct display swapchain & explicit sync (`TRANSFER | COLOR_ATTACHMENT_OUTPUT` acquire barrier)

use super::command::{CommandBuffer, CommandEncoder, ImageCopyBuffer, ImageCopyTexture};
use super::error::GpuError;
use super::resources::{
    Buffer, BufferDescriptor, BufferInitDescriptor, Sampler, SamplerDescriptor, Texture,
    TextureDescriptor, TextureInner, TextureSyncState, TextureView, TextureViewDescriptor,
};
use super::types::{
    BufferUsages, Extent2D, Extent3D, InstanceFlags, Origin3D, PowerPreference, PresentMode,
    TextureAspect, TextureDimension, TextureFormat, TextureLayout, TextureUsages,
};
use ash::{ext, khr, vk};
use noir_core::config::ReflexMode;
use noir_core::damage::DamageRect;
use noir_gpu_reflex::{
    LatencyMarker, LatencyStats, ReflexController, S_TYPE_LATENCY_SUBMISSION_PRESENT_ID_NV,
    S_TYPE_SWAPCHAIN_LATENCY_CREATE_INFO_NV, VK_KHR_INCREMENTAL_PRESENT_NAME,
    VK_KHR_PRESENT_ID_NAME, VK_KHR_PRESENT_MODE_FIFO_LATEST_READY_NAME, VK_KHR_PRESENT_WAIT_NAME,
    VK_NV_LOW_LATENCY_2_NAME, VkLatencySubmissionPresentIdNV, VkSwapchainLatencyCreateInfoNV,
};
use std::any::Any;
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, ptr, slice};
use tracing::{debug, error, info, warn};

pub(crate) type RetainedResource = Arc<dyn Any + Send + Sync>;

#[derive(Clone, Debug)]
pub struct InstanceDescriptor<'a> {
    pub application_name: &'a str,
    pub flags: InstanceFlags,
}
impl Default for InstanceDescriptor<'_> {
    fn default() -> Self {
        Self {
            application_name: "noir",
            flags: InstanceFlags::DIRECT_DISPLAY
                | if cfg!(debug_assertions) {
                    InstanceFlags::VALIDATION | InstanceFlags::DEBUG_UTILS
                } else {
                    InstanceFlags::empty()
                },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AdapterOptions {
    pub power_preference: PowerPreference,
}
#[derive(Clone, Debug, Default)]
pub struct DeviceDescriptor<'a> {
    pub label: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct AdapterLimits {
    pub device_name: String,
    pub device_type: vk::PhysicalDeviceType,
    pub api_version: u32,
    pub max_sampler_anisotropy: f32,
    pub sampler_anisotropy_supported: bool,
    pub supports_external_memory_fd: bool,
    pub supports_dmabuf: bool,
    pub supports_drm_modifiers: bool,
    pub supports_incremental_present: bool,
    pub supports_present_id: bool,
    pub supports_present_wait: bool,
    pub supports_fifo_latest_ready: bool,
    pub supports_low_latency2: bool,
    pub supports_maintenance12: bool,
    pub supports_timeline_semaphore: bool,
    pub supports_maintenance4: bool,
    pub supports_maintenance5: bool,
    pub supports_maintenance6: bool,
}

pub(crate) struct InstanceInner {
    pub entry: ash::Entry,
    pub raw: ash::Instance,
    pub debug_utils: Option<ext::debug_utils::Instance>,
    pub debug_messenger: vk::DebugUtilsMessengerEXT,
    pub display_khr: Option<khr::display::Instance>,
    pub surface_khr: khr::surface::Instance,
}
impl Drop for InstanceInner {
    fn drop(&mut self) {
        unsafe {
            if let Some(ref du) = self.debug_utils
                && self.debug_messenger != vk::DebugUtilsMessengerEXT::null()
            {
                du.destroy_debug_utils_messenger(self.debug_messenger, None);
            }
            self.raw.destroy_instance(None);
        }
    }
}

#[derive(Clone)]
pub struct Instance {
    pub(crate) inner: Arc<InstanceInner>,
}
impl Instance {
    pub fn create(desc: &InstanceDescriptor<'_>) -> Result<Self, GpuError> {
        let entry = ash::Entry::linked();
        let app_name = CString::new(desc.application_name).unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .engine_name(c"noir-gpu")
            .api_version(vk::API_VERSION_1_4);

        let avail = unsafe { entry.enumerate_instance_extension_properties(None)? };
        let has = |t: &CStr| {
            avail
                .iter()
                .any(|p| unsafe { CStr::from_ptr(p.extension_name.as_ptr()) == t })
        };

        let mut exts = Vec::new();
        let mut has_disp = false;
        if has(khr::surface::NAME) {
            exts.push(khr::surface::NAME.as_ptr());
        }
        if desc.flags.contains(InstanceFlags::DIRECT_DISPLAY) {
            if has(khr::display::NAME) {
                exts.push(khr::display::NAME.as_ptr());
                has_disp = true;
            }
            if has(ext::direct_mode_display::NAME) {
                exts.push(ext::direct_mode_display::NAME.as_ptr());
            }
            if has(ext::acquire_drm_display::NAME) {
                exts.push(ext::acquire_drm_display::NAME.as_ptr());
            }
            if has(khr::get_display_properties2::NAME) {
                exts.push(khr::get_display_properties2::NAME.as_ptr());
            }
        }

        let want_val = desc.flags.contains(InstanceFlags::VALIDATION)
            || std::env::var_os("NOIR_VK_VALIDATION").is_some();
        let mut layers = Vec::new();
        if want_val {
            let ls = unsafe { entry.enumerate_instance_layer_properties()? };
            if ls.iter().any(|l| unsafe {
                CStr::from_ptr(l.layer_name.as_ptr()) == c"VK_LAYER_KHRONOS_validation"
            }) {
                layers.push(c"VK_LAYER_KHRONOS_validation".as_ptr());
                info!("Enabled VK_LAYER_KHRONOS_validation");
            }
        }
        let has_du = (want_val || desc.flags.contains(InstanceFlags::DEBUG_UTILS))
            && has(ext::debug_utils::NAME);
        if has_du {
            exts.push(ext::debug_utils::NAME.as_ptr());
        }

        let mut msg_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(
                vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                    | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING,
            )
            .message_type(
                vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                    | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                    | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
            )
            .pfn_user_callback(Some(vk_debug_cb));

        let mut ci = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_layer_names(&layers)
            .enabled_extension_names(&exts);
        if has_du {
            ci = ci.push_next(&mut msg_info);
        }
        let raw = unsafe { entry.create_instance(&ci, None)? };
        let (debug_utils, debug_messenger) = if has_du {
            let loader = ext::debug_utils::Instance::new(&entry, &raw);
            let m = unsafe {
                loader
                    .create_debug_utils_messenger(&msg_info, None)
                    .unwrap_or(vk::DebugUtilsMessengerEXT::null())
            };
            (Some(loader), m)
        } else {
            (None, vk::DebugUtilsMessengerEXT::null())
        };
        Ok(Self {
            inner: Arc::new(InstanceInner {
                surface_khr: khr::surface::Instance::new(&entry, &raw),
                display_khr: has_disp.then(|| khr::display::Instance::new(&entry, &raw)),
                entry,
                raw,
                debug_utils,
                debug_messenger,
            }),
        })
    }

    pub fn enumerate_adapters(&self) -> Result<Vec<Adapter>, GpuError> {
        let pds = unsafe { self.inner.raw.enumerate_physical_devices()? };
        Ok(pds
            .into_iter()
            .map(|pd| Adapter::from_raw(self.clone(), pd))
            .collect())
    }

    pub fn request_adapter(&self, opts: &AdapterOptions) -> Result<Adapter, GpuError> {
        let mut adapters = self.enumerate_adapters()?;
        if adapters.is_empty() {
            return Err(GpuError::NoSuitableAdapter);
        }
        adapters.sort_by_key(|a| {
            let s = match (opts.power_preference, a.limits().device_type) {
                (PowerPreference::HighPerformance, vk::PhysicalDeviceType::DISCRETE_GPU) => 3,
                (PowerPreference::LowPower, vk::PhysicalDeviceType::INTEGRATED_GPU) => 3,
                (_, vk::PhysicalDeviceType::DISCRETE_GPU) => 2,
                (_, vk::PhysicalDeviceType::INTEGRATED_GPU) => 1,
                _ => 0,
            };
            std::cmp::Reverse(s)
        });
        Ok(adapters.remove(0))
    }

    pub fn create_display_surface(
        &self,
        desc: &DisplaySurfaceDescriptor<'_>,
    ) -> Result<Surface, GpuError> {
        let loader = self
            .inner
            .display_khr
            .as_ref()
            .ok_or(GpuError::UnsupportedExtension("VK_KHR_display"))?;
        let mode = desc
            .mode
            .or_else(|| desc.display.preferred_mode())
            .ok_or_else(|| GpuError::DisplayError("no valid mode".into()))?;
        let pd = desc.display.adapter.inner.physical_device;
        let planes = unsafe { loader.get_physical_device_display_plane_properties(pd)? };
        let (mut pi, mut si) = (0u32, 0u32);
        for (idx, p) in planes.iter().enumerate() {
            let sup = unsafe {
                loader
                    .get_display_plane_supported_displays(pd, idx as u32)
                    .unwrap_or_default()
            };
            if sup.contains(&desc.display.raw) {
                pi = idx as u32;
                si = p.current_stack_index;
                break;
            }
        }
        let ci = vk::DisplaySurfaceCreateInfoKHR::default()
            .display_mode(mode.raw)
            .plane_index(pi)
            .plane_stack_index(si)
            .transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .global_alpha(1.0)
            .alpha_mode(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            .image_extent(mode.extent().to_vk());
        let raw = unsafe { loader.create_display_plane_surface(&ci, None)? };
        Ok(Surface {
            inner: Arc::new(SurfaceInner {
                instance: self.clone(),
                raw,
            }),
        })
    }

    pub(crate) fn raw(&self) -> &ash::Instance {
        &self.inner.raw
    }
}

pub(crate) struct AdapterInner {
    pub instance: Instance,
    pub physical_device: vk::PhysicalDevice,
    pub limits: AdapterLimits,
    pub memory_properties: vk::PhysicalDeviceMemoryProperties,
    pub enabled_exts: Vec<&'static CStr>,
}

#[derive(Clone)]
pub struct Adapter {
    pub(crate) inner: Arc<AdapterInner>,
}
impl Adapter {
    fn from_raw(instance: Instance, pd: vk::PhysicalDevice) -> Self {
        let vk_inst = instance.raw();
        let props = unsafe { vk_inst.get_physical_device_properties(pd) };
        let feats = unsafe { vk_inst.get_physical_device_features(pd) };
        let mem_props = unsafe { vk_inst.get_physical_device_memory_properties(pd) };
        let avail = unsafe {
            vk_inst
                .enumerate_device_extension_properties(pd)
                .unwrap_or_default()
        };
        let has = |t: &CStr| {
            avail
                .iter()
                .any(|p| unsafe { CStr::from_ptr(p.extension_name.as_ptr()) == t })
        };

        let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut f14 = vk::PhysicalDeviceVulkan14Features::default();
        let mut fm12 = vk::PhysicalDeviceMaintenance12FeaturesKHR::default();
        let has_m12 = has(vk::KHR_MAINTENANCE_12_EXTENSION_NAME);
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut f12)
            .push_next(&mut f13)
            .push_next(&mut f14);
        if has_m12 {
            f2 = f2.push_next(&mut fm12);
        }
        unsafe { vk_inst.get_physical_device_features2(pd, &mut f2) };

        let supports_external_memory_fd = has(khr::external_memory_fd::NAME);
        let supports_dmabuf = has(ext::external_memory_dma_buf::NAME);
        let supports_drm_modifiers = has(ext::image_drm_format_modifier::NAME);
        let supports_incremental_present = has(VK_KHR_INCREMENTAL_PRESENT_NAME);
        let supports_present_id = has(VK_KHR_PRESENT_ID_NAME);
        let supports_present_wait = has(VK_KHR_PRESENT_WAIT_NAME);
        let supports_fifo_latest_ready = has(VK_KHR_PRESENT_MODE_FIFO_LATEST_READY_NAME);
        let supports_low_latency2 = has(VK_NV_LOW_LATENCY_2_NAME)
            && supports_present_id
            && f12.timeline_semaphore == vk::TRUE;
        let supports_maintenance12 = has_m12 && fm12.maintenance12 == vk::TRUE;

        let mut enabled_exts = Vec::new();
        for (ok, name) in [
            (has(khr::swapchain::NAME), khr::swapchain::NAME),
            (supports_external_memory_fd, khr::external_memory_fd::NAME),
            (supports_dmabuf, ext::external_memory_dma_buf::NAME),
            (supports_drm_modifiers, ext::image_drm_format_modifier::NAME),
            (
                supports_incremental_present,
                VK_KHR_INCREMENTAL_PRESENT_NAME,
            ),
            (supports_present_id, VK_KHR_PRESENT_ID_NAME),
            (supports_present_wait, VK_KHR_PRESENT_WAIT_NAME),
            (
                supports_fifo_latest_ready,
                VK_KHR_PRESENT_MODE_FIFO_LATEST_READY_NAME,
            ),
            (supports_low_latency2, VK_NV_LOW_LATENCY_2_NAME),
            (
                supports_maintenance12,
                vk::KHR_MAINTENANCE_12_EXTENSION_NAME,
            ),
        ] {
            if ok {
                enabled_exts.push(name);
            }
        }

        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Self {
            inner: Arc::new(AdapterInner {
                instance,
                physical_device: pd,
                limits: AdapterLimits {
                    device_name: name,
                    device_type: props.device_type,
                    api_version: props.api_version,
                    max_sampler_anisotropy: props.limits.max_sampler_anisotropy,
                    sampler_anisotropy_supported: feats.sampler_anisotropy == vk::TRUE,
                    supports_external_memory_fd,
                    supports_dmabuf,
                    supports_drm_modifiers,
                    supports_incremental_present,
                    supports_present_id,
                    supports_present_wait,
                    supports_fifo_latest_ready,
                    supports_low_latency2,
                    supports_maintenance12,
                    supports_timeline_semaphore: f12.timeline_semaphore == vk::TRUE,
                    supports_maintenance4: f13.maintenance4 == vk::TRUE,
                    supports_maintenance5: f14.maintenance5 == vk::TRUE,
                    supports_maintenance6: f14.maintenance6 == vk::TRUE,
                },
                memory_properties: mem_props,
                enabled_exts,
            }),
        }
    }
    pub fn instance(&self) -> &Instance {
        &self.inner.instance
    }
    pub fn limits(&self) -> &AdapterLimits {
        &self.inner.limits
    }
    pub fn supports_linear_blit(&self, format: TextureFormat) -> bool {
        let vk_fmt = format.to_vk_format();
        let mut props2 = vk::FormatProperties2::default();
        unsafe {
            self.instance()
                .raw()
                .get_physical_device_format_properties2(
                    self.inner.physical_device,
                    vk_fmt,
                    &mut props2,
                );
        }
        let req = vk::FormatFeatureFlags::TRANSFER_SRC
            | vk::FormatFeatureFlags::TRANSFER_DST
            | vk::FormatFeatureFlags::BLIT_SRC
            | vk::FormatFeatureFlags::BLIT_DST
            | vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        props2
            .format_properties
            .optimal_tiling_features
            .contains(req)
    }
    pub fn enumerate_displays(&self) -> Result<Vec<PhysicalDisplay>, GpuError> {
        let loader = self
            .inner
            .instance
            .inner
            .display_khr
            .as_ref()
            .ok_or(GpuError::UnsupportedExtension("VK_KHR_display"))?;
        let raw =
            unsafe { loader.get_physical_device_display_properties(self.inner.physical_device)? };
        Ok(raw
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                let modes = unsafe {
                    loader
                        .get_display_mode_properties(self.inner.physical_device, p.display)
                        .unwrap_or_default()
                }
                .into_iter()
                .map(|m| DisplayMode {
                    width: m.parameters.visible_region.width,
                    height: m.parameters.visible_region.height,
                    refresh_millihertz: m.parameters.refresh_rate,
                    raw: m.display_mode,
                })
                .collect();
                let name = if p.display_name.is_null() {
                    format!("Display-{i}")
                } else {
                    unsafe { CStr::from_ptr(p.display_name) }
                        .to_string_lossy()
                        .into_owned()
                };
                PhysicalDisplay {
                    adapter: self.clone(),
                    raw: p.display,
                    name,
                    physical_width_mm: p.physical_dimensions.width,
                    physical_height_mm: p.physical_dimensions.height,
                    modes,
                }
            })
            .collect())
    }
    pub fn request_device(&self, desc: &DeviceDescriptor<'_>) -> Result<(Device, Queue), GpuError> {
        Device::create(self, desc)
    }
    pub(crate) fn find_memory_type(
        &self,
        bits: u32,
        flags: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        (0..self.inner.memory_properties.memory_type_count).find(|&i| {
            (bits & (1 << i)) != 0
                && self.inner.memory_properties.memory_types[i as usize]
                    .property_flags
                    .contains(flags)
        })
    }
}

#[derive(Clone, Debug)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_millihertz: u32,
    pub(crate) raw: vk::DisplayModeKHR,
}
impl DisplayMode {
    pub const fn extent(&self) -> Extent2D {
        Extent2D::new(self.width, self.height)
    }
}

#[derive(Clone)]
pub struct PhysicalDisplay {
    pub(crate) adapter: Adapter,
    pub(crate) raw: vk::DisplayKHR,
    pub name: String,
    pub physical_width_mm: u32,
    pub physical_height_mm: u32,
    pub modes: Vec<DisplayMode>,
}
impl fmt::Debug for PhysicalDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhysicalDisplay")
            .field("name", &self.name)
            .field("modes", &self.modes.len())
            .finish()
    }
}
impl PhysicalDisplay {
    pub fn preferred_mode(&self) -> Option<&DisplayMode> {
        self.modes.iter().max_by_key(|m| {
            (
                u64::from(m.width) * u64::from(m.height),
                m.refresh_millihertz,
            )
        })
    }
}

#[derive(Clone, Debug)]
pub struct DisplaySurfaceDescriptor<'a> {
    pub display: &'a PhysicalDisplay,
    pub mode: Option<&'a DisplayMode>,
}

pub(crate) struct DescriptorPoolAllocator {
    pools: Vec<vk::DescriptorPool>,
}
impl DescriptorPoolAllocator {
    fn new() -> Self {
        Self { pools: Vec::new() }
    }
    pub fn allocate(
        &mut self,
        dev: &ash::Device,
        layout: vk::DescriptorSetLayout,
    ) -> Result<(vk::DescriptorPool, vk::DescriptorSet), GpuError> {
        for &pool in self.pools.iter().rev() {
            match unsafe {
                dev.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(pool)
                        .set_layouts(slice::from_ref(&layout)),
                )
            } {
                Ok(sets) => return Ok((pool, sets[0])),
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {
                    continue;
                }
                Err(e) => return Err(GpuError::from(e)),
            }
        }
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLED_IMAGE,
                descriptor_count: 128,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 64,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLER,
                descriptor_count: 64,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::UNIFORM_BUFFER,
                descriptor_count: 128,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 128,
            },
        ];
        let np = unsafe {
            dev.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(128)
                    .pool_sizes(&sizes),
                None,
            )?
        };
        self.pools.push(np);
        let sets = unsafe {
            dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(np)
                    .set_layouts(slice::from_ref(&layout)),
            )?
        };
        Ok((np, sets[0]))
    }
}

pub(crate) struct CommandPoolEntry {
    pub pool: vk::CommandPool,
    pub buffer: vk::CommandBuffer,
}
pub(crate) struct CommandPoolCache {
    qfi: u32,
    free: Vec<CommandPoolEntry>,
}
impl CommandPoolCache {
    fn new(qfi: u32) -> Self {
        Self {
            qfi,
            free: Vec::new(),
        }
    }
    pub fn acquire(&mut self, dev: &ash::Device) -> Result<CommandPoolEntry, GpuError> {
        if let Some(e) = self.free.pop() {
            unsafe { dev.reset_command_pool(e.pool, vk::CommandPoolResetFlags::empty())? };
            return Ok(e);
        }
        let pool = unsafe {
            dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(self.qfi)
                    .flags(vk::CommandPoolCreateFlags::TRANSIENT),
                None,
            )?
        };
        let buffer = unsafe {
            dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0]
        };
        Ok(CommandPoolEntry { pool, buffer })
    }
    pub fn release(&mut self, e: CommandPoolEntry) {
        self.free.push(e);
    }
}

pub(crate) struct DeviceInner {
    pub adapter: Adapter,
    pub raw: ash::Device,
    pub debug_utils: Option<ext::debug_utils::Device>,
    pub external_memory_fd: Option<khr::external_memory_fd::Device>,
    pub swapchain_loader: khr::swapchain::Device,
    pub descriptor_allocator: Mutex<DescriptorPoolAllocator>,
    pub command_pools: Mutex<CommandPoolCache>,
    pub free_fences: Mutex<Vec<vk::Fence>>,
    pub reflex: Mutex<ReflexController>,
}
impl Drop for DeviceInner {
    fn drop(&mut self) {
        unsafe {
            let _ = self.raw.device_wait_idle();
            if let Ok(mut r) = self.reflex.lock() {
                r.destroy(&self.raw);
            }
            if let Ok(mut fs) = self.free_fences.lock() {
                for f in fs.drain(..) {
                    self.raw.destroy_fence(f, None);
                }
            }
            if let Ok(mut ps) = self.command_pools.lock() {
                for e in ps.free.drain(..) {
                    self.raw.destroy_command_pool(e.pool, None);
                }
            }
            if let Ok(mut da) = self.descriptor_allocator.lock() {
                for p in da.pools.drain(..) {
                    self.raw.destroy_descriptor_pool(p, None);
                }
            }
            self.raw.destroy_device(None);
        }
    }
}

#[derive(Clone)]
pub struct Device {
    pub(crate) inner: Arc<DeviceInner>,
}
impl Device {
    fn create(adapter: &Adapter, desc: &DeviceDescriptor<'_>) -> Result<(Self, Queue), GpuError> {
        let vk_inst = adapter.instance().raw();
        let fams = unsafe {
            vk_inst.get_physical_device_queue_family_properties(adapter.inner.physical_device)
        };
        let qfi = fams
            .iter()
            .position(|f| {
                f.queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .or_else(|| {
                fams.iter()
                    .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            })
            .ok_or(GpuError::NoGraphicsQueueFamily)? as u32;

        let lim = adapter.limits();
        let prio = [1.0f32];
        let mut qi = vk::DeviceQueueCreateInfo::default().queue_family_index(qfi);
        if lim.supports_maintenance12 {
            qi.queue_count = 1;
            qi.p_queue_priorities = ptr::null();
        } else {
            qi = qi.queue_priorities(&prio);
        }

        let ext_ptrs: Vec<*const i8> = adapter
            .inner
            .enabled_exts
            .iter()
            .map(|n| n.as_ptr())
            .collect();
        let en_feats = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(lim.sampler_anisotropy_supported);
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(lim.supports_timeline_semaphore);
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true)
            .maintenance4(lim.supports_maintenance4);
        let mut f14 = vk::PhysicalDeviceVulkan14Features::default()
            .maintenance5(lim.supports_maintenance5)
            .maintenance6(lim.supports_maintenance6);
        let mut fm12 = vk::PhysicalDeviceMaintenance12FeaturesKHR::default().maintenance12(true);
        let mut fpid =
            vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(lim.supports_present_id);
        let mut fpwait = vk::PhysicalDevicePresentWaitFeaturesKHR::default()
            .present_wait(lim.supports_present_wait);

        let mut ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(slice::from_ref(&qi))
            .enabled_extension_names(&ext_ptrs)
            .enabled_features(&en_feats)
            .push_next(&mut f12)
            .push_next(&mut f13)
            .push_next(&mut f14);
        if lim.supports_maintenance12 {
            ci = ci.push_next(&mut fm12);
        }
        if lim.supports_present_id {
            ci = ci.push_next(&mut fpid);
        }
        if lim.supports_present_wait {
            ci = ci.push_next(&mut fpwait);
        }

        let raw = unsafe { vk_inst.create_device(adapter.inner.physical_device, &ci, None)? };
        let raw_q = unsafe { raw.get_device_queue(qfi, 0) };
        let reflex =
            ReflexController::new(vk_inst, &raw, lim.supports_low_latency2, ReflexMode::Off);

        info!(
            device = %lim.device_name,
            incremental_present = lim.supports_incremental_present,
            reflex = lim.supports_low_latency2,
            fifo_latest_ready = lim.supports_fifo_latest_ready,
            present_id = lim.supports_present_id,
            "Initialized Vulkan 1.4 device"
        );

        let device = Self {
            inner: Arc::new(DeviceInner {
                adapter: adapter.clone(),
                debug_utils: adapter
                    .instance()
                    .inner
                    .debug_utils
                    .as_ref()
                    .map(|_| ext::debug_utils::Device::new(vk_inst, &raw)),
                external_memory_fd: lim
                    .supports_external_memory_fd
                    .then(|| khr::external_memory_fd::Device::new(vk_inst, &raw)),
                swapchain_loader: khr::swapchain::Device::new(vk_inst, &raw),
                raw,
                descriptor_allocator: Mutex::new(DescriptorPoolAllocator::new()),
                command_pools: Mutex::new(CommandPoolCache::new(qfi)),
                free_fences: Mutex::new(Vec::new()),
                reflex: Mutex::new(reflex),
            }),
        };
        if let Some(l) = desc.label {
            device.set_debug_name(device.inner.raw.handle(), l);
        }
        let queue = Queue {
            inner: Arc::new(QueueInner {
                device: device.clone(),
                raw: raw_q,
                in_flight: Mutex::new(VecDeque::new()),
            }),
        };
        Ok((device, queue))
    }

    pub fn adapter(&self) -> &Adapter {
        &self.inner.adapter
    }
    pub fn create_command_encoder(&self, label: Option<&str>) -> Result<CommandEncoder, GpuError> {
        CommandEncoder::new(self.clone(), label)
    }
    pub fn create_buffer(&self, desc: &BufferDescriptor<'_>) -> Result<Buffer, GpuError> {
        Buffer::new(self, desc)
    }
    pub fn create_buffer_init(
        &self,
        q: &Queue,
        desc: &BufferInitDescriptor<'_>,
    ) -> Result<Buffer, GpuError> {
        let buf = self.create_buffer(&BufferDescriptor {
            label: desc.label,
            size: (desc.contents.len() as u64).max(4),
            usage: desc.usage | BufferUsages::COPY_DESTINATION,
            mapped_at_creation: false,
        })?;
        if !desc.contents.is_empty() {
            q.write_buffer(&buf, 0, desc.contents)?;
        }
        Ok(buf)
    }
    pub fn create_texture(&self, desc: &TextureDescriptor<'_>) -> Result<Texture, GpuError> {
        Texture::new(self, desc)
    }
    pub fn create_sampler(&self, desc: &SamplerDescriptor<'_>) -> Result<Sampler, GpuError> {
        Sampler::new(self, desc)
    }

    pub fn reflex_enabled(&self) -> bool {
        self.inner.reflex.lock().unwrap().is_enabled()
    }
    pub fn reflex_set_mode_only(&self, mode: ReflexMode) {
        self.inner.reflex.lock().unwrap().set_mode_only(mode);
    }
    pub fn reflex_apply_mode(&self, swapchain: &Swapchain, mode: ReflexMode) {
        self.inner
            .reflex
            .lock()
            .unwrap()
            .apply_mode(self.raw(), swapchain.raw, mode);
    }
    pub fn reflex_sleep(&self, swapchain: &Swapchain) {
        self.inner
            .reflex
            .lock()
            .unwrap()
            .sleep(self.raw(), swapchain.raw);
    }
    pub fn reflex_begin_frame(&self, swapchain: &Swapchain) -> u64 {
        let mut r = self.inner.reflex.lock().unwrap();
        let pid = r.next_frame();
        r.set_marker(self.raw(), swapchain.raw, LatencyMarker::SimStart);
        pid
    }
    pub fn reflex_mark(&self, swapchain: &Swapchain, marker: LatencyMarker) {
        self.inner
            .reflex
            .lock()
            .unwrap()
            .set_marker(self.raw(), swapchain.raw, marker);
    }
    pub fn reflex_timings(&self, swapchain: &Swapchain) -> LatencyStats {
        self.inner
            .reflex
            .lock()
            .unwrap()
            .poll_timings(self.raw(), swapchain.raw)
    }
    pub fn reflex_check_idle_zero(&self) -> bool {
        self.inner.reflex.lock().unwrap().check_idle_zero()
    }
    pub fn reflex_has_nonzero_fps(&self) -> bool {
        self.inner.reflex.lock().unwrap().has_nonzero_fps()
    }

    pub(crate) fn acquire_fence(&self) -> Result<vk::Fence, GpuError> {
        if let Some(f) = self.inner.free_fences.lock().unwrap().pop() {
            unsafe { self.inner.raw.reset_fences(slice::from_ref(&f))? };
            return Ok(f);
        }
        Ok(unsafe {
            self.inner
                .raw
                .create_fence(&vk::FenceCreateInfo::default(), None)?
        })
    }
    pub(crate) fn recycle_fence(&self, f: vk::Fence) {
        self.inner.free_fences.lock().unwrap().push(f);
    }
    pub(crate) fn set_debug_name<H: vk::Handle>(&self, h: H, label: &str) {
        let (Some(du), Ok(cl)) = (&self.inner.debug_utils, CString::new(label)) else {
            return;
        };
        let mut info = vk::DebugUtilsObjectNameInfoEXT::default().object_name(&cl);
        info.object_type = H::TYPE;
        info.object_handle = h.as_raw();
        unsafe {
            let _ = du.set_debug_utils_object_name(&info);
        }
    }
    pub(crate) fn raw(&self) -> &ash::Device {
        &self.inner.raw
    }
}

struct SubmittedBatch {
    fence: vk::Fence,
    entries: Vec<CommandPoolEntry>,
    retained: Vec<RetainedResource>,
}
pub(crate) struct QueueInner {
    pub device: Device,
    pub raw: vk::Queue,
    in_flight: Mutex<VecDeque<SubmittedBatch>>,
}
impl Drop for QueueInner {
    fn drop(&mut self) {
        let mut batches = self.in_flight.lock().unwrap();
        let dev = self.device.raw();
        while let Some(b) = batches.pop_front() {
            unsafe {
                let _ = dev.wait_for_fences(&[b.fence], true, u64::MAX);
            }
            self.device.recycle_fence(b.fence);
            let mut ps = self.device.inner.command_pools.lock().unwrap();
            for e in b.entries {
                ps.release(e);
            }
        }
    }
}

#[derive(Clone)]
pub struct Queue {
    pub(crate) inner: Arc<QueueInner>,
}
impl Queue {
    pub fn has_in_flight(&self) -> bool {
        !self.inner.in_flight.lock().unwrap().is_empty()
    }
    /// Polls completed fences and returns the number of finished batches.
    pub fn poll(&self) -> Result<usize, GpuError> {
        let dev = self.inner.device.raw();
        let mut batches = self.inner.in_flight.lock().unwrap();
        let mut done = 0usize;
        while let Some(front) = batches.front() {
            match unsafe { dev.get_fence_status(front.fence) } {
                Ok(true) => {
                    let b = batches.pop_front().unwrap();
                    self.inner.device.recycle_fence(b.fence);
                    let mut ps = self.inner.device.inner.command_pools.lock().unwrap();
                    for e in b.entries {
                        ps.release(e);
                    }
                    drop(b.retained);
                    done += 1;
                }
                Ok(false) => break,
                Err(e) => return Err(GpuError::from(e)),
            }
        }
        Ok(done)
    }
    pub fn wait_idle(&self) -> Result<(), GpuError> {
        unsafe { self.inner.device.raw().queue_wait_idle(self.inner.raw)? };
        let _ = self.poll()?;
        Ok(())
    }
    pub fn submit<I: IntoIterator<Item = CommandBuffer>>(&self, cmds: I) -> Result<(), GpuError> {
        let _ = self.poll()?;
        let buffers: Vec<CommandBuffer> = cmds.into_iter().collect();
        if buffers.is_empty() {
            return Ok(());
        }
        let fence = self.inner.device.acquire_fence()?;
        let mut infos = Vec::with_capacity(buffers.len());
        let mut entries = Vec::with_capacity(buffers.len());
        let mut retained = Vec::new();
        let mut states = Vec::new();
        for mut c in buffers {
            let e = c.take_entry();
            infos.push(vk::CommandBufferSubmitInfo::default().command_buffer(e.buffer));
            entries.push(e);
            retained.append(&mut c.retained);
            states.append(&mut c.final_states);
        }
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&infos);
        if let Err(err) = unsafe {
            self.inner
                .device
                .raw()
                .queue_submit2(self.inner.raw, slice::from_ref(&submit), fence)
        } {
            self.inner.device.recycle_fence(fence);
            let mut ps = self.inner.device.inner.command_pools.lock().unwrap();
            for e in entries {
                ps.release(e);
            }
            return Err(GpuError::from(err));
        }
        for (t, s) in states {
            *t.inner.sync.lock().unwrap() = s;
        }
        self.inner
            .in_flight
            .lock()
            .unwrap()
            .push_back(SubmittedBatch {
                fence,
                entries,
                retained,
            });
        Ok(())
    }

    pub fn submit_and_present_with_damage<I: IntoIterator<Item = CommandBuffer>>(
        &self,
        cmds: I,
        mut frame: SwapchainFrame,
        damage_rects: &[DamageRect],
        incremental_present: bool,
        present_id: u64,
    ) -> Result<PresentStatus, GpuError> {
        let _ = self.poll()?;
        let mut buffers: Vec<CommandBuffer> = cmds.into_iter().collect();
        let last_state = buffers
            .iter()
            .rev()
            .find_map(|c| {
                c.final_states
                    .iter()
                    .rev()
                    .find(|(t, _)| t.inner.raw == frame.texture().inner.raw)
                    .map(|(_, s)| *s)
            })
            .unwrap_or_else(|| *frame.texture().inner.sync.lock().unwrap());
        if last_state.layout != TextureLayout::PresentSource {
            let mut enc = self
                .inner
                .device
                .create_command_encoder(Some("to_present"))?;
            enc.transition(frame.texture(), last_state, TextureLayout::PresentSource);
            buffers.push(enc.finish()?);
        }

        let fence = self.inner.device.acquire_fence()?;
        let mut infos = Vec::with_capacity(buffers.len());
        let mut entries = Vec::with_capacity(buffers.len());
        let mut retained = Vec::new();
        let mut states = Vec::new();
        for mut c in buffers {
            let e = c.take_entry();
            infos.push(vk::CommandBufferSubmitInfo::default().command_buffer(e.buffer));
            entries.push(e);
            retained.append(&mut c.retained);
            states.append(&mut c.final_states);
        }
        let wait_info = vk::SemaphoreSubmitInfo::default()
            .semaphore(frame.acquire_sem)
            .stage_mask(
                vk::PipelineStageFlags2::TRANSFER
                    | vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
            );
        let sig_info = vk::SemaphoreSubmitInfo::default()
            .semaphore(frame.render_sem)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS);
        let mut submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(slice::from_ref(&wait_info))
            .command_buffer_infos(&infos)
            .signal_semaphore_infos(slice::from_ref(&sig_info));

        let lim = self.inner.device.adapter().limits();
        let reflex_active = lim.supports_low_latency2 && self.inner.device.reflex_enabled();
        let reflex_pid = VkLatencySubmissionPresentIdNV {
            s_type: S_TYPE_LATENCY_SUBMISSION_PRESENT_ID_NV,
            p_next: ptr::null(),
            present_id,
        };
        if reflex_active {
            submit.p_next = (&reflex_pid as *const VkLatencySubmissionPresentIdNV).cast();
        }

        if reflex_active {
            self.inner.device.inner.reflex.lock().unwrap().set_marker(
                self.inner.device.raw(),
                frame.swapchain_raw,
                LatencyMarker::RenderSubmitStart,
            );
        }
        let submit_res = unsafe {
            self.inner
                .device
                .raw()
                .queue_submit2(self.inner.raw, slice::from_ref(&submit), fence)
        };
        if reflex_active {
            self.inner.device.inner.reflex.lock().unwrap().set_marker(
                self.inner.device.raw(),
                frame.swapchain_raw,
                LatencyMarker::RenderSubmitEnd,
            );
        }
        if let Err(err) = submit_res {
            self.inner.device.recycle_fence(fence);
            let mut ps = self.inner.device.inner.command_pools.lock().unwrap();
            for e in entries {
                ps.release(e);
            }
            return Err(GpuError::from(err));
        }
        for (t, s) in states {
            *t.inner.sync.lock().unwrap() = s;
        }
        self.inner
            .in_flight
            .lock()
            .unwrap()
            .push_back(SubmittedBatch {
                fence,
                entries,
                retained,
            });

        let rect_layers: Vec<vk::RectLayerKHR> = damage_rects
            .iter()
            .map(|r| vk::RectLayerKHR {
                offset: vk::Offset2D {
                    x: r.x as i32,
                    y: r.y as i32,
                },
                extent: vk::Extent2D {
                    width: r.width,
                    height: r.height,
                },
                layer: 0,
            })
            .collect();
        let region = [vk::PresentRegionKHR::default().rectangles(&rect_layers)];
        let mut present_regions = vk::PresentRegionsKHR::default().regions(&region);
        let pids = [present_id];
        let mut present_id_info = vk::PresentIdKHR::default().present_ids(&pids);

        let mut pi = vk::PresentInfoKHR::default()
            .wait_semaphores(slice::from_ref(&frame.render_sem))
            .swapchains(slice::from_ref(&frame.swapchain_raw))
            .image_indices(slice::from_ref(&frame.image_index));

        if incremental_present && lim.supports_incremental_present && !rect_layers.is_empty() {
            pi = pi.push_next(&mut present_regions);
        }
        if lim.supports_present_id {
            pi = pi.push_next(&mut present_id_info);
        }

        if reflex_active {
            self.inner.device.inner.reflex.lock().unwrap().set_marker(
                self.inner.device.raw(),
                frame.swapchain_raw,
                LatencyMarker::PresentStart,
            );
        }
        let res = unsafe {
            self.inner
                .device
                .inner
                .swapchain_loader
                .queue_present(self.inner.raw, &pi)
        };
        if reflex_active {
            self.inner.device.inner.reflex.lock().unwrap().set_marker(
                self.inner.device.raw(),
                frame.swapchain_raw,
                LatencyMarker::PresentEnd,
            );
        }
        frame.presented = true;
        match res {
            Ok(false) => Ok(PresentStatus::Ok),
            Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(PresentStatus::OutOfDate),
            Err(e) => Err(GpuError::from(e)),
        }
    }

    pub fn write_buffer(&self, buf: &Buffer, off: u64, data: &[u8]) -> Result<(), GpuError> {
        if data.is_empty() {
            return Ok(());
        }
        if buf.is_host_visible() {
            buf.map_range_mut(off, data.len() as u64)?
                .as_bytes_mut()
                .copy_from_slice(data);
            return Ok(());
        }
        let st = self.inner.device.create_buffer(&BufferDescriptor {
            label: Some("wb_staging"),
            size: data.len() as u64,
            usage: BufferUsages::MAP_WRITE | BufferUsages::COPY_SOURCE,
            mapped_at_creation: true,
        })?;
        st.map_mut()?.as_bytes_mut().copy_from_slice(data);
        let mut enc = self.inner.device.create_command_encoder(Some("wb"))?;
        enc.copy_buffer_to_buffer(&st, 0, buf, off, data.len() as u64)?;
        self.submit([enc.finish()?])
    }

    pub fn write_texture(
        &self,
        tex: &Texture,
        mip: u32,
        origin: Origin3D,
        extent: Extent3D,
        bpr: u32,
        data: &[u8],
    ) -> Result<(), GpuError> {
        let st = self.inner.device.create_buffer(&BufferDescriptor {
            label: Some("wt_staging"),
            size: data.len() as u64,
            usage: BufferUsages::MAP_WRITE | BufferUsages::COPY_SOURCE,
            mapped_at_creation: true,
        })?;
        st.map_mut()?.as_bytes_mut().copy_from_slice(data);
        let mut enc = self.inner.device.create_command_encoder(Some("wt"))?;
        enc.copy_buffer_to_texture(
            ImageCopyBuffer {
                buffer: &st,
                offset: 0,
                bytes_per_row: Some(bpr),
                rows_per_image: Some(extent.height),
            },
            ImageCopyTexture {
                texture: tex,
                mip_level: mip,
                origin,
                aspect: TextureAspect::All,
            },
            extent,
        )?;
        self.submit([enc.finish()?])
    }

    pub fn readback_texture_region(
        &self,
        tex: &Texture,
        mip: u32,
        origin: Origin3D,
        extent: Extent3D,
    ) -> Result<Vec<u8>, GpuError> {
        let bpp = tex
            .format()
            .bytes_per_pixel()
            .ok_or(GpuError::UnsupportedFormat(tex.format()))?;
        let sz = u64::from(extent.width)
            * u64::from(extent.height)
            * u64::from(extent.depth_or_array_layers)
            * u64::from(bpp);
        let st = self.inner.device.create_buffer(&BufferDescriptor {
            label: Some("rb_staging"),
            size: sz,
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DESTINATION,
            mapped_at_creation: false,
        })?;
        let mut enc = self.inner.device.create_command_encoder(Some("rb"))?;
        enc.copy_texture_to_buffer(
            ImageCopyTexture {
                texture: tex,
                mip_level: mip,
                origin,
                aspect: TextureAspect::All,
            },
            ImageCopyBuffer {
                buffer: &st,
                offset: 0,
                bytes_per_row: Some(extent.width * bpp),
                rows_per_image: Some(extent.height),
            },
            extent,
        )?;
        self.submit([enc.finish()?])?;
        self.wait_idle()?;
        Ok(st.map()?.as_bytes().to_vec())
    }
}

pub(crate) struct SurfaceInner {
    pub instance: Instance,
    pub raw: vk::SurfaceKHR,
}
impl Drop for SurfaceInner {
    fn drop(&mut self) {
        unsafe {
            self.instance
                .inner
                .surface_khr
                .destroy_surface(self.raw, None)
        };
    }
}
#[derive(Clone)]
pub struct Surface {
    pub(crate) inner: Arc<SurfaceInner>,
}
impl Surface {
    pub fn create_swapchain(
        &self,
        dev: &Device,
        cfg: &SurfaceConfiguration,
    ) -> Result<Swapchain, GpuError> {
        Swapchain::create(dev, self, cfg)
    }
}

#[derive(Clone, Debug)]
pub struct SurfaceConfiguration {
    pub width: u32,
    pub height: u32,
    pub format: TextureFormat,
    pub present_mode: PresentMode,
    pub usage: TextureUsages,
    pub desired_latency: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentStatus {
    Ok,
    OutOfDate,
}
pub enum AcquireOutcome {
    Ok(SwapchainFrame),
    Suboptimal(SwapchainFrame),
    OutOfDate,
}

pub struct SwapchainFrame {
    pub(crate) image_index: u32,
    pub(crate) swapchain_raw: vk::SwapchainKHR,
    pub(crate) acquire_sem: vk::Semaphore,
    pub(crate) render_sem: vk::Semaphore,
    texture: Texture,
    view: TextureView,
    pub(crate) presented: bool,
}
impl SwapchainFrame {
    pub fn image_index(&self) -> usize {
        self.image_index as usize
    }
    pub fn texture(&self) -> &Texture {
        &self.texture
    }
    pub fn view(&self) -> &TextureView {
        &self.view
    }
}
impl Drop for SwapchainFrame {
    fn drop(&mut self) {
        if !self.presented {
            warn!(idx = self.image_index, "SwapchainFrame dropped unpresented");
        }
    }
}

pub struct Swapchain {
    device: Device,
    surface: Surface,
    pub(crate) raw: vk::SwapchainKHR,
    cfg: SurfaceConfiguration,
    textures: Vec<Texture>,
    views: Vec<TextureView>,
    acquire_sems: Vec<vk::Semaphore>,
    render_sems: Vec<vk::Semaphore>,
    cursor: usize,
}

impl Swapchain {
    fn create(
        device: &Device,
        surface: &Surface,
        cfg: &SurfaceConfiguration,
    ) -> Result<Self, GpuError> {
        let mut sc = Self {
            device: device.clone(),
            surface: surface.clone(),
            raw: vk::SwapchainKHR::null(),
            cfg: cfg.clone(),
            textures: Vec::new(),
            views: Vec::new(),
            acquire_sems: Vec::new(),
            render_sems: Vec::new(),
            cursor: 0,
        };
        sc.reconfigure(cfg)?;
        Ok(sc)
    }
    pub fn configuration(&self) -> &SurfaceConfiguration {
        &self.cfg
    }
    pub fn extent(&self) -> Extent2D {
        Extent2D::new(self.cfg.width, self.cfg.height)
    }
    pub fn format(&self) -> TextureFormat {
        self.cfg.format
    }
    pub fn image_count(&self) -> usize {
        self.textures.len()
    }

    pub fn reconfigure(&mut self, cfg: &SurfaceConfiguration) -> Result<(), GpuError> {
        let vk_dev = self.device.raw();
        let sc_loader = &self.device.inner.swapchain_loader;
        let surf_loader = &self.surface.inner.instance.inner.surface_khr;
        let pd = self.device.adapter().inner.physical_device;
        unsafe { vk_dev.device_wait_idle()? };

        let caps = unsafe {
            surf_loader.get_physical_device_surface_capabilities(pd, self.surface.inner.raw)?
        };
        let fmts =
            unsafe { surf_loader.get_physical_device_surface_formats(pd, self.surface.inner.raw)? };
        let modes = unsafe {
            surf_loader.get_physical_device_surface_present_modes(pd, self.surface.inner.raw)?
        };
        let vk_fmt = cfg.format.to_vk_format();
        let color_space = fmts
            .iter()
            .find(|f| f.format == vk_fmt)
            .map_or(vk::ColorSpaceKHR::SRGB_NONLINEAR, |f| f.color_space);

        let desired = cfg.present_mode.to_vk();
        let present_mode = if modes.contains(&desired) {
            desired
        } else if modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else if modes.contains(&PresentMode::FifoLatestReady.to_vk()) {
            PresentMode::FifoLatestReady.to_vk()
        } else {
            vk::PresentModeKHR::FIFO
        };

        let mut min_images = caps.min_image_count.max(cfg.desired_latency.max(2));
        if caps.max_image_count > 0 {
            min_images = min_images.min(caps.max_image_count);
        }
        let extent = if caps.current_extent.width != u32::MAX {
            Extent2D::new(caps.current_extent.width, caps.current_extent.height)
        } else {
            Extent2D::new(
                cfg.width
                    .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                cfg.height
                    .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
            )
        };

        let old = self.raw;
        let latency_ci = VkSwapchainLatencyCreateInfoNV {
            s_type: S_TYPE_SWAPCHAIN_LATENCY_CREATE_INFO_NV,
            p_next: ptr::null(),
            latency_mode_enable: vk::TRUE,
        };
        let mut ci = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface.inner.raw)
            .min_image_count(min_images)
            .image_format(vk_fmt)
            .image_color_space(color_space)
            .image_extent(extent.to_vk())
            .image_array_layers(1)
            .image_usage(cfg.usage.to_vk())
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true)
            .old_swapchain(old);
        if self.device.adapter().limits().supports_low_latency2 && self.device.reflex_enabled() {
            ci.p_next = (&latency_ci as *const VkSwapchainLatencyCreateInfoNV).cast();
        }
        let new_sc = unsafe { sc_loader.create_swapchain(&ci, None)? };

        self.views.clear();
        self.textures.clear();
        unsafe {
            for s in self.acquire_sems.drain(..) {
                vk_dev.destroy_semaphore(s, None);
            }
            for s in self.render_sems.drain(..) {
                vk_dev.destroy_semaphore(s, None);
            }
            if old != vk::SwapchainKHR::null() {
                sc_loader.destroy_swapchain(old, None);
            }
        }

        let imgs = unsafe { sc_loader.get_swapchain_images(new_sc)? };
        let (_, swz) = cfg.format.to_vk_format_and_swizzle();
        let mut textures = Vec::with_capacity(imgs.len());
        let mut views = Vec::with_capacity(imgs.len());
        let mut render_sems = Vec::with_capacity(imgs.len());
        for (i, img) in imgs.into_iter().enumerate() {
            let tex = Texture {
                inner: Arc::new(TextureInner {
                    device: self.device.clone(),
                    raw: img,
                    memories: Vec::new(),
                    owns_image: false,
                    format: cfg.format,
                    swizzle: swz,
                    dimension: TextureDimension::D2,
                    extent: extent.to_3d(),
                    mip_level_count: 1,
                    sync: Mutex::new(TextureSyncState::undefined()),
                }),
            };
            let v = tex.create_view(&TextureViewDescriptor {
                label: Some(&format!("sc_view_{i}")),
                ..Default::default()
            })?;
            let s = unsafe { vk_dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? };
            textures.push(tex);
            views.push(v);
            render_sems.push(s);
        }
        let acq_count = textures.len().max(2) + 1;
        let acq_sems = (0..acq_count)
            .map(|_| unsafe { vk_dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) })
            .collect::<Result<Vec<_>, _>>()?;

        self.raw = new_sc;
        self.cfg = SurfaceConfiguration {
            width: extent.width,
            height: extent.height,
            ..cfg.clone()
        };
        self.textures = textures;
        self.views = views;
        self.acquire_sems = acq_sems;
        self.render_sems = render_sems;
        self.cursor = 0;
        Ok(())
    }

    pub fn acquire_next_frame(&mut self, timeout: Duration) -> Result<AcquireOutcome, GpuError> {
        let sem = self.acquire_sems[self.cursor];
        let res = unsafe {
            self.device.inner.swapchain_loader.acquire_next_image(
                self.raw,
                u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX),
                sem,
                vk::Fence::null(),
            )
        };
        match res {
            Ok((idx, sub)) => {
                self.cursor = (self.cursor + 1) % self.acquire_sems.len();
                let i = idx as usize;
                let frame = SwapchainFrame {
                    image_index: idx,
                    swapchain_raw: self.raw,
                    acquire_sem: sem,
                    render_sem: self.render_sems[i],
                    texture: self.textures[i].clone(),
                    view: self.views[i].clone(),
                    presented: false,
                };
                Ok(if sub {
                    AcquireOutcome::Suboptimal(frame)
                } else {
                    AcquireOutcome::Ok(frame)
                })
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(AcquireOutcome::OutOfDate),
            Err(e) => Err(GpuError::from(e)),
        }
    }
}

impl Drop for Swapchain {
    fn drop(&mut self) {
        let dev = self.device.raw();
        unsafe {
            let _ = dev.device_wait_idle();
            self.views.clear();
            self.textures.clear();
            for s in self.acquire_sems.drain(..) {
                dev.destroy_semaphore(s, None);
            }
            for s in self.render_sems.drain(..) {
                dev.destroy_semaphore(s, None);
            }
            if self.raw != vk::SwapchainKHR::null() {
                self.device
                    .inner
                    .swapchain_loader
                    .destroy_swapchain(self.raw, None);
            }
        }
    }
}

unsafe extern "system" fn vk_debug_cb(
    sev: vk::DebugUtilsMessageSeverityFlagsEXT,
    types: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _: *mut std::ffi::c_void,
) -> vk::Bool32 {
    if data.is_null() {
        return vk::FALSE;
    }
    let d = unsafe { &*data };
    let msg = if d.p_message.is_null() {
        std::borrow::Cow::Borrowed("<null>")
    } else {
        unsafe { CStr::from_ptr(d.p_message) }.to_string_lossy()
    };
    if sev.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
        error!(?types, "VK: {msg}");
    } else if sev.contains(vk::DebugUtilsMessageSeverityFlagsEXT::WARNING) {
        warn!(?types, "VK: {msg}");
    } else {
        debug!(?types, "VK: {msg}");
    }
    vk::FALSE
}
