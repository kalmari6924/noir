use super::device::{Device, RetainedResource};
use super::error::GpuError;
use super::resources::{Buffer, Sampler, Texture, TextureView};
use super::types::{
    BlendState, ColorTargetState, PrimitiveTopology, ShaderStages, TextureFormat, TextureLayout,
    TextureViewDimension,
};
use ash::vk;
use naga::back::spv;
use std::ffi::CString;
use std::slice;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ShaderStage {
    Vertex,
    Fragment,
    Compute,
}

#[derive(Clone, Debug)]
pub enum ShaderSource<'a> {
    Wgsl(&'a str),
}
#[derive(Clone, Debug)]
pub struct ShaderModuleDescriptor<'a> {
    pub label: Option<&'a str>,
    pub source: ShaderSource<'a>,
}

pub(crate) struct ShaderModuleInner {
    pub device: Device,
    pub raw: vk::ShaderModule,
}
impl Drop for ShaderModuleInner {
    fn drop(&mut self) {
        unsafe { self.device.raw().destroy_shader_module(self.raw, None) };
    }
}
#[derive(Clone)]
pub struct ShaderModule {
    pub(crate) inner: Arc<ShaderModuleInner>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BufferBindingType {
    Uniform,
    Storage { read_only: bool },
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SamplerBindingType {
    Filtering,
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TextureSampleType {
    Float { filterable: bool },
}
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StorageTextureAccess {
    WriteOnly,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BindingType {
    Buffer {
        ty: BufferBindingType,
        min_binding_size: Option<u64>,
    },
    Sampler(SamplerBindingType),
    Texture {
        sample_type: TextureSampleType,
        view_dimension: TextureViewDimension,
        multisampled: bool,
    },
    StorageTexture {
        access: StorageTextureAccess,
        format: TextureFormat,
        view_dimension: TextureViewDimension,
    },
}

impl BindingType {
    const fn to_vk(self) -> vk::DescriptorType {
        match self {
            Self::Buffer {
                ty: BufferBindingType::Uniform,
                ..
            } => vk::DescriptorType::UNIFORM_BUFFER,
            Self::Buffer {
                ty: BufferBindingType::Storage { .. },
                ..
            } => vk::DescriptorType::STORAGE_BUFFER,
            Self::Sampler(_) => vk::DescriptorType::SAMPLER,
            Self::Texture { .. } => vk::DescriptorType::SAMPLED_IMAGE,
            Self::StorageTexture { .. } => vk::DescriptorType::STORAGE_IMAGE,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BindGroupLayoutEntry {
    pub binding: u32,
    pub visibility: ShaderStages,
    pub ty: BindingType,
}
#[derive(Clone, Debug)]
pub struct BindGroupLayoutDescriptor<'a> {
    pub label: Option<&'a str>,
    pub entries: &'a [BindGroupLayoutEntry],
}

pub(crate) struct BindGroupLayoutInner {
    pub device: Device,
    pub raw: vk::DescriptorSetLayout,
    pub entries: Vec<BindGroupLayoutEntry>,
}
impl Drop for BindGroupLayoutInner {
    fn drop(&mut self) {
        unsafe {
            self.device
                .raw()
                .destroy_descriptor_set_layout(self.raw, None)
        };
    }
}
#[derive(Clone)]
pub struct BindGroupLayout {
    pub(crate) inner: Arc<BindGroupLayoutInner>,
}

#[derive(Clone, Copy)]
pub struct BufferBinding<'a> {
    pub buffer: &'a Buffer,
    pub offset: u64,
    pub size: Option<u64>,
}
#[derive(Clone, Copy)]
pub enum BindingResource<'a> {
    Buffer(BufferBinding<'a>),
    Sampler(&'a Sampler),
    TextureView(&'a TextureView),
}
#[derive(Clone, Copy)]
pub struct BindGroupEntry<'a> {
    pub binding: u32,
    pub resource: BindingResource<'a>,
}
#[derive(Clone)]
pub struct BindGroupDescriptor<'a> {
    pub label: Option<&'a str>,
    pub layout: &'a BindGroupLayout,
    pub entries: &'a [BindGroupEntry<'a>],
}

#[derive(Clone)]
pub(crate) struct BoundTextureUsage {
    pub texture: Texture,
    pub expected_layout: TextureLayout,
}
pub(crate) struct BindGroupInner {
    pub device: Device,
    pub pool: vk::DescriptorPool,
    pub raw: vk::DescriptorSet,
    pub texture_usages: Vec<BoundTextureUsage>,
    #[allow(dead_code)]
    pub retained: Vec<RetainedResource>,
}
impl Drop for BindGroupInner {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .device
                .raw()
                .free_descriptor_sets(self.pool, slice::from_ref(&self.raw));
        }
    }
}
#[derive(Clone)]
pub struct BindGroup {
    pub(crate) inner: Arc<BindGroupInner>,
}

#[derive(Clone, Copy, Debug)]
pub struct ImmediateDataRange {
    pub stages: ShaderStages,
    pub offset: u32,
    pub size: u32,
}
#[derive(Clone)]
pub struct PipelineLayoutDescriptor<'a> {
    pub label: Option<&'a str>,
    pub bind_group_layouts: &'a [&'a BindGroupLayout],
    pub immediate_ranges: &'a [ImmediateDataRange],
}

