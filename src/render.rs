//! Unified Incremental Vulkan 1.4 Compositor Renderer:
//! - Strictly scissors scene, UI, and cursor draws to `dirty.rects()` (eliminates smears)
//! - Always renders cursor in a final pass AFTER `ui_pass` (on top of everything on screen)
//! - Handles all 4 `(include_hud, include_cursor)` live-capture combos with zero double-inversion
//! - Tracks expanded `last_cursor_rect` (covering swept motion blur) across all swapchain slots
//! - Tracks `captured_this_frame` so recordings/screencasts never receive a stale previous frame
//! - Zero-copy DMA-BUF fast path when flat (`textureLoad` 1:1 snapping) + lazy perceptual-sRGB
//!   (`UNORM`) mipmaps with 8x anisotropic filtering for steep tilt minification
//! - Per-edge move + resize motion blur passed via `fx_style.xy` (`center_vel`) & `filter_info.xy` (`size_vel`)
//! - Live present-mode swapchain reconfiguration & finite acquire timeout

use crate::platform::MappedMemory;
use crate::scene::{BufferKey, DrawItem};
use crate::ui::UiInstance;
use bytemuck::{Pod, Zeroable};
use glam::{Vec2, Vec4};
use noir_core::config::{DisplayConfig, PresentModeSetting, ThemeMode};
use noir_core::damage::{DamageRect, DamageRegion, Extent2D as CoreExtent, SwapchainDamageRing};
use noir_core::font::FontAtlas;
use noir_gpu::{
    AcquireOutcome, AdapterOptions, BindGroup, BindGroupDescriptor, BindGroupEntry,
    BindGroupLayout, BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingResource, BindingType,
    BlendState, Buffer, BufferBinding, BufferBindingType, BufferDescriptor, BufferInitDescriptor,
    BufferUsages, Color, ColorAttachment, ColorTargetState, ComputePassDescriptor, ComputePipeline,
    ComputePipelineDescriptor, Device, DeviceDescriptor, DisplayMode, DisplaySurfaceDescriptor,
    DmaBufImportDescriptor, DmaBufPlaneDescriptor, Extent2D, Extent3D,
    ExternalBufferExportDescriptor, ExternalMemoryHandleKind, FragmentState, GpuError,
    ImageCopyTexture, ImageTilingMode, ImmediateDataRange, Instance, InstanceDescriptor,
    LatencyStats, LoadOp, MultisampleState, Operations, Origin3D, PhysicalDisplay,
    PipelineLayoutDescriptor, PowerPreference, PresentMode, PresentStatus, PrimitiveState,
    PrimitiveTopology, Queue, Rect2D, RenderPassDescriptor, RenderPipeline,
    RenderPipelineDescriptor, SHADER_BACKGROUND_WGSL, SHADER_BGRA_TO_NV12_WGSL, SHADER_CURSOR_WGSL,
    SHADER_UI_OVERLAY_WGSL, SHADER_WINDOW_3D_WGSL, Sampler, SamplerBindingType, SamplerDescriptor,
    ShaderModuleDescriptor, ShaderSource, ShaderStages, StoreOp, SurfaceConfiguration, Swapchain,
    Texture, TextureAspect, TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType,
    TextureUsages, TextureView, TextureViewDescriptor, TextureViewDimension, VertexAttribute,
    VertexBufferLayout, VertexFormat, VertexState, wait_dmabuf_ready,
};
use noir_wayland::WindowBuffer;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;
use tracing::{error, info};

/// Below this tilt magnitude (radians, ~0.11 deg), bypass perspective projection and snap 1:1.
const FLAT_DEADZONE: f32 = 0.002;
const MAX_MIP_LEVELS: u32 = 8;

pub trait FrameConsumer {
    fn wants_frame(&self) -> bool;
    fn consume_captured_frame(&mut self, renderer: &CompositorRenderer, frame: &Texture);
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BgImmediates {
    resolution: Vec2,
    time: f32,
    dark_mode: f32,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WindowImmediates {
    center_size: Vec4,
    viewport_tilt: Vec4,
    tex_rect: Vec4,
    content_info: Vec4,
    fx_style: Vec4,
    border_color: Vec4,
    flags: Vec4,
    filter_info: Vec4,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct UiGlobals {
    resolution: Vec2,
    time: f32,
    _pad: f32,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CursorImmediates {
    pos: Vec2,
    prev_pos: Vec2,
    size: Vec2,
    resolution: Vec2,
    radius: f32,
    _pad: f32,
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Nv12Params {
    width: u32,
    height: u32,
    y_stride_u32: u32,
    uv_stride_u32: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePresentStatus {
    Ok,
    Timeout,
    SwapchainOutOfDate,
    DeviceLost,
}

struct CachedTex {
    texture: Texture,
    _view: TextureView,
    bind_group: BindGroup,
    mip_texture: Option<Texture>,
    _mip_view: Option<TextureView>,
    mip_bind_group: Option<BindGroup>,
    mip_dirty: bool,
    can_copy_source: bool,
    width: u32,
    height: u32,
    format: TextureFormat,
}
pub struct OffscreenCapture {
    pub texture: Texture,
    pub extent: Extent2D,
}

fn calc_mip_levels(w: u32, h: u32) -> u32 {
    let max_dim = w.max(h).max(1);
    (32 - max_dim.leading_zeros()).clamp(1, MAX_MIP_LEVELS)
}

#[inline]
fn is_tilt_flat(tilt: [f32; 2]) -> bool {
    tilt[0].hypot(tilt[1]) < FLAT_DEADZONE
}

pub struct CompositorRenderer {
    pub device: Device,
    pub queue: Queue,
    pub display: PhysicalDisplay,
    pub active_mode: DisplayMode,
    pub swapchain: Swapchain,
    pub font: FontAtlas,
    damage_ring: SwapchainDamageRing,
    layouts_init: Vec<bool>,
    tex_cache: HashMap<BufferKey, CachedTex>,
    retired_buffers: HashSet<BufferKey>,
    tex_layout: BindGroupLayout,
    sampler: Sampler,
    dummy_bg: BindGroup,
    dummy_opaque_bg: BindGroup,
    font_bg: BindGroup,
    ui_buf: Buffer,
    ui_cap: usize,
    bg_pipe: RenderPipeline,
    win_pipe: RenderPipeline,
    ui_pipe: RenderPipeline,
    cursor_pipe: RenderPipeline,
    bg_tex: Texture,
    bg_view: TextureView,
    bg_valid: bool,
    live_capture: Option<(Texture, TextureView)>,
    captured_this_frame: bool,
    last_cursor_rect: DamageRect,
    last_damage: Vec<DamageRect>,
}

impl CompositorRenderer {
    pub fn new(display_cfg: &DisplayConfig) -> Result<Self, Box<dyn Error>> {
        let instance = Instance::create(&InstanceDescriptor::default())?;
        let mut selected = None;
        for a in instance.enumerate_adapters()? {
            if let Ok(ds) = a.enumerate_displays()
                && let Some(out) = ds.into_iter().next()
            {
                selected = Some((a, out));
                break;
            }
        }
        let (adapter, output_display) = match selected {
            Some(p) => p,
            None => {
                let fb = instance.request_adapter(&AdapterOptions {
                    power_preference: PowerPreference::HighPerformance,
                })?;
                let out = fb
                    .enumerate_displays()?
                    .into_iter()
                    .next()
                    .ok_or("No KMS output")?;
                (fb, out)
            }
        };
        let active_mode = select_mode(&output_display, display_cfg)
            .cloned()
            .ok_or("No display mode")?;
        info!(
            output = %output_display.name,
            w = active_mode.width,
            h = active_mode.height,
            hz = format!("{:.2}", active_mode.refresh_millihertz as f64 / 1000.0),
            "KMS mode selected"
        );

        let surface = instance.create_display_surface(&DisplaySurfaceDescriptor {
            display: &output_display,
            mode: Some(&active_mode),
        })?;
        let (device, queue) = adapter.request_device(&DeviceDescriptor {
            label: Some("noir_dev"),
        })?;
        let fmt = TextureFormat::Bgra8Unorm;
        let extent = active_mode.extent();
        let swapchain = surface.create_swapchain(
            &device,
            &SurfaceConfiguration {
                width: extent.width,
                height: extent.height,
                format: fmt,
                present_mode: PresentMode::from_setting(display_cfg.present_mode),
                usage: TextureUsages::COLOR_ATTACHMENT
                    | TextureUsages::COPY_DESTINATION
                    | TextureUsages::COPY_SOURCE,
                desired_latency: 3,
            },
        )?;
        device.reflex_set_mode_only(display_cfg.reflex);
        if device.reflex_enabled() {
            device.reflex_apply_mode(&swapchain, display_cfg.reflex);
        }

        let tex_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("tex_layout"),
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                },
            ],
        })?;
        let sampler = device.create_sampler(&SamplerDescriptor {
            anisotropy_clamp: if adapter.limits().sampler_anisotropy_supported {
                8
            } else {
                1
            },
            ..Default::default()
        })?;

        let dummy_tex = device.create_texture(&TextureDescriptor::new_2d(
            Some("dummy"),
            1,
            1,
            TextureFormat::Rgba8Unorm,
            TextureUsages::COPY_DESTINATION | TextureUsages::TEXTURE_BINDING,
        ))?;
        queue.write_texture(
            &dummy_tex,
            0,
            Origin3D::ZERO,
            Extent3D::default(),
            4,
            &[0, 0, 0, 0],
        )?;
        let dummy_view = dummy_tex.create_view(&TextureViewDescriptor::default())?;
        let dummy_bg = device.create_bind_group(&BindGroupDescriptor {
            label: Some("dummy_bg"),
            layout: &tex_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&dummy_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&sampler),
                },
            ],
        })?;

