use super::device::{CommandPoolEntry, Device, RetainedResource};
use super::error::GpuError;
use super::pipeline::{BindGroup, ComputePipeline, PipelineLayout, RenderPipeline};
use super::resources::{Buffer, Texture, TextureSyncState, TextureView};
use super::types::{
    Color, Extent2D, Extent3D, LoadOp, Operations, Origin3D, Rect2D, TextureAspect, TextureLayout,
    Viewport,
};
use ash::vk;
use bytemuck::Pod;
use std::collections::HashMap;
use std::slice;

#[derive(Clone)]
pub struct ColorAttachment<'a> {
    pub view: &'a TextureView,
    pub operations: Operations<Color>,
}

#[derive(Clone)]
pub struct RenderPassDescriptor<'a> {
    pub label: Option<&'a str>,
    pub render_area: Option<Rect2D>,
    pub color_attachments: &'a [ColorAttachment<'a>],
    pub prepare_bind_groups: &'a [&'a BindGroup],
}

#[derive(Clone, Default)]
pub struct ComputePassDescriptor<'a> {
    pub label: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct ImageCopyBuffer<'a> {
    pub buffer: &'a Buffer,
    pub offset: u64,
    pub bytes_per_row: Option<u32>,
    pub rows_per_image: Option<u32>,
}

#[derive(Clone, Copy)]
pub struct ImageCopyTexture<'a> {
    pub texture: &'a Texture,
    pub mip_level: u32,
    pub origin: Origin3D,
    pub aspect: TextureAspect,
}

pub struct CommandBuffer {
    device: Device,
    entry: Option<CommandPoolEntry>,
    pub(crate) retained: Vec<RetainedResource>,
    pub(crate) final_states: Vec<(Texture, TextureSyncState)>,
}

impl CommandBuffer {
    pub(crate) fn take_entry(&mut self) -> CommandPoolEntry {
        self.entry.take().expect("CommandBuffer already consumed")
    }
}

impl Drop for CommandBuffer {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.device
                .inner
                .command_pools
                .lock()
                .unwrap()
                .release(entry);
        }
    }
}

pub struct CommandEncoder {
    device: Device,
    entry: Option<CommandPoolEntry>,
    retained: Vec<RetainedResource>,
    tex_states: HashMap<vk::Image, (Texture, TextureSyncState)>,
    active: bool,
}

impl Drop for CommandEncoder {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            if self.active {
                unsafe {
                    let _ = self.device.raw().end_command_buffer(entry.buffer);
                }
            }
            self.device
                .inner
                .command_pools
                .lock()
                .unwrap()
                .release(entry);
        }
    }
}