pub(crate) struct PipelineLayoutInner {
    pub device: Device,
    pub raw: vk::PipelineLayout,
    pub immediate_ranges: Vec<ImmediateDataRange>,
}
impl Drop for PipelineLayoutInner {
    fn drop(&mut self) {
        unsafe { self.device.raw().destroy_pipeline_layout(self.raw, None) };
    }
}
#[derive(Clone)]
pub struct PipelineLayout {
    pub(crate) inner: Arc<PipelineLayoutInner>,
}

#[derive(Clone, Copy, Debug)]
pub enum VertexFormat {
    Float32x2,
    Float32x4,
    Uint32,
}
impl VertexFormat {
    const fn to_vk(self) -> vk::Format {
        match self {
            Self::Float32x2 => vk::Format::R32G32_SFLOAT,
            Self::Float32x4 => vk::Format::R32G32B32A32_SFLOAT,
            Self::Uint32 => vk::Format::R32_UINT,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct VertexAttribute {
    pub location: u32,
    pub offset: u32,
    pub format: VertexFormat,
}
#[derive(Clone, Copy, Debug)]
pub struct VertexBufferLayout<'a> {
    pub array_stride: u32,
    pub step_instance: bool,
    pub attributes: &'a [VertexAttribute],
}

#[derive(Clone)]
pub struct VertexState<'a> {
    pub module: &'a ShaderModule,
    pub entry_point: &'a str,
    pub buffers: &'a [VertexBufferLayout<'a>],
}
#[derive(Clone)]
pub struct FragmentState<'a> {
    pub module: &'a ShaderModule,
    pub entry_point: &'a str,
    pub targets: &'a [ColorTargetState],
}
#[derive(Clone, Copy, Default)]
pub struct PrimitiveState {
    pub topology: PrimitiveTopology,
}
#[derive(Clone, Copy)]
pub struct MultisampleState {
    pub count: u32,
}
impl Default for MultisampleState {
    fn default() -> Self {
        Self { count: 1 }
    }
}

#[derive(Clone)]
pub struct RenderPipelineDescriptor<'a> {
    pub label: Option<&'a str>,
    pub layout: &'a PipelineLayout,
    pub vertex: VertexState<'a>,
    pub primitive: PrimitiveState,
    pub multisample: MultisampleState,
    pub fragment: Option<FragmentState<'a>>,
}