        let dummy_opaque_tex = device.create_texture(&TextureDescriptor::new_2d(
            Some("dummy_opaque"),
            1,
            1,
            TextureFormat::Rgba8Unorm,
            TextureUsages::COPY_DESTINATION | TextureUsages::TEXTURE_BINDING,
        ))?;
        queue.write_texture(
            &dummy_opaque_tex,
            0,
            Origin3D::ZERO,
            Extent3D::default(),
            4,
            &[26, 28, 36, 255],
        )?;
        let dummy_opaque_view = dummy_opaque_tex.create_view(&TextureViewDescriptor::default())?;
        let dummy_opaque_bg = device.create_bind_group(&BindGroupDescriptor {
            label: Some("dummy_opaque_bg"),
            layout: &tex_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&dummy_opaque_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&sampler),
                },
            ],
        })?;

        let font = FontAtlas::load();
        let font_tex = device.create_texture(&TextureDescriptor::new_2d(
            Some("ui_font"),
            font.width,
            font.height,
            TextureFormat::R8Unorm,
            TextureUsages::COPY_DESTINATION | TextureUsages::TEXTURE_BINDING,
        ))?;
        queue.write_texture(
            &font_tex,
            0,
            Origin3D::ZERO,
            Extent3D {
                width: font.width,
                height: font.height,
                depth_or_array_layers: 1,
            },
            font.width,
            &font.pixels,
        )?;
        let font_view = font_tex.create_view(&TextureViewDescriptor::default())?;
        let font_bg = device.create_bind_group(&BindGroupDescriptor {
            label: Some("font_bg"),
            layout: &tex_layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&font_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&sampler),
                },
            ],
        })?;

        let ui_cap = 2048usize;
        let ui_buf = device.create_buffer(&BufferDescriptor {
            label: Some("ui_instances"),
            size: (ui_cap * size_of::<UiInstance>()) as u64,
            usage: BufferUsages::VERTEX | BufferUsages::MAP_WRITE,
            mapped_at_creation: false,
        })?;
        let bg_pipe = make_quad_pipe(
            &device,
            "bg",
            SHADER_BACKGROUND_WGSL,
            &[],
            size_of::<BgImmediates>() as u32,
            PrimitiveTopology::TriangleList,
            ColorTargetState::new(fmt),
        )?;
        let win_pipe = make_quad_pipe(
            &device,
            "win3d",
            SHADER_WINDOW_3D_WGSL,
            &[&tex_layout],
            size_of::<WindowImmediates>() as u32,
            PrimitiveTopology::TriangleList,
            ColorTargetState::new(fmt).with_blend(BlendState::ALPHA_BLENDING),
        )?;
        let cursor_pipe = make_quad_pipe(
            &device,
            "cursor",
            SHADER_CURSOR_WGSL,
            &[],
            size_of::<CursorImmediates>() as u32,
            PrimitiveTopology::TriangleStrip,
            ColorTargetState::new(fmt).with_blend(BlendState::INVERT_COLOR),
        )?;

        let ui_shader = device.create_shader_module(&ShaderModuleDescriptor {
            label: Some("ui_overlay"),
            source: ShaderSource::Wgsl(SHADER_UI_OVERLAY_WGSL),
        })?;
        let ui_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("ui_layout"),
            bind_group_layouts: &[&tex_layout],
            immediate_ranges: &[ImmediateDataRange {
                stages: ShaderStages::VERTEX_FRAGMENT,
                offset: 0,
                size: size_of::<UiGlobals>() as u32,
            }],
        })?;
        let ui_attrs = [
            VertexAttribute {
                location: 0,
                offset: 0,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                location: 1,
                offset: 16,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                location: 2,
                offset: 32,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                location: 3,
                offset: 48,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                location: 4,
                offset: 64,
                format: VertexFormat::Float32x4,
            },
            VertexAttribute {
                location: 5,
                offset: 80,
                format: VertexFormat::Uint32,
            },
        ];
        let ui_vbl = [VertexBufferLayout {
            array_stride: size_of::<UiInstance>() as u32,
            step_instance: true,
            attributes: &ui_attrs,
        }];
        let ui_targets = [ColorTargetState::new(fmt).with_blend(BlendState::ALPHA_BLENDING)];
        let ui_pipe = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("ui_overlay_pipe"),
            layout: &ui_layout,
            vertex: VertexState {
                module: &ui_shader,
                entry_point: "vs_main",
                buffers: &ui_vbl,
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleList,
            },
            multisample: MultisampleState::default(),
            fragment: Some(FragmentState {
                module: &ui_shader,
                entry_point: "fs_main",
                targets: &ui_targets,
            }),
        })?;

        let bg_tex = device.create_texture(&TextureDescriptor::new_2d(
            Some("bg_cache"),
            extent.width,
            extent.height,
            fmt,
            TextureUsages::COLOR_ATTACHMENT | TextureUsages::COPY_SOURCE,
        ))?;
        let bg_view = bg_tex.create_view(&TextureViewDescriptor::default())?;
        let img_cnt = swapchain.image_count();
        Ok(Self {
            device,
            queue,
            display: output_display,
            active_mode,
            swapchain,
            font,
            damage_ring: SwapchainDamageRing::new(img_cnt, extent.to_core()),
            layouts_init: vec![false; img_cnt],
            tex_cache: HashMap::new(),
            retired_buffers: HashSet::new(),
            tex_layout,
            sampler,
            dummy_bg,
            dummy_opaque_bg,
            font_bg,
            ui_buf,
            ui_cap,
            bg_pipe,
            win_pipe,
            ui_pipe,
            cursor_pipe,
            bg_tex,
            bg_view,
            bg_valid: false,
            live_capture: None,
            captured_this_frame: false,
            last_cursor_rect: DamageRect::EMPTY,
            last_damage: Vec::new(),
        })
    }

    pub fn extent(&self) -> Extent2D {
        self.swapchain.extent()
    }
    pub fn last_damage_rects(&self) -> &[DamageRect] {
        &self.last_damage
    }
    pub fn captured_live(&self) -> Option<&Texture> {
        self.captured_this_frame
            .then(|| self.live_capture.as_ref().map(|(t, _)| t))
            .flatten()
    }
    pub fn clear_live_capture(&mut self) {
        self.live_capture = None;
        self.captured_this_frame = false;
    }
    pub fn invalidate_all(&mut self) {
        self.damage_ring.invalidate_all();
        self.bg_valid = false;
    }
    pub fn push_damage(&mut self, region: &DamageRegion) {
        self.damage_ring.push_scene_damage(region);
    }
    pub fn push_damage_rect(&mut self, rect: DamageRect) {
        self.damage_ring.push_rect(rect);
    }
    pub fn any_dirty(&self) -> bool {
        self.damage_ring.any_slot_dirty()
    }
    pub fn latency_stats(&self) -> LatencyStats {
        self.device.reflex_timings(&self.swapchain)
    }
    pub fn supported_drm_modifiers(&self, fourcc: u32) -> Vec<u64> {
        TextureFormat::from_drm_fourcc(fourcc).map_or_else(Vec::new, |f| {
            self.device.adapter().query_supported_drm_modifiers(f)
        })
    }

    pub fn reconfigure_present_mode(&mut self, mode: PresentModeSetting) -> Result<(), GpuError> {
        self.clear_live_capture();
        let mut cfg = self.swapchain.configuration().clone();
        let desired = PresentMode::from_setting(mode);
        if cfg.present_mode == desired {
            return Ok(());
        }
        cfg.present_mode = desired;
        self.swapchain.reconfigure(&cfg)?;
        let n = self.swapchain.image_count();
        self.damage_ring.reset(n, self.extent().to_core());
        self.layouts_init = vec![false; n];
        self.bg_valid = false;
        self.last_cursor_rect = DamageRect::EMPTY;
        Ok(())
    }

    fn upload_ui_instances(&mut self, ui_instances: &[UiInstance]) {
        if ui_instances.len() > self.ui_cap {
            self.ui_cap = ui_instances.len().next_power_of_two();
            if let Ok(nb) = self.device.create_buffer(&BufferDescriptor {
                label: Some("ui_instances"),
                size: (self.ui_cap * size_of::<UiInstance>()) as u64,
                usage: BufferUsages::VERTEX | BufferUsages::MAP_WRITE,
                mapped_at_creation: false,
            }) {
                self.ui_buf = nb;
            }
        }
        if !ui_instances.is_empty()
            && let Ok(mut m) = self
                .ui_buf
                .map_range_mut(0, std::mem::size_of_val(ui_instances) as u64)
        {
            m.as_bytes_mut()
                .copy_from_slice(bytemuck::cast_slice(ui_instances));
        }
    }

    pub fn upload_buffer(&mut self, key: BufferKey, buf: Option<WindowBuffer>) {
        self.retired_buffers.remove(&key);
        let Some(buf) = buf else { return };
        match buf {
            WindowBuffer::DmaBuf {
                planes,
                width,
                height,
                format,
            } => {
                let Some(tf) = TextureFormat::from_drm_fourcc(format) else {
                    return;
                };
                if let Some(ex) = self.tex_cache.get_mut(&key)
                    && ex.width == width
                    && ex.height == height
                    && ex.format == tf
                {
                    for p in &planes {
                        wait_dmabuf_ready(p.file_descriptor.as_fd());
                    }
                    ex.mip_dirty = true;
                    return;
                }
                let descs: Vec<_> = planes
                    .iter()
                    .map(|p| DmaBufPlaneDescriptor {
                        fd: p.file_descriptor.as_fd(),
                        offset: p.offset,
                        stride: p.stride,
                        modifier: p.modifier,
                    })
                    .collect();
                let mut can_copy_source = true;
                let res = self
                    .device
                    .import_dmabuf_texture(&DmaBufImportDescriptor {
                        label: Some("dmabuf"),
                        width,
                        height,
                        format: tf,
                        planes: &descs,
                        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SOURCE,
                    })
                    .or_else(|_| {
                        can_copy_source = false;
                        self.device.import_dmabuf_texture(&DmaBufImportDescriptor {
                            label: Some("dmabuf"),
                            width,
                            height,
                            format: tf,
                            planes: &descs,
                            usage: TextureUsages::TEXTURE_BINDING,
                        })
                    });
                match res {
                    Ok(tex) => {
                        if let Some(c) = self.wrap_tex(tex, width, height, tf, can_copy_source) {
                            self.tex_cache.insert(key, c);
                        }
                    }
                    Err(e) => error!(%e, "DMA-BUF import failed"),
                }
            }
            WindowBuffer::Shm {
                fd,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let Some(sz) = (height as usize).checked_mul(stride as usize) else {
                    return;
                };
                let Ok(mem) = MappedMemory::map_readonly(fd.as_fd(), offset.max(0) as u64, sz)
                else {
                    return;
                };
                let tf =
                    TextureFormat::from_wl_shm_format(format).unwrap_or(TextureFormat::Bgra8Unorm);
                if let Some(ex) = self.tex_cache.get_mut(&key)
                    && ex.width == width
                    && ex.height == height
                    && ex.format == tf
                {
                    let _ = self.queue.write_texture(
                        &ex.texture,
                        0,
                        Origin3D::ZERO,
                        Extent3D {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        stride,
                        mem.as_bytes(),
                    );
                    ex.mip_dirty = true;
                    return;
                }
                if let Ok(tex) = self.device.create_texture(&TextureDescriptor::new_2d(
                    Some("shm"),
                    width,
                    height,
                    tf,
                    TextureUsages::COPY_SOURCE
                        | TextureUsages::COPY_DESTINATION
                        | TextureUsages::TEXTURE_BINDING,
                )) && self
                    .queue
                    .write_texture(
                        &tex,
                        0,
                        Origin3D::ZERO,
                        Extent3D {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        stride,
                        mem.as_bytes(),
                    )
                    .is_ok()
                    && let Some(c) = self.wrap_tex(tex, width, height, tf, true)
                {
                    self.tex_cache.insert(key, c);
                }
            }
        }
    }

    pub fn evict_buffer(&mut self, cid: u32, bid: u32, bgen: u64) {
        let key = BufferKey {
            client_id: cid,
            buffer_id: bid,
            generation: bgen,
        };
        if self.tex_cache.contains_key(&key) {
            self.retired_buffers.insert(key);
        }
    }

    pub fn evict_client(&mut self, cid: u32) {
        self.tex_cache.retain(|k, _| k.client_id != cid);
        self.retired_buffers.retain(|k| k.client_id != cid);
    }

    pub fn prune_retired_buffers(&mut self, in_use: &HashSet<BufferKey>) {
        self.retired_buffers.retain(|k| {
            if in_use.contains(k) {
                true
            } else {
                self.tex_cache.remove(k);
                false
            }
        });
    }

    fn wrap_tex(
        &self,
        tex: Texture,
        w: u32,
        h: u32,
        fmt: TextureFormat,
        can_copy_source: bool,
    ) -> Option<CachedTex> {
        let view = tex.create_view(&TextureViewDescriptor::default()).ok()?;
        let bg = self
            .device
            .create_bind_group(&BindGroupDescriptor {
                label: Some("client_bg"),
                layout: &self.tex_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&view),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(&self.sampler),
                    },
                ],
            })
            .ok()?;
        Some(CachedTex {
            texture: tex,
            _view: view,
            bind_group: bg,
            mip_texture: None,
            _mip_view: None,
            mip_bind_group: None,
            mip_dirty: true,
            can_copy_source,
            width: w,
            height: h,
            format: fmt,
        })
    }

    fn create_mip_target(
        &self,
        w: u32,
        h: u32,
        src_fmt: TextureFormat,
    ) -> Option<(Texture, TextureView, BindGroup)> {
        let levels = calc_mip_levels(w, h);
        if levels <= 1 {
            return None;
        }
        // Keep mipmaps in UNORM (perceptual sRGB) so thin white-on-dark desktop text
        // (e.g. Discord) does not bloom/glow from linear-light averaging.
        if !self.device.adapter().supports_linear_blit(src_fmt) {
            return None;
        }
        let tex = self
            .device
            .create_texture(&TextureDescriptor {
                label: Some("win_mip"),
                size: Extent3D {
                    width: w.max(1),
                    height: h.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: levels,
                dimension: TextureDimension::D2,
                format: src_fmt,
                usage: TextureUsages::COPY_SOURCE
                    | TextureUsages::COPY_DESTINATION
                    | TextureUsages::TEXTURE_BINDING,
                tiling: ImageTilingMode::Optimal,
            })
            .ok()?;
        let view = tex.create_view(&TextureViewDescriptor::default()).ok()?;
        let bg = self
            .device
            .create_bind_group(&BindGroupDescriptor {
                label: Some("win_mip_bg"),
                layout: &self.tex_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&view),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(&self.sampler),
                    },
                ],
            })
            .ok()?;
        Some((tex, view, bg))
    }

    fn prepare_tilted_mipmaps(&mut self, items: &[DrawItem]) -> Vec<(Texture, Texture, Extent3D)> {
        let mut need_alloc = Vec::new();
        let mut seen = HashSet::new();
        for it in items {
            if it.mode == 3 || is_tilt_flat(it.tilt) {
                continue;
            }
            if let Some(k) = it.buffer_key
                && seen.insert(k)
                && let Some(c) = self.tex_cache.get(&k)
                && c.can_copy_source
                && c.mip_dirty
                && c.mip_texture.is_none()
            {
                need_alloc.push((k, c.width, c.height, c.format));
            }
        }
        for (k, w, h, fmt) in need_alloc {
            if let Some((tex, view, bg)) = self.create_mip_target(w, h, fmt)
                && let Some(c) = self.tex_cache.get_mut(&k)
            {
                c.mip_texture = Some(tex);
                c._mip_view = Some(view);
                c.mip_bind_group = Some(bg);
            } else if let Some(c) = self.tex_cache.get_mut(&k) {
                c.can_copy_source = false;
            }
        }

        let mut blits = Vec::new();
        for k in seen {
            if let Some(c) = self.tex_cache.get_mut(&k)
                && c.can_copy_source
                && c.mip_dirty
                && let Some(ref mip_tex) = c.mip_texture
            {
                blits.push((
                    c.texture.clone(),
                    mip_tex.clone(),
                    Extent3D {
                        width: c.width,
                        height: c.height,
                        depth_or_array_layers: 1,
                    },
                ));
                c.mip_dirty = false;
            }
        }
        blits
    }

    fn resolve_item_binding(&self, it: &DrawItem, include_size_vel: bool) -> (&BindGroup, Vec4) {
        let flat = if is_tilt_flat(it.tilt) { 1.0 } else { 0.0 };
        let (svx, svy) = if include_size_vel {
            (it.size_vel.x, it.size_vel.y)
        } else {
            (0.0, 0.0)
        };
        if it.mode == 3 {
            return (&self.dummy_bg, Vec4::new(svx, svy, flat, 0.0));
        }
        let Some(k) = it.buffer_key else {
            let bg = if it.mode == 0 {
                &self.dummy_opaque_bg
            } else {
                &self.dummy_bg
            };
            return (bg, Vec4::new(svx, svy, flat, 0.0));
        };
        let Some(c) = self.tex_cache.get(&k) else {
            let bg = if it.mode == 0 {
                &self.dummy_opaque_bg
            } else {
                &self.dummy_bg
            };
            return (bg, Vec4::new(svx, svy, flat, 0.0));
        };
        if flat > 0.5 {
            return (&c.bind_group, Vec4::new(svx, svy, 1.0, 0.0));
        }
        if !c.mip_dirty
            && let Some(ref mip_bg) = c.mip_bind_group
        {
            return (mip_bg, Vec4::new(svx, svy, 0.0, 0.0));
        }
        (&c.bind_group, Vec4::new(svx, svy, 0.0, 1.0))
    }

    fn ensure_live_capture(&mut self, extent: Extent2D) -> Option<&(Texture, TextureView)> {
        let need = self.live_capture.as_ref().is_none_or(|(t, _)| {
            t.extent().width != extent.width || t.extent().height != extent.height
        });
        if need {
            let tex = self
                .device
                .create_texture(&TextureDescriptor::new_2d(
                    Some("live_cap"),
                    extent.width,
                    extent.height,
                    self.swapchain.format(),
                    TextureUsages::COLOR_ATTACHMENT
                        | TextureUsages::COPY_DESTINATION
                        | TextureUsages::COPY_SOURCE,
                ))
                .ok()?;
            let view = tex.create_view(&TextureViewDescriptor::default()).ok()?;
            self.live_capture = Some((tex, view));
        }
        self.live_capture.as_ref()
    }

    pub fn recreate_swapchain(&mut self) -> Result<(), GpuError> {
        self.clear_live_capture();
        let cfg = self.swapchain.configuration().clone();
        self.swapchain.reconfigure(&cfg)?;
        let n = self.swapchain.image_count();
        self.damage_ring.reset(n, self.extent().to_core());
        self.layouts_init = vec![false; n];
        self.bg_valid = false;
        self.last_cursor_rect = DamageRect::EMPTY;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_incremental(
        &mut self,
        time: f32,
        theme: ThemeMode,
        display_cfg: &DisplayConfig,
        include_cursor_in_capture: bool,
        include_hud_in_capture: bool,
        always_show_cursor_onscreen: bool,
        update_bg: bool,
        capture_copy: bool,
        items: &[DrawItem],
        ui_instances: &[UiInstance],
        cursor_pos: Vec2,
        prev_cursor_pos: Vec2,
        show_cursor: bool,
        cursor_size: f32,
        present_id: u64,
    ) -> FramePresentStatus {
        self.captured_this_frame = false;
        if let Err(e) = self.queue.poll() {
            return map_err(e);
        }
        let frame = match self
            .swapchain
            .acquire_next_frame(Duration::from_millis(250))
        {
            Ok(AcquireOutcome::Ok(f) | AcquireOutcome::Suboptimal(f)) => f,
            Ok(AcquireOutcome::OutOfDate) => return FramePresentStatus::SwapchainOutOfDate,
            Err(GpuError::Timeout) => return FramePresentStatus::Timeout,
            Err(e) => return map_err(e),
        };
        let slot = frame.image_index();
        let extent = self.extent();
        let core_ext = extent.to_core();
        let res = Vec2::new(extent.width as f32, extent.height as f32);
        let dark = if theme == ThemeMode::Dark { 1.0 } else { 0.0 };

        // Cover both the previously drawn cursor sweep and the new sweep across all slots.
        if !self.last_cursor_rect.is_empty() {
            self.damage_ring.push_rect(self.last_cursor_rect);
        }
        let draw_cursor_onscreen = show_cursor || always_show_cursor_onscreen;
        let cursor_rect = if draw_cursor_onscreen {
            let half = cursor_size * 0.5 + 10.0;
            DamageRect::from_f32_bounds(
                cursor_pos.x.min(prev_cursor_pos.x) - half,
                cursor_pos.y.min(prev_cursor_pos.y) - half,
                cursor_pos.x.max(prev_cursor_pos.x) + half,
                cursor_pos.y.max(prev_cursor_pos.y) + half,
                4.0,
                core_ext,
            )
        } else {
            DamageRect::EMPTY
        };
        if !cursor_rect.is_empty() {
            self.damage_ring.push_rect(cursor_rect);
        }
        self.last_cursor_rect = cursor_rect;

        let first_use = !self.layouts_init[slot];
        let raw_dirty =
            if first_use || update_bg || !display_cfg.incremental_present || capture_copy {
                self.layouts_init[slot] = true;
                let _ = self.damage_ring.take_for_image(slot);
                DamageRegion::full(core_ext)
            } else {
                self.damage_ring.take_for_image(slot)
            };
        let dirty = raw_dirty
            .aligned(CoreExtent::new(8, 8), core_ext)
            .simplify_for_surface(core_ext, 0.72);
        self.last_damage = dirty.rects().to_vec();

        self.upload_ui_instances(ui_instances);
        let mip_blits = self.prepare_tilted_mipmaps(items);
        let cursor_imm = CursorImmediates {
            pos: cursor_pos,
            prev_pos: prev_cursor_pos,
            size: Vec2::splat(cursor_size),
            resolution: res,
            radius: cursor_size * 0.5,
            _pad: 0.0,
        };

        let mut enc = match self.device.create_command_encoder(Some("noir_frame")) {
            Ok(e) => e,
            Err(e) => return map_err(e),
        };
        for it in items {
            if let Some(ref l) = it.lease {
                enc.retain_guard(l.clone());
            }
        }

        // Update perceptual-sRGB mipmaps for any tilted window whose buffer changed.
        for (src, dst, ext) in &mip_blits {
            if let Err(e) = enc
                .copy_texture_to_texture(
                    ImageCopyTexture {
                        texture: src,
                        mip_level: 0,
                        origin: Origin3D::ZERO,
                        aspect: TextureAspect::All,
                    },
                    ImageCopyTexture {
                        texture: dst,
                        mip_level: 0,
                        origin: Origin3D::ZERO,
                        aspect: TextureAspect::All,
                    },
                    *ext,
                )
                .and_then(|()| enc.generate_mipmaps(dst))
            {
                return map_err(e);
            }
        }

        if update_bg || !self.bg_valid {
            let mut pass = match enc.begin_render_pass(&RenderPassDescriptor {
                label: Some("bg"),
                render_area: None,
                color_attachments: &[ColorAttachment {
                    view: &self.bg_view,
                    operations: Operations {
                        load: LoadOp::DontCare,
                        store: StoreOp::Store,
                    },
                }],
                prepare_bind_groups: &[],
            }) {
                Ok(p) => p,
                Err(e) => return map_err(e),
            };
            let imm = BgImmediates {
                resolution: res,
                time,
                dark_mode: dark,
            };
            if let Err(e) = pass
                .set_pipeline(&self.bg_pipe)
                .and_then(|()| pass.set_immediates(0, &imm))
            {
                return map_err(e);
            }
            pass.draw(0..3, 0..1);
            self.bg_valid = true;
        }
        if !dirty.is_empty()
            && let Err(e) = enc.copy_texture_rects(&self.bg_tex, frame.texture(), dirty.rects())
        {
            return map_err(e);
        }

        let resolved: Vec<(&BindGroup, Vec4)> = items
            .iter()
            .map(|it| self.resolve_item_binding(it, true))
            .collect();
        let bgs: Vec<&BindGroup> = resolved.iter().map(|&(bg, _)| bg).collect();

        // 1. Scene pass (windows, coplanar subsurfaces, border overlays, layers, popups).
        if let Some(bbox) = dirty.bounding_box()
            && !items.is_empty()
        {
            let mut pass = match enc.begin_render_pass(&RenderPassDescriptor {
                label: Some("scene_pass"),
                render_area: Some(Rect2D::from_damage(bbox)),
                color_attachments: &[ColorAttachment {
                    view: frame.view(),
                    operations: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                }],
                prepare_bind_groups: &bgs,
            }) {
                Ok(p) => p,
                Err(e) => return map_err(e),
            };
            if let Err(e) = pass.set_pipeline(&self.win_pipe) {
                return map_err(e);
            }
            for &drect in dirty.rects() {
                pass.set_scissor(Rect2D::from_damage(drect));
                for (it, &(bg, filter_info)) in items.iter().zip(resolved.iter()) {
                    if !it.screen_bounds.overlaps_or_touches(drect) {
                        continue;
                    }
                    let imm = WindowImmediates {
                        center_size: Vec4::new(it.center.x, it.center.y, it.size.x, it.size.y),
                        viewport_tilt: Vec4::new(res.x, res.y, it.tilt[0], it.tilt[1]),
                        tex_rect: it.tex_rect,
                        content_info: it.content_info,
                        fx_style: Vec4::new(
                            it.motion_vel.x,
                            it.motion_vel.y,
                            it.corner_radius,
                            it.border_thickness,
                        ),
                        border_color: it.border_color,
                        flags: Vec4::new(
                            it.mode as f32,
                            dark,
                            if it.focused { 1.0 } else { 0.0 },
                            10.0,
                        ),
                        filter_info,
                    };
                    if let Err(e) = pass
                        .set_bind_group(0, bg)
                        .and_then(|()| pass.set_immediates(0, &imm))
                    {
                        return map_err(e);
                    }
                    pass.draw(0..6, 0..1);
                }
            }
        }

        // Capture without HUD (either scene-only, or scene + cursor drawn separately on live_capture
        // so the onscreen cursor can stay strictly on top of HUD with zero double-inversion).
        if capture_copy && !include_hud_in_capture {
            let cap_pair = self.ensure_live_capture(extent).cloned();
            if let Some((dst, dst_view)) = cap_pair
                && enc
                    .copy_texture_to_texture(
                        ImageCopyTexture {
                            texture: frame.texture(),
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        ImageCopyTexture {
                            texture: &dst,
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        extent.to_3d(),
                    )
                    .is_ok()
            {
                if include_cursor_in_capture && draw_cursor_onscreen && !cursor_rect.is_empty() {
                    let mut cpass = match enc.begin_render_pass(&RenderPassDescriptor {
                        label: Some("live_cap_cursor"),
                        render_area: Some(Rect2D::from_damage(cursor_rect)),
                        color_attachments: &[ColorAttachment {
                            view: &dst_view,
                            operations: Operations {
                                load: LoadOp::Load,
                                store: StoreOp::Store,
                            },
                        }],
                        prepare_bind_groups: &[],
                    }) {
                        Ok(p) => p,
                        Err(e) => return map_err(e),
                    };
                    if let Err(e) = cpass
                        .set_pipeline(&self.cursor_pipe)
                        .and_then(|()| cpass.set_immediates(0, &cursor_imm))
                    {
                        return map_err(e);
                    }
                    cpass.set_scissor(Rect2D::from_damage(cursor_rect));
                    cpass.draw(0..4, 0..1);
                }
                self.captured_this_frame = true;
            }
        }

        // 2. HUD / UI pass — strictly scissored to dirty.rects().
        if let Some(bbox) = dirty.bounding_box()
            && !ui_instances.is_empty()
        {
            let mut pass = match enc.begin_render_pass(&RenderPassDescriptor {
                label: Some("ui_pass"),
                render_area: Some(Rect2D::from_damage(bbox)),
                color_attachments: &[ColorAttachment {
                    view: frame.view(),
                    operations: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                }],
                prepare_bind_groups: &[&self.font_bg],
            }) {
                Ok(p) => p,
                Err(e) => return map_err(e),
            };
            if let Err(e) = pass
                .set_pipeline(&self.ui_pipe)
                .and_then(|()| pass.set_bind_group(0, &self.font_bg))
                .and_then(|()| {
                    pass.set_immediates(
                        0,
                        &UiGlobals {
                            resolution: res,
                            time,
                            _pad: 0.0,
                        },
                    )
                })
            {
                return map_err(e);
            }
            pass.set_vertex_buffer(0, &self.ui_buf);
            for &drect in dirty.rects() {
                pass.set_scissor(Rect2D::from_damage(drect));
                pass.draw(0..6, 0..ui_instances.len() as u32);
            }
        }

        // Capture with HUD and without cursor.
        if capture_copy && include_hud_in_capture && !include_cursor_in_capture {
            let cap_pair = self.ensure_live_capture(extent).cloned();
            if let Some((dst, _)) = cap_pair
                && enc
                    .copy_texture_to_texture(
                        ImageCopyTexture {
                            texture: frame.texture(),
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        ImageCopyTexture {
                            texture: &dst,
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        extent.to_3d(),
                    )
                    .is_ok()
            {
                self.captured_this_frame = true;
            }
        }

        // 3. Final cursor pass — ALWAYS rendered after `ui_pass` so cursor sits on top of everything.
        if let Some(bbox) = dirty.bounding_box()
            && draw_cursor_onscreen
            && !cursor_rect.is_empty()
        {
            let mut pass = match enc.begin_render_pass(&RenderPassDescriptor {
                label: Some("cursor_pass"),
                render_area: Some(Rect2D::from_damage(bbox)),
                color_attachments: &[ColorAttachment {
                    view: frame.view(),
                    operations: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                }],
                prepare_bind_groups: &[],
            }) {
                Ok(p) => p,
                Err(e) => return map_err(e),
            };
            if let Err(e) = pass
                .set_pipeline(&self.cursor_pipe)
                .and_then(|()| pass.set_immediates(0, &cursor_imm))
            {
                return map_err(e);
            }
            for &drect in dirty.rects() {
                if drect.overlaps_or_touches(cursor_rect) {
                    pass.set_scissor(Rect2D::from_damage(drect));
                    pass.draw(0..4, 0..1);
                }
            }
        }

        // Capture with HUD and cursor (exact WYSIWYG).
        if capture_copy && include_hud_in_capture && include_cursor_in_capture {
            let cap_pair = self.ensure_live_capture(extent).cloned();
            if let Some((dst, _)) = cap_pair
                && enc
                    .copy_texture_to_texture(
                        ImageCopyTexture {
                            texture: frame.texture(),
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        ImageCopyTexture {
                            texture: &dst,
                            mip_level: 0,
                            origin: Origin3D::ZERO,
                            aspect: TextureAspect::All,
                        },
                        extent.to_3d(),
                    )
                    .is_ok()
            {
                self.captured_this_frame = true;
            }
        }

        let cmd = match enc.finish() {
            Ok(c) => c,
            Err(e) => return map_err(e),
        };
        match self.queue.submit_and_present_with_damage(
            [cmd],
            frame,
            dirty.rects(),
            display_cfg.incremental_present,
            present_id,
        ) {
            Ok(PresentStatus::Ok) => FramePresentStatus::Ok,
            Ok(PresentStatus::OutOfDate) => {
                self.captured_this_frame = false;
                FramePresentStatus::SwapchainOutOfDate
            }
            Err(e) => {
                self.captured_this_frame = false;
                map_err(e)
            }
        }
    }

    pub fn capture_offscreen(
        &mut self,
        time: f32,
        theme: ThemeMode,
        items: &[DrawItem],
        ui_instances: &[UiInstance],
        cursor: Option<(Vec2, f32)>,
    ) -> Result<OffscreenCapture, Box<dyn Error>> {
        let extent = self.extent();
        let res = Vec2::new(extent.width as f32, extent.height as f32);
        let dark = if theme == ThemeMode::Dark { 1.0 } else { 0.0 };
        if !ui_instances.is_empty() {
            self.upload_ui_instances(ui_instances);
        }
        let mip_blits = self.prepare_tilted_mipmaps(items);
        let texture = self.device.create_texture(&TextureDescriptor::new_2d(
            Some("offscreen"),
            extent.width,
            extent.height,
            self.swapchain.format(),
            TextureUsages::COLOR_ATTACHMENT | TextureUsages::COPY_SOURCE,
        ))?;
        let view = texture.create_view(&TextureViewDescriptor::default())?;
        let resolved: Vec<(&BindGroup, Vec4)> = items
            .iter()
            .map(|it| self.resolve_item_binding(it, false))
            .collect();
        let mut prepare: Vec<&BindGroup> = resolved.iter().map(|&(bg, _)| bg).collect();
        if !ui_instances.is_empty() {
            prepare.push(&self.font_bg);
        }
        let mut enc = self.device.create_command_encoder(Some("offscreen"))?;
        for (src, dst, ext) in &mip_blits {
            enc.copy_texture_to_texture(
                ImageCopyTexture {
                    texture: src,
                    mip_level: 0,
                    origin: Origin3D::ZERO,
                    aspect: TextureAspect::All,
                },
                ImageCopyTexture {
                    texture: dst,
                    mip_level: 0,
                    origin: Origin3D::ZERO,
                    aspect: TextureAspect::All,
                },
                *ext,
            )?;
            enc.generate_mipmaps(dst)?;
        }
        {
            let mut pass = enc.begin_render_pass(&RenderPassDescriptor {
                label: Some("offscreen_pass"),
                render_area: None,
                color_attachments: &[ColorAttachment {
                    view: &view,
                    operations: Operations {
                        load: LoadOp::Clear(Color::from_f32_array([0.0, 0.0, 0.0, 1.0])),
                        store: StoreOp::Store,
                    },
                }],
                prepare_bind_groups: &prepare,
            })?;
            pass.set_pipeline(&self.bg_pipe)?;
            pass.set_immediates(
                0,
                &BgImmediates {
                    resolution: res,
                    time,
                    dark_mode: dark,
                },
            )?;
            pass.draw(0..3, 0..1);
            if !items.is_empty() {
                pass.set_pipeline(&self.win_pipe)?;
                for (it, &(bg, filter_info)) in items.iter().zip(resolved.iter()) {
                    let imm = WindowImmediates {
                        center_size: Vec4::new(it.center.x, it.center.y, it.size.x, it.size.y),
                        viewport_tilt: Vec4::new(res.x, res.y, it.tilt[0], it.tilt[1]),
                        tex_rect: it.tex_rect,
                        content_info: it.content_info,
                        fx_style: Vec4::new(0.0, 0.0, it.corner_radius, it.border_thickness),
                        border_color: it.border_color,
                        flags: Vec4::new(
                            it.mode as f32,
                            dark,
                            if it.focused { 1.0 } else { 0.0 },
                            10.0,
                        ),
                        filter_info,
                    };
                    pass.set_bind_group(0, bg)?;
                    pass.set_immediates(0, &imm)?;
                    pass.draw(0..6, 0..1);
                }
            }
            if !ui_instances.is_empty() {
                pass.set_pipeline(&self.ui_pipe)?;
                pass.set_bind_group(0, &self.font_bg)?;
                pass.set_immediates(
                    0,
                    &UiGlobals {
                        resolution: res,
                        time,
                        _pad: 0.0,
                    },
                )?;
                pass.set_vertex_buffer(0, &self.ui_buf);
                pass.draw(0..6, 0..ui_instances.len() as u32);
            }
            if let Some((cpos, csize)) = cursor {
                let imm = CursorImmediates {
                    pos: cpos,
                    prev_pos: cpos,
                    size: Vec2::splat(csize),
                    resolution: res,
                    radius: csize * 0.5,
                    _pad: 0.0,
                };
                pass.set_pipeline(&self.cursor_pipe)?;
                pass.set_immediates(0, &imm)?;
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([enc.finish()?])?;
        Ok(OffscreenCapture { texture, extent })
    }

    pub fn readback_region(
        &self,
        cap: &OffscreenCapture,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let raw = self.queue.readback_texture_region(
            &cap.texture,
            0,
            Origin3D { x, y, z: 0 },
            Extent3D {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        )?;
        let mut rgba = Vec::with_capacity(raw.len());
        let (px, _) = raw.as_chunks::<4>();
        for &[b, g, r, _] in px {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        Ok(rgba)
    }

    pub fn copy_texture(&self, src: &Texture, dst: &Texture) -> Result<(), GpuError> {
        let ext = Extent3D {
            width: dst.extent().width.min(src.extent().width),
            height: dst.extent().height.min(src.extent().height),
            depth_or_array_layers: 1,
        };
        let mut enc = self.device.create_command_encoder(Some("copy_tex"))?;
        enc.copy_texture_to_texture(
            ImageCopyTexture {
                texture: src,
                mip_level: 0,
                origin: Origin3D::ZERO,
                aspect: TextureAspect::All,
            },
            ImageCopyTexture {
                texture: dst,
                mip_level: 0,
                origin: Origin3D::ZERO,
                aspect: TextureAspect::All,
            },
            ext,
        )?;
        self.queue.submit([enc.finish()?])?;
        self.queue.wait_idle()
    }
    pub fn readback_bgra(&self, src: &Texture, w: u32, h: u32) -> Result<Vec<u8>, GpuError> {
        self.queue.readback_texture_region(
            src,
            0,
            Origin3D::ZERO,
            Extent3D {
                width: w.min(src.extent().width),
                height: h.min(src.extent().height),
                depth_or_array_layers: 1,
            },
        )
    }
}

pub struct Nv12ExportSlot {
    pub buffer: Buffer,
    pub fd: OwnedFd,
    pub y_offset: u64,
    pub uv_offset: u64,
    pub pitch: u32,
    pub total_size: u64,
    bg: BindGroup,
}
pub struct Nv12ComputeExporter {
    pub origin_x: u32,
    pub origin_y: u32,
    pub width: u32,
    pub height: u32,
    pub slots: Vec<Nv12ExportSlot>,
    src_tex: Texture,
    _src_view: TextureView,
    _ubo: Buffer,
    pipe: ComputePipeline,
}
impl Nv12ComputeExporter {
    pub fn new(
        device: &Device,
        queue: &Queue,
        origin_x: u32,
        origin_y: u32,
        width: u32,
        height: u32,
        slot_count: usize,
    ) -> Result<Self, Box<dyn Error>> {
        let (width, height) = ((width & !1).max(2), (height & !1).max(2));
        let pitch = ((width + 255) & !255).max(256);
        let y_sz = u64::from(pitch) * u64::from(height);
        let uv_sz = u64::from(pitch) * u64::from(height.div_ceil(2));
        let shader = device.create_shader_module(&ShaderModuleDescriptor {
            label: Some("nv12"),
            source: ShaderSource::Wgsl(SHADER_BGRA_TO_NV12_WGSL),
        })?;
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("nv12_l"),
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: false },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Storage { read_only: false },
                        min_binding_size: Some(y_sz),
                    },
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Storage { read_only: false },
                        min_binding_size: Some(uv_sz),
                    },
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        min_binding_size: Some(size_of::<Nv12Params>() as u64),
                    },
                },
            ],
        })?;
        let pl = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("nv12_pl"),
            bind_group_layouts: &[&layout],
            immediate_ranges: &[],
        })?;
        let pipe = device.create_compute_pipeline(&ComputePipelineDescriptor {
            label: Some("nv12_p"),
            layout: &pl,
            module: &shader,
            entry_point: "main",
        })?;
        let src_tex = device.create_texture(&TextureDescriptor::new_2d(
            Some("nv12_src"),
            width,
            height,
            TextureFormat::Bgra8Unorm,
            TextureUsages::COPY_DESTINATION | TextureUsages::TEXTURE_BINDING,
        ))?;
        let src_view = src_tex.create_view(&TextureViewDescriptor::default())?;
        let ubo = device.create_buffer_init(
            queue,
            &BufferInitDescriptor {
                label: Some("nv12_u"),
                contents: bytemuck::bytes_of(&Nv12Params {
                    width,
                    height,
                    y_stride_u32: pitch / 4,
                    uv_stride_u32: pitch / 4,
                }),
                usage: BufferUsages::UNIFORM,
            },
        )?;
        let mut slots = Vec::with_capacity(slot_count);
        for i in 0..slot_count {
            let exp = device.create_exported_buffer(&ExternalBufferExportDescriptor {
                label: Some(&format!("nv12_{i}")),
                size: y_sz + uv_sz,
                usage: BufferUsages::STORAGE
                    | BufferUsages::COPY_SOURCE
                    | BufferUsages::EXTERNAL_OPAQUE_FD,
                handle_type: ExternalMemoryHandleKind::OpaqueFd,
            })?;
            let bg = device.create_bind_group(&BindGroupDescriptor {
                label: Some("nv12_bg"),
                layout: &layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(&src_view),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Buffer(BufferBinding {
                            buffer: &exp.buffer,
                            offset: 0,
                            size: Some(y_sz),
                        }),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Buffer(BufferBinding {
                            buffer: &exp.buffer,
                            offset: y_sz,
                            size: Some(uv_sz),
                        }),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Buffer(BufferBinding {
                            buffer: &ubo,
                            offset: 0,
                            size: Some(size_of::<Nv12Params>() as u64),
                        }),
                    },
                ],
            })?;
            slots.push(Nv12ExportSlot {
                buffer: exp.buffer,
                fd: exp.fd,
                y_offset: 0,
                uv_offset: y_sz,
                pitch,
                total_size: exp.allocation_size,
                bg,
            });
        }
        Ok(Self {
            origin_x,
            origin_y,
            width,
            height,
            slots,
            src_tex,
            _src_view: src_view,
            _ubo: ubo,
            pipe,
        })
    }
    pub fn convert(
        &self,
        dev: &Device,
        q: &Queue,
        src: &Texture,
        slot: usize,
    ) -> Result<(), Box<dyn Error>> {
        let mut enc = dev.create_command_encoder(Some("nv12_c"))?;
        enc.copy_texture_to_texture(
            ImageCopyTexture {
                texture: src,
                mip_level: 0,
                origin: Origin3D {
                    x: self.origin_x,
                    y: self.origin_y,
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            ImageCopyTexture {
                texture: &self.src_tex,
                mip_level: 0,
                origin: Origin3D::ZERO,
                aspect: TextureAspect::All,
            },
            Extent3D {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        )?;
        {
            let mut pass = enc.begin_compute_pass(&ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipe);
            pass.set_bind_group(0, &self.slots[slot].bg)?;
            pass.dispatch_workgroups(
                self.width.div_ceil(4).div_ceil(16),
                self.height.div_ceil(2).div_ceil(16),
                1,
            );
        }
        q.submit([enc.finish()?])?;
        q.wait_idle()?;
        Ok(())
    }
    pub fn readback_nv12(
        &self,
        dev: &Device,
        q: &Queue,
        slot: usize,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let s = &self.slots[slot];
        let st = dev.create_buffer(&BufferDescriptor {
            label: Some("nv12_rb"),
            size: s.buffer.size(),
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DESTINATION,
            mapped_at_creation: false,
        })?;
        let mut enc = dev.create_command_encoder(Some("nv12_rb"))?;
        enc.copy_buffer_to_buffer(&s.buffer, 0, &st, 0, s.buffer.size())?;
        q.submit([enc.finish()?])?;
        q.wait_idle()?;
        Ok(st.map()?.as_bytes().to_vec())
    }
}

fn make_quad_pipe(
    dev: &Device,
    label: &str,
    wgsl: &str,
    layouts: &[&BindGroupLayout],
    imm_sz: u32,
    topology: PrimitiveTopology,
    target: ColorTargetState,
) -> Result<RenderPipeline, GpuError> {
    let sh = dev.create_shader_module(&ShaderModuleDescriptor {
        label: Some(label),
        source: ShaderSource::Wgsl(wgsl),
    })?;
    let ranges = if imm_sz > 0 {
        vec![ImmediateDataRange {
            stages: ShaderStages::VERTEX_FRAGMENT,
            offset: 0,
            size: imm_sz,
        }]
    } else {
        Vec::new()
    };
    let pl = dev.create_pipeline_layout(&PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: layouts,
        immediate_ranges: &ranges,
    })?;
    let targets = [target];
    dev.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some(label),
        layout: &pl,
        vertex: VertexState {
            module: &sh,
            entry_point: "vs_main",
            buffers: &[],
        },
        primitive: PrimitiveState { topology },
        multisample: MultisampleState::default(),
        fragment: Some(FragmentState {
            module: &sh,
            entry_point: "fs_main",
            targets: &targets,
        }),
    })
}