impl CommandEncoder {
    pub(crate) fn new(device: Device, label: Option<&str>) -> Result<Self, GpuError> {
        let entry = device
            .inner
            .command_pools
            .lock()
            .unwrap()
            .acquire(device.raw())?;
        unsafe {
            device.raw().begin_command_buffer(
                entry.buffer,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }
        if let Some(l) = label {
            device.set_debug_name(entry.buffer, l);
        }
        Ok(Self {
            device,
            entry: Some(entry),
            retained: Vec::new(),
            tex_states: HashMap::new(),
            active: true,
        })
    }

    fn cb(&self) -> vk::CommandBuffer {
        self.entry.as_ref().expect("encoder done").buffer
    }
    pub(crate) fn retain<V: Send + Sync + 'static>(&mut self, r: &std::sync::Arc<V>) {
        self.retained.push(r.clone());
    }
    pub fn retain_guard<V: Send + Sync + 'static>(&mut self, g: V) {
        self.retained.push(std::sync::Arc::new(g));
    }

    fn state_of(&mut self, tex: &Texture) -> TextureSyncState {
        if let Some(&(_, st)) = self.tex_states.get(&tex.inner.raw) {
            st
        } else {
            let st = *tex.inner.sync.lock().unwrap();
            self.tex_states.insert(tex.inner.raw, (tex.clone(), st));
            st
        }
    }

    pub fn prepare_bind_group(&mut self, bg: &BindGroup) {
        self.retain(&bg.inner);
        for u in &bg.inner.texture_usages {
            let prev = self.state_of(&u.texture);
            self.transition(&u.texture, prev, u.expected_layout);
        }
    }

    pub(crate) fn transition(
        &mut self,
        tex: &Texture,
        prev: TextureSyncState,
        next: TextureLayout,
    ) {
        self.retain(&tex.inner);
        let (dst_stage, dst_access) = next.default_stage_and_access();
        if prev.layout == next
            && !matches!(
                next,
                TextureLayout::General
                    | TextureLayout::ColorAttachment
                    | TextureLayout::TransferDestination
            )
        {
            return;
        }
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(prev.stage)
            .src_access_mask(prev.access)
            .dst_stage_mask(dst_stage)
            .dst_access_mask(dst_access)
            .old_layout(prev.layout.to_vk())
            .new_layout(next.to_vk())
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(tex.inner.raw)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: tex.inner.mip_level_count,
                base_array_layer: 0,
                layer_count: tex.inner.extent.depth_or_array_layers,
            });
        unsafe {
            self.device.raw().cmd_pipeline_barrier2(
                self.cb(),
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&barrier)),
            );
        }
        self.tex_states.insert(
            tex.inner.raw,
            (
                tex.clone(),
                TextureSyncState {
                    layout: next,
                    stage: dst_stage,
                    access: dst_access,
                },
            ),
        );
    }

    /// Generates mip levels `1..mip_level_count` via linear `vkCmdBlitImage` (which is
    /// automatically sRGB-decode -> filter -> sRGB-encode on `*_SRGB` textures) and leaves
    /// all mip levels in `ShaderReadOnly`.
    pub fn generate_mipmaps(&mut self, tex: &Texture) -> Result<(), GpuError> {
        let levels = tex.inner.mip_level_count;
        if levels <= 1 {
            let prev = self.state_of(tex);
            self.transition(tex, prev, TextureLayout::ShaderReadOnly);
            return Ok(());
        }
        self.retain(&tex.inner);
        let prev = self.state_of(tex);
        if prev.layout != TextureLayout::TransferDestination {
            self.transition(tex, prev, TextureLayout::TransferDestination);
        }
        let (sr_stage, sr_access) = TextureLayout::ShaderReadOnly.default_stage_and_access();
        let w = tex.inner.extent.width.max(1);
        let h = tex.inner.extent.height.max(1);
        let layers = tex.inner.extent.depth_or_array_layers.max(1);

        for level in 1..levels {
            let src_w = (w >> (level - 1)).max(1) as i32;
            let src_h = (h >> (level - 1)).max(1) as i32;
            let dst_w = (w >> level).max(1) as i32;
            let dst_h = (h >> level).max(1) as i32;

            let to_src = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(tex.inner.raw)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: level - 1,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: layers,
                });
            unsafe {
                self.device.raw().cmd_pipeline_barrier2(
                    self.cb(),
                    &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_src)),
                );
            }

            let blit = vk::ImageBlit::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: level - 1,
                    base_array_layer: 0,
                    layer_count: layers,
                })
                .src_offsets([
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D {
                        x: src_w,
                        y: src_h,
                        z: 1,
                    },
                ])
                .dst_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: level,
                    base_array_layer: 0,
                    layer_count: layers,
                })
                .dst_offsets([
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D {
                        x: dst_w,
                        y: dst_h,
                        z: 1,
                    },
                ]);
            unsafe {
                self.device.raw().cmd_blit_image(
                    self.cb(),
                    tex.inner.raw,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    tex.inner.raw,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    slice::from_ref(&blit),
                    vk::Filter::LINEAR,
                );
            }

            let to_read = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                .src_access_mask(vk::AccessFlags2::TRANSFER_READ)
                .dst_stage_mask(sr_stage)
                .dst_access_mask(sr_access)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(tex.inner.raw)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: level - 1,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: layers,
                });
            unsafe {
                self.device.raw().cmd_pipeline_barrier2(
                    self.cb(),
                    &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_read)),
                );
            }
        }

        let last_to_read = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(sr_stage)
            .dst_access_mask(sr_access)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(tex.inner.raw)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: levels - 1,
                level_count: 1,
                base_array_layer: 0,
                layer_count: layers,
            });
        unsafe {
            self.device.raw().cmd_pipeline_barrier2(
                self.cb(),
                &vk::DependencyInfo::default()
                    .image_memory_barriers(slice::from_ref(&last_to_read)),
            );
        }

        self.tex_states.insert(
            tex.inner.raw,
            (
                tex.clone(),
                TextureSyncState {
                    layout: TextureLayout::ShaderReadOnly,
                    stage: sr_stage,
                    access: sr_access,
                },
            ),
        );
        Ok(())
    }

    pub fn begin_render_pass(
        &mut self,
        desc: &RenderPassDescriptor<'_>,
    ) -> Result<RenderPass<'_>, GpuError> {
        for &bg in desc.prepare_bind_groups {
            self.prepare_bind_group(bg);
        }
        let first = desc
            .color_attachments
            .first()
            .ok_or_else(|| GpuError::TextureValidation("no color attachment".into()))?
            .view
            .texture();
        let full = Extent2D::new(first.extent().width, first.extent().height);
        for att in desc.color_attachments {
            let t = att.view.texture();
            self.retain(&att.view.inner);
            let prev = self.state_of(t);
            self.transition(t, prev, TextureLayout::ColorAttachment);
        }
        let infos: Vec<_> = desc
            .color_attachments
            .iter()
            .map(|a| {
                let mut info = vk::RenderingAttachmentInfo::default()
                    .image_view(a.view.inner.raw)
                    .image_layout(TextureLayout::ColorAttachment.to_vk())
                    .load_op(a.operations.load.to_vk())
                    .store_op(a.operations.store.to_vk());
                if let LoadOp::Clear(c) = a.operations.load {
                    info = info.clear_value(vk::ClearValue {
                        color: c.to_vk_clear_color(),
                    });
                }
                info
            })
            .collect();
        let area = desc
            .render_area
            .unwrap_or_else(|| Rect2D::new(0, 0, full.width, full.height));
        let ri = vk::RenderingInfo::default()
            .render_area(area.to_vk())
            .layer_count(1)
            .color_attachments(&infos);
        unsafe {
            self.device.raw().cmd_begin_rendering(self.cb(), &ri);
            self.device.raw().cmd_set_viewport(
                self.cb(),
                0,
                slice::from_ref(&Viewport::from_extent(full).to_vk()),
            );
            self.device
                .raw()
                .cmd_set_scissor(self.cb(), 0, slice::from_ref(&area.to_vk()));
        }
        Ok(RenderPass {
            encoder: self,
            layout: None,
        })
    }

    pub fn begin_compute_pass(&mut self, _desc: &ComputePassDescriptor<'_>) -> ComputePass<'_> {
        ComputePass {
            encoder: self,
            layout: None,
        }
    }

    pub fn copy_buffer_to_buffer(
        &mut self,
        src: &Buffer,
        src_off: u64,
        dst: &Buffer,
        dst_off: u64,
        size: u64,
    ) -> Result<(), GpuError> {
        self.retain(&src.inner);
        self.retain(&dst.inner);
        let region = vk::BufferCopy {
            src_offset: src_off,
            dst_offset: dst_off,
            size,
        };
        unsafe {
            self.device.raw().cmd_copy_buffer(
                self.cb(),
                src.inner.raw,
                dst.inner.raw,
                slice::from_ref(&region),
            )
        };
        Ok(())
    }

    pub fn copy_buffer_to_texture(
        &mut self,
        src: ImageCopyBuffer<'_>,
        dst: ImageCopyTexture<'_>,
        size: Extent3D,
    ) -> Result<(), GpuError> {
        self.retain(&src.buffer.inner);
        let prev = self.state_of(dst.texture);
        self.transition(dst.texture, prev, TextureLayout::TransferDestination);
        let row_len = row_length(dst.texture.format(), src.bytes_per_row, size.width)?;
        let region = vk::BufferImageCopy::default()
            .buffer_offset(src.offset)
            .buffer_row_length(row_len)
            .buffer_image_height(src.rows_per_image.unwrap_or(0))
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: dst.mip_level,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_offset(vk::Offset3D {
                x: dst.origin.x as i32,
                y: dst.origin.y as i32,
                z: dst.origin.z as i32,
            })
            .image_extent(vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: size.depth_or_array_layers,
            });
        unsafe {
            self.device.raw().cmd_copy_buffer_to_image(
                self.cb(),
                src.buffer.inner.raw,
                dst.texture.inner.raw,
                TextureLayout::TransferDestination.to_vk(),
                slice::from_ref(&region),
            )
        };
        Ok(())
    }

    pub fn copy_texture_to_buffer(
        &mut self,
        src: ImageCopyTexture<'_>,
        dst: ImageCopyBuffer<'_>,
        size: Extent3D,
    ) -> Result<(), GpuError> {
        self.retain(&dst.buffer.inner);
        let prev = self.state_of(src.texture);
        self.transition(src.texture, prev, TextureLayout::TransferSource);
        let row_len = row_length(src.texture.format(), dst.bytes_per_row, size.width)?;
        let region = vk::BufferImageCopy::default()
            .buffer_offset(dst.offset)
            .buffer_row_length(row_len)
            .buffer_image_height(dst.rows_per_image.unwrap_or(0))
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: src.mip_level,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_offset(vk::Offset3D {
                x: src.origin.x as i32,
                y: src.origin.y as i32,
                z: src.origin.z as i32,
            })
            .image_extent(vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: size.depth_or_array_layers,
            });
        unsafe {
            self.device.raw().cmd_copy_image_to_buffer(
                self.cb(),
                src.texture.inner.raw,
                TextureLayout::TransferSource.to_vk(),
                dst.buffer.inner.raw,
                slice::from_ref(&region),
            )
        };
        Ok(())
    }

    pub fn copy_texture_to_texture(
        &mut self,
        src: ImageCopyTexture<'_>,
        dst: ImageCopyTexture<'_>,
        size: Extent3D,
    ) -> Result<(), GpuError> {
        let ps = self.state_of(src.texture);
        self.transition(src.texture, ps, TextureLayout::TransferSource);
        let pd = self.state_of(dst.texture);
        self.transition(dst.texture, pd, TextureLayout::TransferDestination);
        let region = vk::ImageCopy::default()
            .src_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: src.mip_level,
                base_array_layer: 0,
                layer_count: 1,
            })
            .src_offset(vk::Offset3D {
                x: src.origin.x as i32,
                y: src.origin.y as i32,
                z: src.origin.z as i32,
            })
            .dst_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: dst.mip_level,
                base_array_layer: 0,
                layer_count: 1,
            })
            .dst_offset(vk::Offset3D {
                x: dst.origin.x as i32,
                y: dst.origin.y as i32,
                z: dst.origin.z as i32,
            })
            .extent(vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: size.depth_or_array_layers,
            });
        unsafe {
            self.device.raw().cmd_copy_image(
                self.cb(),
                src.texture.inner.raw,
                TextureLayout::TransferSource.to_vk(),
                dst.texture.inner.raw,
                TextureLayout::TransferDestination.to_vk(),
                slice::from_ref(&region),
            )
        };
        Ok(())
    }

    pub fn copy_texture_rects(
        &mut self,
        src: &Texture,
        dst: &Texture,
        rects: &[noir_core::damage::DamageRect],
    ) -> Result<(), GpuError> {
        if rects.is_empty() {
            return Ok(());
        }
        let ps = self.state_of(src);
        self.transition(src, ps, TextureLayout::TransferSource);
        let pd = self.state_of(dst);
        self.transition(dst, pd, TextureLayout::TransferDestination);
        let copies: Vec<vk::ImageCopy> = rects
            .iter()
            .map(|r| {
                vk::ImageCopy::default()
                    .src_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_offset(vk::Offset3D {
                        x: r.x as i32,
                        y: r.y as i32,
                        z: 0,
                    })
                    .dst_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .dst_offset(vk::Offset3D {
                        x: r.x as i32,
                        y: r.y as i32,
                        z: 0,
                    })
                    .extent(vk::Extent3D {
                        width: r.width,
                        height: r.height,
                        depth: 1,
                    })
            })
            .collect();
        unsafe {
            self.device.raw().cmd_copy_image(
                self.cb(),
                src.inner.raw,
                TextureLayout::TransferSource.to_vk(),
                dst.inner.raw,
                TextureLayout::TransferDestination.to_vk(),
                &copies,
            );
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<CommandBuffer, GpuError> {
        unsafe { self.device.raw().end_command_buffer(self.cb())? };
        self.active = false;
        Ok(CommandBuffer {
            device: self.device.clone(),
            entry: self.entry.take(),
            retained: std::mem::take(&mut self.retained),
            final_states: self.tex_states.drain().map(|(_, p)| p).collect(),
        })
    }
}

pub struct RenderPass<'e> {
    encoder: &'e mut CommandEncoder,
    layout: Option<PipelineLayout>,
}
impl Drop for RenderPass<'_> {
    fn drop(&mut self) {
        unsafe {
            self.encoder
                .device
                .raw()
                .cmd_end_rendering(self.encoder.cb())
        };
    }
}
impl RenderPass<'_> {
    pub fn set_scissor(&mut self, rect: Rect2D) {
        unsafe {
            self.encoder.device.raw().cmd_set_scissor(
                self.encoder.cb(),
                0,
                slice::from_ref(&rect.to_vk()),
            )
        };
    }
    pub fn set_pipeline(&mut self, p: &RenderPipeline) -> Result<(), GpuError> {
        self.encoder.retain(&p.inner);
        self.layout = Some(p.layout().clone());
        unsafe {
            self.encoder.device.raw().cmd_bind_pipeline(
                self.encoder.cb(),
                vk::PipelineBindPoint::GRAPHICS,
                p.inner.raw,
            )
        };
        Ok(())
    }
    pub fn set_bind_group(&mut self, index: u32, bg: &BindGroup) -> Result<(), GpuError> {
        let layout = self
            .layout
            .as_ref()
            .ok_or_else(|| GpuError::PipelineValidation("no active pipeline".into()))?;
        self.encoder.retain(&bg.inner);
        unsafe {
            self.encoder.device.raw().cmd_bind_descriptor_sets(
                self.encoder.cb(),
                vk::PipelineBindPoint::GRAPHICS,
                layout.inner.raw,
                index,
                slice::from_ref(&bg.inner.raw),
                &[],
            )
        };
        Ok(())
    }
    pub fn set_vertex_buffer(&mut self, slot: u32, buf: &Buffer) {
        self.encoder.retain(&buf.inner);
        unsafe {
            self.encoder.device.raw().cmd_bind_vertex_buffers(
                self.encoder.cb(),
                slot,
                slice::from_ref(&buf.inner.raw),
                &[0],
            )
        };
    }
    pub fn set_immediates<D: Pod>(&mut self, offset: u32, data: &D) -> Result<(), GpuError> {
        let layout = self
            .layout
            .as_ref()
            .ok_or_else(|| GpuError::PipelineValidation("no active pipeline".into()))?;
        let bytes = bytemuck::bytes_of(data);
        let stages = imm_stages(layout, offset, bytes.len() as u32)?;
        unsafe {
            self.encoder.device.raw().cmd_push_constants(
                self.encoder.cb(),
                layout.inner.raw,
                stages,
                offset,
                bytes,
            )
        };
        Ok(())
    }
    pub fn draw(&mut self, verts: std::ops::Range<u32>, insts: std::ops::Range<u32>) {
        unsafe {
            self.encoder.device.raw().cmd_draw(
                self.encoder.cb(),
                verts.len() as u32,
                insts.len() as u32,
                verts.start,
                insts.start,
            )
        };
    }
}