pub(crate) struct RenderPipelineInner {
    pub device: Device,
    pub raw: vk::Pipeline,
    pub layout: PipelineLayout,
}
impl Drop for RenderPipelineInner {
    fn drop(&mut self) {
        unsafe { self.device.raw().destroy_pipeline(self.raw, None) };
    }
}
#[derive(Clone)]
pub struct RenderPipeline {
    pub(crate) inner: Arc<RenderPipelineInner>,
}
impl RenderPipeline {
    pub fn layout(&self) -> &PipelineLayout {
        &self.inner.layout
    }
}

#[derive(Clone)]
pub struct ComputePipelineDescriptor<'a> {
    pub label: Option<&'a str>,
    pub layout: &'a PipelineLayout,
    pub module: &'a ShaderModule,
    pub entry_point: &'a str,
}
pub(crate) struct ComputePipelineInner {
    pub device: Device,
    pub raw: vk::Pipeline,
    pub layout: PipelineLayout,
}
impl Drop for ComputePipelineInner {
    fn drop(&mut self) {
        unsafe { self.device.raw().destroy_pipeline(self.raw, None) };
    }
}
#[derive(Clone)]
pub struct ComputePipeline {
    pub(crate) inner: Arc<ComputePipelineInner>,
}
impl ComputePipeline {
    pub fn layout(&self) -> &PipelineLayout {
        &self.inner.layout
    }
}