fn map_err(e: GpuError) -> FramePresentStatus {
    match e {
        GpuError::DeviceLost => FramePresentStatus::DeviceLost,
        GpuError::SwapchainOutOfDate => FramePresentStatus::SwapchainOutOfDate,
        GpuError::Timeout => FramePresentStatus::Timeout,
        other => {
            error!(%other, "GPU error");
            FramePresentStatus::SwapchainOutOfDate
        }
    }
}
fn select_mode<'a>(disp: &'a PhysicalDisplay, cfg: &DisplayConfig) -> Option<&'a DisplayMode> {
    if cfg.width.is_some() || cfg.height.is_some() || cfg.refresh_hz.is_some() {
        let tmhz = cfg.refresh_hz.map(|hz| hz * 1000);
        if let Some(best) = disp.modes.iter().min_by_key(|m| {
            let rp = match (cfg.width, cfg.height) {
                (Some(w), Some(h)) if m.width == w && m.height == h => 0u64,
                (Some(w), Some(h)) => {
                    u64::from(m.width.abs_diff(w)) + u64::from(m.height.abs_diff(h)) + 10_000
                }
                _ => 0,
            };
            (
                rp,
                tmhz.map_or(0, |t| u64::from(m.refresh_millihertz.abs_diff(t))),
            )
        }) {
            return Some(best);
        }
    }
    disp.preferred_mode()
}