pub struct ComputePass<'e> {
    encoder: &'e mut CommandEncoder,
    layout: Option<PipelineLayout>,
}
impl ComputePass<'_> {
    pub fn set_pipeline(&mut self, p: &ComputePipeline) {
        self.encoder.retain(&p.inner);
        self.layout = Some(p.layout().clone());
        unsafe {
            self.encoder.device.raw().cmd_bind_pipeline(
                self.encoder.cb(),
                vk::PipelineBindPoint::COMPUTE,
                p.inner.raw,
            )
        };
    }
    pub fn set_bind_group(&mut self, index: u32, bg: &BindGroup) -> Result<(), GpuError> {
        let layout = self
            .layout
            .as_ref()
            .ok_or_else(|| GpuError::PipelineValidation("no active pipeline".into()))?;
        self.encoder.prepare_bind_group(bg);
        unsafe {
            self.encoder.device.raw().cmd_bind_descriptor_sets(
                self.encoder.cb(),
                vk::PipelineBindPoint::COMPUTE,
                layout.inner.raw,
                index,
                slice::from_ref(&bg.inner.raw),
                &[],
            )
        };
        Ok(())
    }
    pub fn dispatch_workgroups(&mut self, x: u32, y: u32, z: u32) {
        unsafe {
            self.encoder
                .device
                .raw()
                .cmd_dispatch(self.encoder.cb(), x, y, z)
        };
    }
}

fn imm_stages(
    layout: &PipelineLayout,
    offset: u32,
    size: u32,
) -> Result<vk::ShaderStageFlags, GpuError> {
    let end = offset.saturating_add(size);
    let mut stages = vk::ShaderStageFlags::empty();
    for r in &layout.inner.immediate_ranges {
        if offset >= r.offset && end <= r.offset.saturating_add(r.size) {
            stages |= r.stages.to_vk();
        }
    }
    if stages.is_empty() {
        return Err(GpuError::PipelineValidation(
            "immediate range undeclared".into(),
        ));
    }
    Ok(stages)
}

fn row_length(
    fmt: super::types::TextureFormat,
    bpr: Option<u32>,
    width: u32,
) -> Result<u32, GpuError> {
    let Some(bytes) = bpr else { return Ok(0) };
    let bpp = fmt
        .bytes_per_pixel()
        .ok_or(GpuError::UnsupportedFormat(fmt))?;
    if !bytes.is_multiple_of(bpp) {
        return Err(GpuError::TextureValidation("unaligned row stride".into()));
    }
    let t = bytes / bpp;
    Ok(if t == width { 0 } else { t })
}