impl Device {
    pub fn create_shader_module(
        &self,
        desc: &ShaderModuleDescriptor<'_>,
    ) -> Result<ShaderModule, GpuError> {
        let ShaderSource::Wgsl(source) = desc.source;
        let module = naga::front::wgsl::parse_str(source)
            .map_err(|e| GpuError::WgslParse(e.emit_to_string(source)))?;
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        let info = validator
            .validate(&module)
            .map_err(|e| GpuError::ShaderValidation(e.emit_to_string(source)))?;
        let mut opts = spv::Options {
            lang_version: (1, 4),
            ..Default::default()
        };
        opts.flags.remove(spv::WriterFlags::ADJUST_COORDINATE_SPACE);
        let words = spv::write_vec(&module, &info, &opts, None)
            .map_err(|e| GpuError::SpirvCompilation(format!("{e}")))?;
        let raw = unsafe {
            self.raw()
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw, l);
        }
        Ok(ShaderModule {
            inner: Arc::new(ShaderModuleInner {
                device: self.clone(),
                raw,
            }),
        })
    }

    pub fn create_bind_group_layout(
        &self,
        desc: &BindGroupLayoutDescriptor<'_>,
    ) -> Result<BindGroupLayout, GpuError> {
        let bindings: Vec<_> = desc
            .entries
            .iter()
            .map(|e| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(e.binding)
                    .descriptor_type(e.ty.to_vk())
                    .descriptor_count(1)
                    .stage_flags(e.visibility.to_vk())
            })
            .collect();
        let raw = unsafe {
            self.raw().create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw, l);
        }
        Ok(BindGroupLayout {
            inner: Arc::new(BindGroupLayoutInner {
                device: self.clone(),
                raw,
                entries: desc.entries.to_vec(),
            }),
        })
    }

    pub fn create_bind_group(&self, desc: &BindGroupDescriptor<'_>) -> Result<BindGroup, GpuError> {
        let (pool, set) = self
            .inner
            .descriptor_allocator
            .lock()
            .unwrap()
            .allocate(self.raw(), desc.layout.inner.raw)?;
        let mut buf_infos = Vec::new();
        let mut img_infos = Vec::new();
        let mut meta = Vec::with_capacity(desc.entries.len());
        let mut usages = Vec::new();
        let mut retained: Vec<RetainedResource> = Vec::new();

        for entry in desc.entries {
            let le = desc
                .layout
                .inner
                .entries
                .iter()
                .find(|c| c.binding == entry.binding)
                .ok_or_else(|| {
                    GpuError::BindGroupValidation(format!("Unknown binding {}", entry.binding))
                })?;
            match (le.ty, entry.resource) {
                (BindingType::Buffer { .. }, BindingResource::Buffer(b)) => {
                    let i = buf_infos.len();
                    buf_infos.push(
                        vk::DescriptorBufferInfo::default()
                            .buffer(b.buffer.inner.raw)
                            .offset(b.offset)
                            .range(b.size.unwrap_or(vk::WHOLE_SIZE)),
                    );
                    meta.push((entry.binding, le.ty.to_vk(), true, i));
                    retained.push(b.buffer.inner.clone());
                }
                (BindingType::Sampler(_), BindingResource::Sampler(s)) => {
                    let i = img_infos.len();
                    img_infos.push(vk::DescriptorImageInfo::default().sampler(s.inner.raw));
                    meta.push((entry.binding, vk::DescriptorType::SAMPLER, false, i));
                    retained.push(s.inner.clone());
                }
                (BindingType::Texture { .. }, BindingResource::TextureView(v)) => {
                    let i = img_infos.len();
                    img_infos.push(
                        vk::DescriptorImageInfo::default()
                            .image_view(v.inner.raw)
                            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
                    );
                    meta.push((entry.binding, vk::DescriptorType::SAMPLED_IMAGE, false, i));
                    usages.push(BoundTextureUsage {
                        texture: v.texture().clone(),
                        expected_layout: TextureLayout::ShaderReadOnly,
                    });
                    retained.push(v.inner.clone());
                }
                (BindingType::StorageTexture { .. }, BindingResource::TextureView(v)) => {
                    let i = img_infos.len();
                    img_infos.push(
                        vk::DescriptorImageInfo::default()
                            .image_view(v.inner.raw)
                            .image_layout(vk::ImageLayout::GENERAL),
                    );
                    meta.push((entry.binding, vk::DescriptorType::STORAGE_IMAGE, false, i));
                    usages.push(BoundTextureUsage {
                        texture: v.texture().clone(),
                        expected_layout: TextureLayout::General,
                    });
                    retained.push(v.inner.clone());
                }
                _ => {
                    return Err(GpuError::BindGroupValidation(format!(
                        "Mismatch at binding {}",
                        entry.binding
                    )));
                }
            }
        }
        let writes: Vec<_> = meta
            .iter()
            .map(|&(binding, ty, is_buf, idx)| {
                let w = vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(ty);
                if is_buf {
                    w.buffer_info(slice::from_ref(&buf_infos[idx]))
                } else {
                    w.image_info(slice::from_ref(&img_infos[idx]))
                }
            })
            .collect();
        unsafe { self.raw().update_descriptor_sets(&writes, &[]) };
        if let Some(l) = desc.label {
            self.set_debug_name(set, l);
        }
        Ok(BindGroup {
            inner: Arc::new(BindGroupInner {
                device: self.clone(),
                pool,
                raw: set,
                texture_usages: usages,
                retained,
            }),
        })
    }

    pub fn create_pipeline_layout(
        &self,
        desc: &PipelineLayoutDescriptor<'_>,
    ) -> Result<PipelineLayout, GpuError> {
        let ranges: Vec<_> = desc
            .immediate_ranges
            .iter()
            .map(|r| {
                vk::PushConstantRange::default()
                    .stage_flags(r.stages.to_vk())
                    .offset(r.offset)
                    .size(r.size)
            })
            .collect();
        let layouts: Vec<_> = desc
            .bind_group_layouts
            .iter()
            .map(|l| l.inner.raw)
            .collect();
        let raw = unsafe {
            self.raw().create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )?
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw, l);
        }
        Ok(PipelineLayout {
            inner: Arc::new(PipelineLayoutInner {
                device: self.clone(),
                raw,
                immediate_ranges: desc.immediate_ranges.to_vec(),
            }),
        })
    }

    pub fn create_render_pipeline(
        &self,
        desc: &RenderPipelineDescriptor<'_>,
    ) -> Result<RenderPipeline, GpuError> {
        let vname = CString::new(desc.vertex.entry_point).unwrap();
        let mut stages = vec![
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(desc.vertex.module.inner.raw)
                .name(&vname),
        ];
        let fname;
        if let Some(ref frag) = desc.fragment {
            fname = CString::new(frag.entry_point).unwrap();
            stages.push(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(frag.module.inner.raw)
                    .name(&fname),
            );
        }

        let mut bindings = Vec::with_capacity(desc.vertex.buffers.len());
        let mut attrs = Vec::new();
        for (bi, vb) in desc.vertex.buffers.iter().enumerate() {
            bindings.push(vk::VertexInputBindingDescription {
                binding: bi as u32,
                stride: vb.array_stride,
                input_rate: if vb.step_instance {
                    vk::VertexInputRate::INSTANCE
                } else {
                    vk::VertexInputRate::VERTEX
                },
            });
            for a in vb.attributes {
                attrs.push(vk::VertexInputAttributeDescription {
                    location: a.location,
                    binding: bi as u32,
                    format: a.format.to_vk(),
                    offset: a.offset,
                });
            }
        }
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attrs);

        let targets = desc.fragment.as_ref().map_or(&[][..], |f| f.targets);
        let color_formats: Vec<_> = targets.iter().map(|t| t.format.to_vk_format()).collect();
        let blends: Vec<_> = targets
            .iter()
            .map(|t| match t.blend {
                Some(BlendState { color, alpha }) => {
                    vk::PipelineColorBlendAttachmentState::default()
                        .blend_enable(true)
                        .src_color_blend_factor(color.source.to_vk())
                        .dst_color_blend_factor(color.destination.to_vk())
                        .color_blend_op(color.operation.to_vk())
                        .src_alpha_blend_factor(alpha.source.to_vk())
                        .dst_alpha_blend_factor(alpha.destination.to_vk())
                        .alpha_blend_op(alpha.operation.to_vk())
                        .color_write_mask(t.write_mask.to_vk())
                }
                None => vk::PipelineColorBlendAttachmentState::default()
                    .blend_enable(false)
                    .color_write_mask(t.write_mask.to_vk()),
            })
            .collect();

        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let mut render_info =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_formats);
        let sample_mask = [!0u32];

        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(desc.primitive.topology.to_vk());
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster_state = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample_state = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1)
            .sample_mask(&sample_mask);
        let color_blend_state =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blends);
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);

        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster_state)
            .multisample_state(&multisample_state)
            .color_blend_state(&color_blend_state)
            .dynamic_state(&dynamic_state)
            .layout(desc.layout.inner.raw)
            .push_next(&mut render_info);

        let raw = unsafe {
            self.raw()
                .create_graphics_pipelines(vk::PipelineCache::null(), slice::from_ref(&info), None)
                .map_err(|(_, r)| GpuError::from(r))?[0]
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw, l);
        }
        Ok(RenderPipeline {
            inner: Arc::new(RenderPipelineInner {
                device: self.clone(),
                raw,
                layout: desc.layout.clone(),
            }),
        })
    }

    pub fn create_compute_pipeline(
        &self,
        desc: &ComputePipelineDescriptor<'_>,
    ) -> Result<ComputePipeline, GpuError> {
        let ename = CString::new(desc.entry_point).unwrap();
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(desc.module.inner.raw)
            .name(&ename);
        let raw = unsafe {
            self.raw()
                .create_compute_pipelines(
                    vk::PipelineCache::null(),
                    slice::from_ref(
                        &vk::ComputePipelineCreateInfo::default()
                            .stage(stage)
                            .layout(desc.layout.inner.raw),
                    ),
                    None,
                )
                .map_err(|(_, r)| GpuError::from(r))?[0]
        };
        if let Some(l) = desc.label {
            self.set_debug_name(raw, l);
        }
        Ok(ComputePipeline {
            inner: Arc::new(ComputePipelineInner {
                device: self.clone(),
                raw,
                layout: desc.layout.clone(),
            }),
        })
    }
}
