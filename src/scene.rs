//! Layered scene graph with:
//! - Exact Wayland `buffer_scale` -> `wp_viewporter` -> `xdg_surface::set_window_geometry`
//!   composition across rendering, hit-testing, input regions, and damage projection (GTK4/Nautilus)
//! - True initial centering using the client's actual committed buffer size (skipping tiny 1x1 init buffers)
//! - Coplanar `wl_subsurface` projection clipped to parent rounded corners + border overlay on top
//! - `root_window_for` helper so clicking/hovering subsurfaces or popups properly focuses the parent toplevel
//! - Guaranteed cleanup of all client surfaces on `ClientDisconnected` (no orphan windows on kill)
//! - Exact isotropic 2D-plane tilt projection + closed-form ray-plane inverse hit-test
//! - Unfocused windows retain their tilt from before losing focus (unless tilt is disabled/fullscreen)
//! - Confined-pointer screen clamping & cursor-position-hint inverse projection
//! - Tight damage rects (`SHADOW_PAD_PX = 10.0`, clamped `2.0 px` partial damage, tight popup/subsurface bounds)
//! - Workspace-scoped game overlay layers & deduplicated layer configures
//! - Aligned non-stretching resize preview & per-edge velocity tracking for move + resize motion blur

use glam::{Vec2, Vec3, Vec4};
use noir_core::config::{LayerOverride, MotionConfig, NoirConfig, ThemeMode};
use noir_core::damage::{DamageRect, DamageRegion, Extent2D};
use noir_wayland::{
    CompositorWaylandEvent, LayerLevel, LayerSurfaceCommit, WaylandHost, WindowKey,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info};

const SHADOW_PAD_PX: f32 = 10.0;
const LAYER_KB_EXCLUSIVE: u32 = 1;
const LAYER_KB_ON_DEMAND: u32 = 2;

fn is_game_overlay_layer(namespace: &str) -> bool {
    let ns = namespace.to_ascii_lowercase();
    ns.contains("discord")
        || ns.contains("sunbird")
        || ns.contains("phoenix")
        || ns.contains("game-overlay")
        || ns.contains("game_overlay")
}

#[derive(Default)]
pub struct BufferReleaseSink {
    pending: Mutex<Vec<(u32, u32, u64)>>,
}
impl BufferReleaseSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn push(&self, cid: u32, bid: u32, bgen: u64) {
        self.pending.lock().unwrap().push((cid, bid, bgen));
    }
    pub fn drain(&self) -> Vec<(u32, u32, u64)> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

pub struct BufferLease {
    cid: u32,
    bid: u32,
    bgen: u64,
    sink: Arc<BufferReleaseSink>,
}
impl BufferLease {
    pub fn new(cid: u32, bid: u32, bgen: u64, sink: Arc<BufferReleaseSink>) -> Arc<Self> {
        Arc::new(Self {
            cid,
            bid,
            bgen,
            sink,
        })
    }
}
impl Drop for BufferLease {
    fn drop(&mut self) {
        self.sink.push(self.cid, self.bid, self.bgen);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BufferKey {
    pub client_id: u32,
    pub buffer_id: u32,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragData {
    Move {
        grab_offset: Vec2,
    },
    Resize {
        anchor: Vec2,
        start_ptr: Vec2,
        start_size: Vec2,
        left: bool,
        top: bool,
    },
}

pub struct DrawItem {
    pub center: Vec2,
    pub size: Vec2,
    pub tilt: [f32; 2],
    pub tex_rect: Vec4,
    pub content_info: Vec4,
    pub motion_vel: Vec2,
    pub size_vel: Vec2,
    pub corner_radius: f32,
    pub border_thickness: f32,
    pub border_color: Vec4,
    /// `0` = normal opaque window, `1` = standalone alpha surface (popup/layer),
    /// `2` = coplanar child subsurface clipped to parent rounded rect, `3` = border-only overlay.
    pub mode: u32,
    pub focused: bool,
    pub screen_bounds: DamageRect,
    pub buffer_key: Option<BufferKey>,
    pub lease: Option<Arc<BufferLease>>,
}

#[inline]
pub fn tilt_basis(tilt: [f32; 2]) -> (Vec3, Vec3, Vec3) {
    let (sp, cp) = tilt[0].sin_cos();
    let (sy, cy) = tilt[1].sin_cos();
    let right = Vec3::new(cy, sy * sp, -sy * cp);
    let up = Vec3::new(0.0, cp, sp);
    let normal = Vec3::new(sy, -cy * sp, cy * cp);
    (right, up, normal)
}

#[inline]
pub fn focal_distance(viewport: Extent2D) -> f32 {
    (viewport.width.max(viewport.height).max(1) as f32) * 1.5
}

pub fn project_local(
    center: Vec2,
    size: Vec2,
    tilt: [f32; 2],
    u: f32,
    v: f32,
    focal: f32,
) -> [f32; 2] {
    let hw = (size.x * 0.5).max(0.5);
    let hh = (size.y * 0.5).max(0.5);
    let (right, up, _) = tilt_basis(tilt);
    let p3 = right * (u * hw) + up * (v * hh);
    let w = ((focal + p3.z) / focal).max(0.25);
    [center.x + p3.x / w, center.y + p3.y / w]
}

pub fn projected_bounds(
    center: Vec2,
    size: Vec2,
    tilt: [f32; 2],
    trail: Vec2,
    viewport: Extent2D,
) -> DamageRect {
    let focal = focal_distance(viewport);
    let (pad_x, pad_y) = (
        SHADOW_PAD_PX + (trail.x.abs() * 0.95).min(80.0),
        SHADOW_PAD_PX + (trail.y.abs() * 0.95).min(80.0),
    );
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        let [x, y] = project_local(center, size, tilt, u, v, focal);
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    DamageRect::from_f32_bounds(
        min_x - pad_x,
        min_y - pad_y,
        max_x + pad_x,
        max_y + pad_y,
        2.0,
        viewport,
    )
}

pub fn unproject_hit(
    center: Vec2,
    size: Vec2,
    tilt: [f32; 2],
    cursor: Vec2,
    focal: f32,
) -> Option<Vec2> {
    let hw = (size.x * 0.5).max(0.5);
    let hh = (size.y * 0.5).max(0.5);
    let q = cursor - center;
    let (right, up, normal) = tilt_basis(tilt);
    let origin = Vec3::new(0.0, 0.0, -focal);
    let dir = Vec3::new(q.x, q.y, focal);
    let denom = dir.dot(normal);
    if denom.abs() < 1e-5 {
        return None;
    }
    let t = -origin.dot(normal) / denom;
    if t <= 0.0 {
        return None;
    }
    let hit = origin + dir * t;
    let lx = hit.dot(right);
    let ly = hit.dot(up);
    if lx.abs() <= hw && ly.abs() <= hh {
        Some(Vec2::new(lx + hw, ly + hh))
    } else {
        None
    }
}

pub struct SurfacePresentation {
    pub size: Vec2,
    pub buffer_size: Vec2,
    pub buffer_scale: f32,
    pub geometry: Option<[i32; 4]>,
    pub vp_src: Option<[f32; 4]>,
    pub vp_dst: Option<[i32; 2]>,
    pub buffer_key: Option<BufferKey>,
    pub lease: Option<Arc<BufferLease>>,
}
impl SurfacePresentation {
    pub fn new(size: Vec2) -> Self {
        Self {
            size,
            buffer_size: size,
            buffer_scale: 1.0,
            geometry: None,
            vp_src: None,
            vp_dst: None,
            buffer_key: None,
            lease: None,
        }
    }

    #[inline]
    fn logical_buffer_size(&self) -> Vec2 {
        (self.buffer_size / self.buffer_scale).max(Vec2::ONE)
    }

    #[inline]
    fn viewport_source_rect(&self) -> [f32; 4] {
        let buf_logical = self.logical_buffer_size();
        match self.vp_src {
            Some([sx, sy, sw, sh]) if sw > 0.0 && sh > 0.0 => [sx, sy, sw, sh],
            _ => [0.0, 0.0, buf_logical.x, buf_logical.y],
        }
    }

    /// Post-`wp_viewporter` logical surface dimensions (before `xdg_surface::set_window_geometry`).
    #[inline]
    pub fn surface_size(&self) -> Vec2 {
        let src = self.viewport_source_rect();
        match self.vp_dst {
            Some([dw, dh]) if dw > 0 && dh > 0 => Vec2::new(dw as f32, dh as f32),
            _ => Vec2::new(src[2], src[3]).max(Vec2::ONE),
        }
    }

    /// Surface-local coordinate corresponding to the top-left pixel `(0, 0)` of the rendered quad.
    /// Always matches `xdg_surface::set_window_geometry`'s `(gx, gy)` inside post-viewport space.
    #[inline]
    pub fn geom_origin(&self) -> Vec2 {
        match self.geometry {
            Some([gx, gy, gw, gh]) if gw > 0 && gh > 0 => Vec2::new(gx as f32, gy as f32),
            _ => Vec2::ZERO,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        cid: u32,
        w: u32,
        h: u32,
        buffer_scale: i32,
        geom: Option<[i32; 4]>,
        src: Option<[f32; 4]>,
        dst: Option<[i32; 2]>,
        bid: Option<u32>,
        bgen: u64,
        lease: Option<Arc<BufferLease>>,
    ) {
        self.buffer_scale = buffer_scale.max(1) as f32;
        if w > 0 && h > 0 {
            self.buffer_size = Vec2::new(w as f32, h as f32);
        }
        if let Some(g) = geom {
            self.geometry = Some(g);
        }
        self.vp_src = src;
        self.vp_dst = dst;

        // Wayland pipeline: buffer_scale -> wp_viewporter (surface_size) -> xdg window_geometry.
        let surf_size = self.surface_size();
        self.size = match self.geometry {
            Some([_, _, gw, gh]) if gw > 0 && gh > 0 => Vec2::new(gw as f32, gh as f32),
            _ => surf_size,
        };
        if let Some(id) = bid {
            let k = BufferKey {
                client_id: cid,
                buffer_id: id,
                generation: bgen,
            };
            if self.buffer_key != Some(k) {
                self.buffer_key = Some(k);
                self.lease = lease;
            }
        }
    }

    /// Exact normalized texture UV subrect composing `wp_viewporter` (`vp_src` -> `vp_dst`)
    /// with `xdg_surface::set_window_geometry` (`[gx, gy, gw, gh]`).
    pub fn tex_rect(&self) -> Vec4 {
        let buf_logical = self.logical_buffer_size();
        let src = self.viewport_source_rect();
        let surf_size = self.surface_size().max(Vec2::ONE);
        let origin = self.geom_origin();
        let vis_size = match self.geometry {
            Some([_, _, gw, gh]) if gw > 0 && gh > 0 => Vec2::new(gw as f32, gh as f32),
            _ => surf_size,
        };

        let buf_x = src[0] + (origin.x / surf_size.x) * src[2];
        let buf_y = src[1] + (origin.y / surf_size.y) * src[3];
        let buf_w = (vis_size.x / surf_size.x) * src[2];
        let buf_h = (vis_size.y / surf_size.y) * src[3];

        let u0 = (buf_x / buf_logical.x).clamp(0.0, 1.0);
        let v0 = (buf_y / buf_logical.y).clamp(0.0, 1.0);
        let uw = (buf_w / buf_logical.x).clamp(0.001, (1.0 - u0).max(0.001));
        let vh = (buf_h / buf_logical.y).clamp(0.001, (1.0 - v0).max(0.001));
        Vec4::new(u0, v0, uw, vh)
    }
}

pub struct Window {
    pub key: WindowKey,
    pub title: String,
    pub app_id: String,
    pub parent: Option<WindowKey>,
    pub workspace: u8,
    pub position: Vec2,
    pub needs_initial_center: bool,
    pub saved_rect: Option<(Vec2, Vec2)>,
    pub fullscreen: bool,
    pub layer_override: LayerOverride,
    pub forced_region: Option<[i32; 4]>,
    pub input_passthrough: bool,
    pub input_region: Option<Vec<[i32; 4]>>,
    pub pres: SurfacePresentation,
    pub configured_size: Option<Vec2>,
    pub resize_in_flight: bool,
    pub pending_resize: Option<(i32, i32)>,
    pub last_resize: Instant,
    pub resize_preview: Option<(Vec2, Vec2, bool, bool)>,
    pub resize_finishing: Option<(Instant, Vec2, bool, bool)>,
    pub tilt: [f32; 2],
    pub held_tilt: [f32; 2],
    pub tilt_vel: [f32; 2],
    pub prev_center: Vec2,
    pub prev_size: Vec2,
    pub motion_vel: Vec2,
    pub size_vel: Vec2,
    pub cached_bounds: DamageRect,
}
impl Window {
    #[inline]
    pub fn display_pos(&self) -> Vec2 {
        self.resize_preview.map_or(self.position, |(p, _, _, _)| p)
    }
    #[inline]
    pub fn display_size(&self) -> Vec2 {
        self.resize_preview.map_or(self.pres.size, |(_, s, _, _)| s)
    }
    pub fn center(&self) -> Vec2 {
        self.display_pos() + self.display_size() * 0.5
    }
    pub fn blur_trail(&self) -> Vec2 {
        self.motion_vel.abs() + self.size_vel.abs() * 0.5
    }
    pub fn content_info(&self) -> Vec4 {
        if let Some((_, dsize, left, top)) = self.resize_preview {
            let bsize = self.pres.size;
            let ox = if left { dsize.x - bsize.x } else { 0.0 };
            let oy = if top { dsize.y - bsize.y } else { 0.0 };
            Vec4::new(ox, oy, bsize.x.max(1.0), bsize.y.max(1.0))
        } else {
            Vec4::new(
                0.0,
                0.0,
                self.pres.size.x.max(1.0),
                self.pres.size.y.max(1.0),
            )
        }
    }
    pub fn bounds(&self, vp: Extent2D) -> DamageRect {
        projected_bounds(
            self.center(),
            self.display_size(),
            self.tilt,
            self.blur_trail(),
            vp,
        )
    }
}

pub struct LayerSurface {
    pub key: WindowKey,
    pub layer: LayerLevel,
    pub anchor: u32,
    pub desired_size: [u32; 2],
    pub exclusive_zone: i32,
    pub margin: [i32; 4],
    pub keyboard_interactivity: u32,
    pub namespace: String,
    pub overlay_workspace: Option<u8>,
    pub last_configured_size: Option<[u32; 2]>,
    pub input_region: Option<Vec<[i32; 4]>>,
    pub position: Vec2,
    pub pres: SurfacePresentation,
    pub cached_bounds: DamageRect,
}
impl LayerSurface {
    #[inline]
    fn visible_on(&self, active_ws: u8) -> bool {
        self.overlay_workspace.is_none_or(|ws| ws == active_ws)
    }
}

pub struct Popup {
    pub parent: WindowKey,
    pub rel_rect: [i32; 4],
    pub grabbed: bool,
    pub pres: SurfacePresentation,
}
pub struct Subsurface {
    pub parent: WindowKey,
    pub position: [i32; 2],
    pub input_region: Option<Vec<[i32; 4]>>,
    pub pres: SurfacePresentation,
}

pub struct SceneState {
    pub windows: HashMap<WindowKey, Window>,
    pub window_order: Vec<WindowKey>,
    pub layers: HashMap<WindowKey, LayerSurface>,
    pub layer_order: Vec<WindowKey>,
    pub popups: HashMap<WindowKey, Popup>,
    pub popup_order: Vec<WindowKey>,
    pub subsurfaces: HashMap<WindowKey, Subsurface>,
    pub subsurface_order: Vec<WindowKey>,
    pub active_workspace: u8,
    pub focused: Option<WindowKey>,
    pub focused_layer: Option<WindowKey>,
    pub screen_size: Vec2,
    pub usable_rect: [f32; 4],
    pub pending_damage: DamageRegion,
    pub pending_focus: Option<Option<WindowKey>>,
    pub pending_workspace: Option<u8>,
    pub pending_layer_configures: Vec<(WindowKey, u32, u32)>,
    pub close_requests: Vec<WindowKey>,
    pub pos_updates: Vec<(WindowKey, i32, i32)>,
    pub release_sink: Arc<BufferReleaseSink>,
}

impl SceneState {
    pub fn new(screen_size: Vec2) -> Self {
        Self {
            windows: HashMap::new(),
            window_order: Vec::new(),
            layers: HashMap::new(),
            layer_order: Vec::new(),
            popups: HashMap::new(),
            popup_order: Vec::new(),
            subsurfaces: HashMap::new(),
            subsurface_order: Vec::new(),
            active_workspace: 1,
            focused: None,
            focused_layer: None,
            screen_size,
            usable_rect: [0.0, 0.0, screen_size.x, screen_size.y],
            pending_damage: DamageRegion::full(Extent2D::new(
                screen_size.x as u32,
                screen_size.y as u32,
            )),
            pending_focus: None,
            pending_workspace: None,
            pending_layer_configures: Vec::new(),
            close_requests: Vec::new(),
            pos_updates: Vec::new(),
            release_sink: BufferReleaseSink::new(),
        }
    }

    pub fn viewport(&self) -> Extent2D {
        Extent2D::new(self.screen_size.x as u32, self.screen_size.y as u32)
    }
    pub fn damage(&mut self, rect: DamageRect) {
        self.pending_damage.push(rect, self.viewport());
    }
    pub fn damage_all(&mut self) {
        self.pending_damage
            .push(DamageRect::full(self.viewport()), self.viewport());
    }
    pub fn make_lease(&self, key: WindowKey, bid: u32, bgen: u64) -> Arc<BufferLease> {
        BufferLease::new(key.parts().0, bid, bgen, self.release_sink.clone())
    }

    /// Resolves a hit surface key (toplevel, child subsurface, or popup) back to its owning `xdg_toplevel`.
    /// Returns `None` for layer surfaces or unknown keys.
    pub fn root_window_for(&self, key: WindowKey) -> Option<WindowKey> {
        if self.windows.contains_key(&key) {
            return Some(key);
        }
        if let Some((root, _)) = self.resolve_subsurface_root(key) {
            return Some(root.key);
        }
        if let Some((root, _)) = self.resolve_popup_root(key) {
            return Some(root.key);
        }
        None
    }

    fn centered_pos_in_usable(&self, size: Vec2, stagger_index: usize) -> Vec2 {
        let [ux, uy, uw, uh] = self.usable_rect;
        let stagger = (stagger_index as f32 % 4.0) * 28.0;
        let base_x = ux + (uw - size.x) * 0.5;
        let base_y = uy + (uh - size.y) * 0.5;
        let max_x = (ux + uw - size.x).max(ux);
        let max_y = (uy + uh - size.y).max(uy);
        Vec2::new(
            (base_x + stagger).clamp(ux, max_x),
            (base_y + stagger).clamp(uy, max_y),
        )
    }

    pub fn active_workspace_window_keys(&self) -> HashSet<WindowKey> {
        self.windows
            .iter()
            .filter_map(|(&k, w)| (w.workspace == self.active_workspace).then_some(k))
            .collect()
    }

    #[inline]
    pub fn focused_is_fullscreen(&self) -> bool {
        self.focused
            .and_then(|k| self.windows.get(&k))
            .is_some_and(|w| w.workspace == self.active_workspace && w.fullscreen)
    }

    pub fn exclusive_layer(&self) -> Option<WindowKey> {
        for level in [
            LayerLevel::Overlay,
            LayerLevel::Top,
            LayerLevel::Bottom,
            LayerLevel::Background,
        ] {
            for &lk in self.layer_order.iter().rev() {
                if let Some(ls) = self.layers.get(&lk)
                    && ls.layer == level
                    && ls.visible_on(self.active_workspace)
                    && ls.keyboard_interactivity == LAYER_KB_EXCLUSIVE
                    && ls.pres.buffer_key.is_some()
                {
                    return Some(lk);
                }
            }
        }
        None
    }

    pub fn has_exclusive_layer(&self) -> bool {
        self.exclusive_layer().is_some()
    }

    pub fn effective_keyboard_focus(&self) -> Option<WindowKey> {
        let fl = self.focused_layer.filter(|k| {
            self.layers
                .get(k)
                .is_some_and(|ls| ls.visible_on(self.active_workspace))
        });
        self.exclusive_layer().or(fl).or(self.focused)
    }

    pub fn layer_keyboard_interactivity(&self, key: WindowKey) -> Option<u32> {
        self.layers.get(&key).map(|ls| ls.keyboard_interactivity)
    }

    pub fn set_focused_layer(&mut self, key: Option<WindowKey>) -> Option<WindowKey> {
        if self.has_exclusive_layer() && key != self.exclusive_layer() {
            return self.effective_keyboard_focus();
        }
        self.focused_layer = key;
        self.effective_keyboard_focus()
    }

    pub fn active_buffer_keys(&self) -> HashSet<BufferKey> {
        let mut keys = HashSet::new();
        for w in self.windows.values() {
            if let Some(k) = w.pres.buffer_key {
                keys.insert(k);
            }
        }
        for ls in self.layers.values() {
            if let Some(k) = ls.pres.buffer_key {
                keys.insert(k);
            }
        }
        for p in self.popups.values() {
            if let Some(k) = p.pres.buffer_key {
                keys.insert(k);
            }
        }
        for s in self.subsurfaces.values() {
            if let Some(k) = s.pres.buffer_key {
                keys.insert(k);
            }
        }
        keys
    }

    pub fn resolve_popup_root(&self, popup_key: WindowKey) -> Option<(&Window, Vec2)> {
        let mut offset = Vec2::ZERO;
        let mut cur = popup_key;
        for _ in 0..16 {
            let p = self.popups.get(&cur)?;
            offset += Vec2::new(p.rel_rect[0] as f32, p.rel_rect[1] as f32);
            if let Some(root) = self.windows.get(&p.parent) {
                return Some((root, offset));
            }
            if self.layers.contains_key(&p.parent) {
                return None;
            }
            cur = p.parent;
        }
        None
    }

    /// Walks subsurfaces straight up to a root `Window` (without crossing a popup).
    fn direct_window_subsurface(&self, sub_key: WindowKey) -> Option<(&Window, Vec2)> {
        let mut offset = Vec2::ZERO;
        let mut cur = sub_key;
        for _ in 0..16 {
            let s = self.subsurfaces.get(&cur)?;
            offset += Vec2::new(s.position[0] as f32, s.position[1] as f32);
            if let Some(root) = self.windows.get(&s.parent) {
                return Some((root, offset - root.pres.geom_origin()));
            }
            if !self.subsurfaces.contains_key(&s.parent) {
                return None;
            }
            cur = s.parent;
        }
        None
    }

    pub fn resolve_subsurface_root(&self, sub_key: WindowKey) -> Option<(&Window, Vec2)> {
        let mut offset = Vec2::ZERO;
        let mut cur = sub_key;
        for _ in 0..16 {
            let s = self.subsurfaces.get(&cur)?;
            offset += Vec2::new(s.position[0] as f32, s.position[1] as f32);
            if let Some(root) = self.windows.get(&s.parent) {
                return Some((root, offset - root.pres.geom_origin()));
            }
            if let Some(p) = self.popups.get(&s.parent)
                && let Some((root, po)) = self.resolve_popup_root(s.parent)
            {
                return Some((root, po + offset - p.pres.geom_origin()));
            }
            cur = s.parent;
        }
        None
    }

    fn child_projected_center(
        root: &Window,
        rel_offset: Vec2,
        child_size: Vec2,
        focal: f32,
    ) -> Vec2 {
        let rsize = root.display_size();
        let hw = (rsize.x * 0.5).max(0.5);
        let hh = (rsize.y * 0.5).max(0.5);
        let c = rel_offset + child_size * 0.5;
        let [px, py] = project_local(
            root.center(),
            rsize,
            root.tilt,
            (c.x - hw) / hw,
            (c.y - hh) / hh,
            focal,
        );
        Vec2::new(px, py)
    }

    pub fn local_coords_for(&self, key: WindowKey, cursor: Vec2) -> Vec2 {
        let focal = focal_distance(self.viewport());
        if let Some(w) = self.windows.get(&key) {
            if let Some(local) = unproject_hit(w.center(), w.display_size(), w.tilt, cursor, focal)
            {
                return local + w.pres.geom_origin();
            }
            return (cursor - w.display_pos()) + w.pres.geom_origin();
        }
        if let Some(ls) = self.layers.get(&key) {
            return cursor - ls.position;
        }
        if let Some(p) = self.popups.get(&key)
            && let Some((root, off)) = self.resolve_popup_root(key)
        {
            return cursor
                - (Self::child_projected_center(root, off, p.pres.size, focal)
                    - p.pres.size * 0.5)
                + p.pres.geom_origin();
        }
        if let Some(s) = self.subsurfaces.get(&key) {
            if let Some((root, off)) = self.direct_window_subsurface(key) {
                if let Some(local) =
                    unproject_hit(root.center(), root.display_size(), root.tilt, cursor, focal)
                {
                    return (local - off) + s.pres.geom_origin();
                }
                return (cursor - root.display_pos() - off) + s.pres.geom_origin();
            }
            if let Some((root, off)) = self.resolve_subsurface_root(key) {
                return cursor
                    - (Self::child_projected_center(root, off, s.pres.size, focal)
                        - s.pres.size * 0.5)
                    + s.pres.geom_origin();
            }
        }
        Vec2::ZERO
    }

    /// Inverse of `local_coords_for`: maps a client's surface-local coordinate
    /// (e.g. from `zwp_locked_pointer_v1::set_cursor_position_hint`) back to screen space.
    pub fn screen_pos_for_local(&self, key: WindowKey, local: Vec2) -> Option<Vec2> {
        let focal = focal_distance(self.viewport());
        if let Some(w) = self.windows.get(&key) {
            let size = w.display_size();
            let hw = (size.x * 0.5).max(0.5);
            let hh = (size.y * 0.5).max(0.5);
            let q = (local - w.pres.geom_origin()).clamp(Vec2::ZERO, size);
            let [px, py] = project_local(
                w.center(),
                size,
                w.tilt,
                (q.x - hw) / hw,
                (q.y - hh) / hh,
                focal,
            );
            return Some(Vec2::new(px, py));
        }
        if let Some(ls) = self.layers.get(&key) {
            return Some(ls.position + local.clamp(Vec2::ZERO, ls.pres.size));
        }
        if let Some(p) = self.popups.get(&key)
            && let Some((root, off)) = self.resolve_popup_root(key)
        {
            let c = Self::child_projected_center(root, off, p.pres.size, focal);
            return Some(
                (c - p.pres.size * 0.5)
                    + (local - p.pres.geom_origin()).clamp(Vec2::ZERO, p.pres.size),
            );
        }
        if let Some(s) = self.subsurfaces.get(&key) {
            if let Some((root, off)) = self.direct_window_subsurface(key) {
                let rsize = root.display_size();
                let hw = (rsize.x * 0.5).max(0.5);
                let hh = (rsize.y * 0.5).max(0.5);
                let q = off + (local - s.pres.geom_origin()).clamp(Vec2::ZERO, s.pres.size);
                let [px, py] = project_local(
                    root.center(),
                    rsize,
                    root.tilt,
                    (q.x - hw) / hw,
                    (q.y - hh) / hh,
                    focal,
                );
                return Some(Vec2::new(px, py));
            }
            if let Some((root, off)) = self.resolve_subsurface_root(key) {
                let c = Self::child_projected_center(root, off, s.pres.size, focal);
                return Some(
                    (c - s.pres.size * 0.5)
                        + (local - s.pres.geom_origin()).clamp(Vec2::ZERO, s.pres.size),
                );
            }
        }
        None
    }

    /// Clamps a screen-space cursor position to stay inside `key` (for `zwp_confined_pointer_v1`).
    pub fn clamp_to_surface(&self, key: WindowKey, cursor: Vec2) -> Vec2 {
        let focal = focal_distance(self.viewport());
        let root_key = self.root_window_for(key).unwrap_or(key);
        if let Some(w) = self.windows.get(&root_key) {
            let size = w.display_size();
            let hw = (size.x * 0.5).max(0.5);
            let hh = (size.y * 0.5).max(0.5);
            if unproject_hit(w.center(), size, w.tilt, cursor, focal).is_some() {
                return cursor;
            }
            let local = (cursor - w.display_pos()).clamp(Vec2::ZERO, size);
            let [px, py] = project_local(
                w.center(),
                size,
                w.tilt,
                (local.x - hw) / hw,
                (local.y - hh) / hh,
                focal,
            );
            return Vec2::new(px, py);
        }
        if let Some(ls) = self.layers.get(&key) {
            return cursor.clamp(ls.position, ls.position + ls.pres.size);
        }
        cursor
    }

    pub fn apply_window_rules(&mut self, cfg: &NoirConfig) {
        let vp = self.viewport();
        let mut dmg = Vec::new();
        for w in self.windows.values_mut() {
            if let Some(rule) = cfg.matching_rule(&w.app_id, &w.title) {
                dmg.push(w.cached_bounds);
                w.layer_override = rule.layer;
                w.forced_region = rule.region;
                w.input_passthrough = rule.input_passthrough;
                if let Some([rx, ry, rw, rh]) = rule.region {
                    w.position = Vec2::new(rx as f32, ry as f32);
                    w.pres.size = Vec2::new(rw.max(1) as f32, rh.max(1) as f32);
                    w.needs_initial_center = false;
                    w.resize_preview = None;
                    w.resize_finishing = None;
                }
                w.cached_bounds = w.bounds(vp);
                dmg.push(w.cached_bounds);
            }
        }
        for d in dmg {
            self.damage(d);
        }
    }

    pub fn cycle_focused_layer(&mut self) -> Option<LayerOverride> {
        let key = self.focused?;
        let w = self.windows.get_mut(&key)?;
        let next = w.layer_override.next();
        w.layer_override = next;
        let bounds = w.cached_bounds;
        self.damage(bounds);
        Some(next)
    }

    pub fn recompute_layers(&mut self) {
        let vp = self.viewport();
        let (mut left, mut right, mut top, mut bottom) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let (sw, sh) = (self.screen_size.x, self.screen_size.y);
        let mut dmg = Vec::new();
        for &key in &self.layer_order {
            let Some(ls) = self.layers.get_mut(&key) else {
                continue;
            };
            let old = ls.cached_bounds;
            let (at, ab, al, ar) = (
                (ls.anchor & 1) != 0,
                (ls.anchor & 2) != 0,
                (ls.anchor & 4) != 0,
                (ls.anchor & 8) != 0,
            );
            let (avail_w, avail_h) = ((sw - left - right).max(1.0), (sh - top - bottom).max(1.0));
            let w = if ls.desired_size[0] > 0 {
                ls.desired_size[0] as f32
            } else if al && ar {
                avail_w - (ls.margin[1] + ls.margin[3]) as f32
            } else {
                ls.pres.size.x.max(1.0)
            };
            let h = if ls.desired_size[1] > 0 {
                ls.desired_size[1] as f32
            } else if at && ab {
                avail_h - (ls.margin[0] + ls.margin[2]) as f32
            } else {
                ls.pres.size.y.max(1.0)
            };
            let x = if al && !ar {
                left + ls.margin[3] as f32
            } else if ar && !al {
                sw - right - w - ls.margin[1] as f32
            } else {
                left + (avail_w - w) * 0.5
            };
            let y = if at && !ab {
                top + ls.margin[0] as f32
            } else if ab && !at {
                sh - bottom - h - ls.margin[2] as f32
            } else {
                top + (avail_h - h) * 0.5
            };
            ls.position = Vec2::new(x, y);
            let (nw, nh) = (w.round().max(1.0) as u32, h.round().max(1.0) as u32);
            if ls.last_configured_size != Some([nw, nh]) {
                ls.last_configured_size = Some([nw, nh]);
                self.pending_layer_configures.push((key, nw, nh));
            }
            if ls.exclusive_zone > 0 {
                let z = ls.exclusive_zone as f32;
                if at && !ab {
                    top += z + ls.margin[0] as f32;
                } else if ab && !at {
                    bottom += z + ls.margin[2] as f32;
                } else if al && !ar {
                    left += z + ls.margin[3] as f32;
                } else if ar && !al {
                    right += z + ls.margin[1] as f32;
                }
            }
            ls.cached_bounds = DamageRect::from_f32_bounds(
                ls.position.x,
                ls.position.y,
                ls.position.x + ls.pres.size.x,
                ls.position.y + ls.pres.size.y,
                2.0,
                vp,
            );
            if old != ls.cached_bounds {
                dmg.push(old);
                dmg.push(ls.cached_bounds);
            }
        }
        self.usable_rect = [
            left,
            top,
            (sw - left - right).max(1.0),
            (sh - top - bottom).max(1.0),
        ];
        for d in dmg {
            self.damage(d);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_window_commit(
        &mut self,
        key: WindowKey,
        w: u32,
        h: u32,
        buffer_scale: i32,
        geom: Option<[i32; 4]>,
        src: Option<[f32; 4]>,
        dst: Option<[i32; 2]>,
        input_region: Option<Vec<[i32; 4]>>,
        damage: Vec<[i32; 4]>,
        bid: Option<u32>,
        bgen: u64,
        active_drag: Option<(WindowKey, DragData)>,
    ) -> Option<(i32, i32, Option<(i32, i32)>)> {
        let lease = bid.map(|id| self.make_lease(key, id, bgen));
        let vp = self.viewport();
        let focal = focal_distance(vp);
        let stagger_idx = self
            .window_order
            .iter()
            .position(|&k| k == key)
            .unwrap_or(0);
        let usable = self.usable_rect;

        let win = self.windows.get_mut(&key)?;
        let old_b = win.cached_bounds;
        win.input_region = input_region;
        win.pres.apply(
            key.parts().0,
            w,
            h,
            buffer_scale,
            geom,
            src,
            dst,
            bid,
            bgen,
            lease,
        );
        if let Some([rx, ry, rw, rh]) = win.forced_region {
            win.position = Vec2::new(rx as f32, ry as f32);
            win.pres.size = Vec2::new(rw.max(1) as f32, rh.max(1) as f32);
            win.needs_initial_center = false;
            win.resize_preview = None;
            win.resize_finishing = None;
        } else if win.needs_initial_center
            && win.pres.buffer_key.is_some()
            && win.pres.size.x > 4.0
            && win.pres.size.y > 4.0
            && !win.fullscreen
            && active_drag.is_none()
        {
            // Center using the window's ACTUAL committed size (ignoring tiny 1x1 init dummy commits).
            let [ux, uy, uw, uh] = usable;
            let sz = win.pres.size;
            let stagger = (stagger_idx as f32 % 4.0) * 28.0;
            let max_x = (ux + uw - sz.x).max(ux);
            let max_y = (uy + uh - sz.y).max(uy);
            let centered = Vec2::new(
                (ux + (uw - sz.x) * 0.5 + stagger).clamp(ux, max_x),
                (uy + (uh - sz.y) * 0.5 + stagger).clamp(uy, max_y),
            );
            win.position = centered;
            win.prev_center = centered + sz * 0.5;
            win.prev_size = sz;
            win.motion_vel = Vec2::ZERO;
            win.size_vel = Vec2::ZERO;
            win.needs_initial_center = false;
        } else if let Some((
            dk,
            DragData::Resize {
                anchor, left, top, ..
            },
        )) = active_drag
            && dk == key
        {
            win.position = Vec2::new(
                if left {
                    anchor.x - win.pres.size.x
                } else {
                    anchor.x
                },
                if top {
                    anchor.y - win.pres.size.y
                } else {
                    anchor.y
                },
            );
        } else if let Some((at, anchor, left, top)) = win.resize_finishing {
            win.position = Vec2::new(
                if left {
                    anchor.x - win.pres.size.x
                } else {
                    anchor.x
                },
                if top {
                    anchor.y - win.pres.size.y
                } else {
                    anchor.y
                },
            );
            let caught_up = win
                .configured_size
                .is_none_or(|cs| (cs - win.pres.size).abs().max_element() <= 1.5);
            if caught_up || at.elapsed() >= Duration::from_millis(180) {
                win.resize_finishing = None;
                win.resize_preview = None;
            }
        }
        win.resize_in_flight = false;
        let mut follow_up = None;
        if let Some((tw, th)) = win.pending_resize
            && (tw as f32 != win.pres.size.x || th as f32 != win.pres.size.y)
            && matches!(active_drag, Some((dk, DragData::Resize { .. })) if dk == key)
        {
            let ts = Vec2::new(tw as f32, th as f32);
            if win.configured_size != Some(ts) {
                win.configured_size = Some(ts);
                win.resize_in_flight = true;
                win.last_resize = Instant::now();
                follow_up = Some((tw, th));
            }
        }
        let new_b = win.bounds(vp);
        win.cached_bounds = new_b;
        let (win_pos, pos, size, tilt, ws, has_preview, origin) = (
            win.position,
            win.display_pos(),
            win.display_size(),
            win.tilt,
            win.workspace,
            win.resize_preview.is_some(),
            win.pres.geom_origin(),
        );
        if ws == self.active_workspace {
            if old_b != new_b || damage.is_empty() || has_preview {
                self.damage(old_b);
                self.damage(new_b);
            } else {
                let center = pos + size * 0.5;
                let sw = size.x.max(1.0);
                let sh = size.y.max(1.0);
                for [dx, dy, dw, dh] in damage {
                    let lx0 = (dx as f32 - origin.x).clamp(0.0, sw);
                    let ly0 = (dy as f32 - origin.y).clamp(0.0, sh);
                    let lx1 = (dx as f32 - origin.x + dw as f32).clamp(0.0, sw);
                    let ly1 = (dy as f32 - origin.y + dh as f32).clamp(0.0, sh);
                    if lx1 <= lx0 || ly1 <= ly0 {
                        continue;
                    }
                    let (u0, v0) = ((lx0 / sw) * 2.0 - 1.0, (ly0 / sh) * 2.0 - 1.0);
                    let (u1, v1) = ((lx1 / sw) * 2.0 - 1.0, (ly1 / sh) * 2.0 - 1.0);
                    let [x0, y0] = project_local(center, size, tilt, u0, v0, focal);
                    let [x1, y1] = project_local(center, size, tilt, u1, v1, focal);
                    self.damage(DamageRect::from_f32_bounds(
                        x0.min(x1),
                        y0.min(y1),
                        x0.max(x1),
                        y0.max(y1),
                        2.0,
                        vp,
                    ));
                }
            }
        }
        Some((win_pos.x as i32, win_pos.y as i32, follow_up))
    }

    pub fn apply_layer_commit(&mut self, c: LayerSurfaceCommit) {
        let lease = c
            .buffer_id
            .map(|id| self.make_lease(c.key, id, c.buffer_gen));
        let vp = self.viewport();
        let mut need_layout = false;
        let is_new = !self.layers.contains_key(&c.key);
        if is_new {
            self.layer_order.push(c.key);
            need_layout = true;
        }
        let prev_kb = self.layers.get(&c.key).map(|l| l.keyboard_interactivity);
        let prev_has_buf = self
            .layers
            .get(&c.key)
            .is_some_and(|l| l.pres.buffer_key.is_some());
        let active_ws = self.active_workspace;
        let overlay_ws = is_game_overlay_layer(&c.namespace).then_some(active_ws);
        let ls = self.layers.entry(c.key).or_insert_with(|| LayerSurface {
            key: c.key,
            layer: c.layer,
            anchor: c.anchor,
            desired_size: c.desired_size,
            exclusive_zone: c.exclusive_zone,
            margin: c.margin,
            keyboard_interactivity: c.keyboard_interactivity,
            namespace: c.namespace.clone(),
            overlay_workspace: overlay_ws,
            last_configured_size: None,
            input_region: c.input_region.clone(),
            position: Vec2::ZERO,
            pres: SurfacePresentation::new(Vec2::new(
                c.desired_size[0].max(1) as f32,
                c.desired_size[1].max(1) as f32,
            )),
            cached_bounds: DamageRect::EMPTY,
        });
        if ls.layer != c.layer
            || ls.anchor != c.anchor
            || ls.desired_size != c.desired_size
            || ls.exclusive_zone != c.exclusive_zone
            || ls.margin != c.margin
        {
            need_layout = true;
        }
        ls.layer = c.layer;
        ls.anchor = c.anchor;
        ls.desired_size = c.desired_size;
        ls.exclusive_zone = c.exclusive_zone;
        ls.margin = c.margin;
        ls.keyboard_interactivity = c.keyboard_interactivity;
        ls.input_region = c.input_region;
        let old_b = ls.cached_bounds;
        if c.buffer_id.is_some() || c.width > 0 {
            ls.pres.apply(
                c.key.parts().0,
                c.width,
                c.height,
                c.buffer_scale,
                None,
                c.viewport_source,
                c.viewport_destination,
                c.buffer_id,
                c.buffer_gen,
                lease,
            );
            need_layout = true;
        }
        let new_b = DamageRect::from_f32_bounds(
            ls.position.x,
            ls.position.y,
            ls.position.x + ls.pres.size.x,
            ls.position.y + ls.pres.size.y,
            2.0,
            vp,
        );
        ls.cached_bounds = new_b;
        let lpos = ls.position;
        let has_buf = ls.pres.buffer_key.is_some();
        let kb = ls.keyboard_interactivity;
        if need_layout || (!prev_has_buf && has_buf) {
            self.recompute_layers();
            self.damage_all();
        } else if old_b != new_b || c.damage.is_empty() {
            self.damage(old_b);
            self.damage(new_b);
        } else {
            for [dx, dy, dw, dh] in c.damage {
                self.damage(DamageRect::from_f32_bounds(
                    lpos.x + dx as f32,
                    lpos.y + dy as f32,
                    lpos.x + (dx + dw) as f32,
                    lpos.y + (dy + dh) as f32,
                    2.0,
                    vp,
                ));
            }
        }
        if has_buf && kb == LAYER_KB_EXCLUSIVE {
            self.focused_layer = Some(c.key);
            self.pending_focus = Some(Some(c.key));
        } else if prev_kb != Some(kb) && self.focused_layer == Some(c.key) && kb == 0 {
            self.focused_layer = self.exclusive_layer();
            self.pending_focus = Some(self.effective_keyboard_focus());
        } else if is_new && has_buf && kb == LAYER_KB_ON_DEMAND && !self.has_exclusive_layer() {
            self.focused_layer = Some(c.key);
            self.pending_focus = Some(Some(c.key));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_popup_commit(
        &mut self,
        key: WindowKey,
        w: u32,
        h: u32,
        buffer_scale: i32,
        geom: Option<[i32; 4]>,
        src: Option<[f32; 4]>,
        dst: Option<[i32; 2]>,
        bid: Option<u32>,
        bgen: u64,
    ) {
        let vp = self.viewport();
        let focal = focal_distance(vp);
        let old_b = self.resolve_popup_root(key).and_then(|(root, off)| {
            let p = self.popups.get(&key)?;
            let c = Self::child_projected_center(root, off, p.pres.size, focal);
            Some(projected_bounds(
                c,
                p.pres.size,
                root.tilt,
                root.blur_trail(),
                vp,
            ))
        });
        let lease = bid.map(|id| self.make_lease(key, id, bgen));
        if let Some(p) = self.popups.get_mut(&key) {
            p.pres.apply(
                key.parts().0,
                w,
                h,
                buffer_scale,
                geom,
                src,
                dst,
                bid,
                bgen,
                lease,
            );
        }
        let new_b = self.resolve_popup_root(key).and_then(|(root, off)| {
            let p = self.popups.get(&key)?;
            let c = Self::child_projected_center(root, off, p.pres.size, focal);
            Some(projected_bounds(
                c,
                p.pres.size,
                root.tilt,
                root.blur_trail(),
                vp,
            ))
        });
        if let Some(b) = old_b {
            self.damage(b);
        }
        if let Some(b) = new_b {
            self.damage(b);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_subsurface_commit(
        &mut self,
        key: WindowKey,
        parent: WindowKey,
        pos: [i32; 2],
        w: u32,
        h: u32,
        buffer_scale: i32,
        src: Option<[f32; 4]>,
        dst: Option<[i32; 2]>,
        input_region: Option<Vec<[i32; 4]>>,
        bid: Option<u32>,
        bgen: u64,
    ) {
        let vp = self.viewport();
        let focal = focal_distance(vp);
        let old_b = self
            .direct_window_subsurface(key)
            .map(|(root, _)| root.cached_bounds)
            .or_else(|| {
                self.resolve_subsurface_root(key).and_then(|(root, off)| {
                    let s = self.subsurfaces.get(&key)?;
                    let c = Self::child_projected_center(root, off, s.pres.size, focal);
                    Some(projected_bounds(
                        c,
                        s.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ))
                })
            });
        let lease = bid.map(|id| self.make_lease(key, id, bgen));
        if !self.subsurface_order.contains(&key) {
            self.subsurface_order.push(key);
        }
        let s = self.subsurfaces.entry(key).or_insert_with(|| Subsurface {
            parent,
            position: pos,
            input_region: None,
            pres: SurfacePresentation::new(Vec2::new(w.max(1) as f32, h.max(1) as f32)),
        });
        s.parent = parent;
        s.position = pos;
        s.input_region = input_region;
        s.pres.apply(
            key.parts().0,
            w,
            h,
            buffer_scale,
            None,
            src,
            dst,
            bid,
            bgen,
            lease,
        );
        let new_b = self
            .direct_window_subsurface(key)
            .map(|(root, _)| root.cached_bounds)
            .or_else(|| {
                self.resolve_subsurface_root(key).and_then(|(root, off)| {
                    let s = self.subsurfaces.get(&key)?;
                    let c = Self::child_projected_center(root, off, s.pres.size, focal);
                    Some(projected_bounds(
                        c,
                        s.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ))
                })
            });
        if let Some(b) = old_b {
            self.damage(b);
        }
        if let Some(b) = new_b {
            self.damage(b);
        }
    }

    pub fn step_physics(
        &mut self,
        cursor: Vec2,
        dt: f32,
        motion: &MotionConfig,
        active_drag: Option<(WindowKey, DragData)>,
    ) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        let vp = self.viewport();
        let stiffness = motion.spring_stiffness.max(20.0);
        let damping = 2.0 * stiffness.sqrt();
        let (focused, ws) = (self.focused, self.active_workspace);
        let (mut animating, mut dmg) = (false, Vec::new());
        let dragging_key = active_drag.map(|(k, _)| k);
        for (&key, w) in &mut self.windows {
            if w.workspace != ws {
                continue;
            }
            if let Some((at, anchor, left, top)) = w.resize_finishing {
                if at.elapsed() >= Duration::from_millis(180) {
                    w.resize_finishing = None;
                    w.resize_preview = None;
                    w.position = Vec2::new(
                        if left {
                            anchor.x - w.pres.size.x
                        } else {
                            anchor.x
                        },
                        if top {
                            anchor.y - w.pres.size.y
                        } else {
                            anchor.y
                        },
                    );
                    let old = w.cached_bounds;
                    let nb = w.bounds(vp);
                    w.cached_bounds = nb;
                    dmg.push(old);
                    dmg.push(nb);
                } else {
                    animating = true;
                }
            }
            let center = w.center();
            let dsize = w.display_size();
            let raw_vel = center - w.prev_center;
            let raw_size_vel = dsize - w.prev_size;
            let prev_vel = w.motion_vel;
            let prev_svel = w.size_vel;
            w.motion_vel = prev_vel * 0.45 + raw_vel * 0.55;
            w.size_vel = prev_svel * 0.45 + raw_size_vel * 0.55;
            if w.motion_vel.length() < 0.45 && raw_vel.length() < 0.45 {
                w.motion_vel = Vec2::ZERO;
            } else {
                animating = true;
            }
            if w.size_vel.length() < 0.45 && raw_size_vel.length() < 0.45 {
                w.size_vel = Vec2::ZERO;
            } else {
                animating = true;
            }
            w.prev_center = center;
            w.prev_size = dsize;

            let target = if !motion.tilt_enabled || w.fullscreen || w.forced_region.is_some() {
                w.held_tilt = [0.0, 0.0];
                [0.0, 0.0]
            } else if focused == Some(key) {
                let dx = (cursor.x - center.x) / (dsize.x * 0.5).max(1.0);
                let dy = (cursor.y - center.y) / (dsize.y * 0.5).max(1.0);
                let t = [
                    (-dy.clamp(-1.0, 1.0) * motion.max_pitch),
                    (dx.clamp(-1.0, 1.0) * motion.max_yaw),
                ];
                w.held_tilt = t;
                t
            } else if motion.unfocused_tilt_scale > 0.001 {
                let scale = motion.unfocused_tilt_scale;
                let dx = (cursor.x - center.x) / (dsize.x * 0.5).max(1.0);
                let dy = (cursor.y - center.y) / (dsize.y * 0.5).max(1.0);
                let t = [
                    (-dy.clamp(-1.0, 1.0) * motion.max_pitch * scale),
                    (dx.clamp(-1.0, 1.0) * motion.max_yaw * scale),
                ];
                w.held_tilt = t;
                t
            } else {
                // Keep the window's tilt from right before it was unfocused.
                [
                    w.held_tilt[0].clamp(-motion.max_pitch, motion.max_pitch),
                    w.held_tilt[1].clamp(-motion.max_yaw, motion.max_yaw),
                ]
            };
            let prev = w.tilt;
            for axis in 0..2 {
                let disp = w.tilt[axis] - target[axis];
                let accel = -stiffness * disp - damping * w.tilt_vel[axis];
                w.tilt_vel[axis] += accel * dt;
                w.tilt[axis] += w.tilt_vel[axis] * dt;
                if (w.tilt[axis] - target[axis]).abs() < 0.0003 && w.tilt_vel[axis].abs() < 0.001 {
                    w.tilt[axis] = target[axis];
                    w.tilt_vel[axis] = 0.0;
                } else {
                    animating = true;
                }
            }
            if (w.tilt[0] - prev[0]).abs() > 0.0001
                || (w.tilt[1] - prev[1]).abs() > 0.0001
                || (w.motion_vel - prev_vel).length() > 0.25
                || (w.size_vel - prev_svel).length() > 0.25
                || w.motion_vel.length() >= 0.45
                || w.size_vel.length() >= 0.45
                || dragging_key == Some(key)
            {
                let old = w.cached_bounds;
                let nb = w.bounds(vp);
                w.cached_bounds = nb;
                dmg.push(old);
                dmg.push(nb);
            }
        }
        for d in dmg {
            self.damage(d);
        }
        animating
    }

    pub fn raise_window(&mut self, key: WindowKey) {
        if let Some(w) = self.windows.get(&key) {
            debug!(?key, title = %w.title, "Raised window");
            self.damage(w.cached_bounds);
        }
        self.window_order.retain(|&k| k != key);
        self.window_order.push(key);
        let children: Vec<WindowKey> = self
            .window_order
            .iter()
            .copied()
            .filter(|k| self.windows.get(k).is_some_and(|w| w.parent == Some(key)))
            .collect();
        for ch in children {
            self.window_order.retain(|&k| k != ch);
            self.window_order.push(ch);
        }
    }

    pub fn switch_workspace(&mut self, ws: u8) -> Option<WindowKey> {
        self.active_workspace = ws;
        if let Some(fl) = self.focused_layer
            && self.layers.get(&fl).is_none_or(|ls| !ls.visible_on(ws))
        {
            self.focused_layer = None;
        }
        self.focused = self
            .window_order
            .iter()
            .rev()
            .copied()
            .find(|k| self.windows.get(k).is_some_and(|w| w.workspace == ws));
        self.damage_all();
        self.effective_keyboard_focus()
    }

    pub fn topmost_hit(&self, cursor: Vec2) -> Option<(WindowKey, Vec2)> {
        let focal = focal_distance(self.viewport());
        for level in [LayerLevel::Overlay, LayerLevel::Top] {
            if let Some(h) = self.hit_layer_level(level, cursor) {
                return Some(h);
            }
        }
        for ov in [LayerOverride::Overlay, LayerOverride::Top] {
            if let Some(h) = self.hit_windows_with_override(ov, cursor, focal) {
                return Some(h);
            }
        }
        for &pk in self.popup_order.iter().rev() {
            if let Some(p) = self.popups.get(&pk)
                && let Some((root, off)) = self.resolve_popup_root(pk)
                && root.workspace == self.active_workspace
            {
                let c = Self::child_projected_center(root, off, p.pres.size, focal);
                if let Some(l) = unproject_hit(c, p.pres.size, root.tilt, cursor, focal) {
                    return Some((pk, l + p.pres.geom_origin()));
                }
            }
        }
        for &sk in self.subsurface_order.iter().rev() {
            if let Some(s) = self.subsurfaces.get(&sk)
                && s.pres.buffer_key.is_some()
            {
                if let Some((root, off)) = self.direct_window_subsurface(sk)
                    && root.workspace == self.active_workspace
                    && let Some(l) =
                        unproject_hit(root.center(), root.display_size(), root.tilt, cursor, focal)
                {
                    let sub_local = l - off;
                    if sub_local.x >= 0.0
                        && sub_local.x <= s.pres.size.x
                        && sub_local.y >= 0.0
                        && sub_local.y <= s.pres.size.y
                    {
                        if let Some(ref regs) = s.input_region {
                            let (px, py) = (sub_local.x as i32, sub_local.y as i32);
                            if !regs
                                .iter()
                                .any(|&[x, y, w, h]| px >= x && px < x + w && py >= y && py < y + h)
                            {
                                continue;
                            }
                        }
                        return Some((sk, sub_local + s.pres.geom_origin()));
                    }
                } else if let Some((root, off)) = self.resolve_subsurface_root(sk)
                    && self.direct_window_subsurface(sk).is_none()
                    && root.workspace == self.active_workspace
                {
                    let c = Self::child_projected_center(root, off, s.pres.size, focal);
                    if let Some(l) = unproject_hit(c, s.pres.size, root.tilt, cursor, focal) {
                        if let Some(ref regs) = s.input_region {
                            let (px, py) = (l.x as i32, l.y as i32);
                            if !regs
                                .iter()
                                .any(|&[x, y, w, h]| px >= x && px < x + w && py >= y && py < y + h)
                            {
                                continue;
                            }
                        }
                        return Some((sk, l + s.pres.geom_origin()));
                    }
                }
            }
        }
        if let Some(h) = self.hit_windows_with_override(LayerOverride::Normal, cursor, focal) {
            return Some(h);
        }
        for ov in [LayerOverride::Bottom, LayerOverride::Background] {
            if let Some(h) = self.hit_windows_with_override(ov, cursor, focal) {
                return Some(h);
            }
        }
        for level in [LayerLevel::Bottom, LayerLevel::Background] {
            if let Some(h) = self.hit_layer_level(level, cursor) {
                return Some(h);
            }
        }
        None
    }

    fn hit_layer_level(&self, level: LayerLevel, cursor: Vec2) -> Option<(WindowKey, Vec2)> {
        for &lk in self.layer_order.iter().rev() {
            let ls = self.layers.get(&lk)?;
            if ls.layer != level
                || !ls.visible_on(self.active_workspace)
                || ls.pres.buffer_key.is_none()
            {
                continue;
            }
            let local = cursor - ls.position;
            if local.x >= 0.0
                && local.x <= ls.pres.size.x
                && local.y >= 0.0
                && local.y <= ls.pres.size.y
            {
                if let Some(ref regs) = ls.input_region {
                    let (px, py) = (local.x as i32, local.y as i32);
                    if !regs
                        .iter()
                        .any(|&[x, y, w, h]| px >= x && px < x + w && py >= y && py < y + h)
                    {
                        continue;
                    }
                }
                return Some((lk, local));
            }
        }
        None
    }

    fn hit_windows_with_override(
        &self,
        ov: LayerOverride,
        cursor: Vec2,
        focal: f32,
    ) -> Option<(WindowKey, Vec2)> {
        for &wk in self.window_order.iter().rev() {
            let w = self.windows.get(&wk)?;
            if w.workspace != self.active_workspace || w.layer_override != ov || w.input_passthrough
            {
                continue;
            }
            if let Some(l) = unproject_hit(w.center(), w.display_size(), w.tilt, cursor, focal) {
                let surf_pt = l + w.pres.geom_origin();
                if let Some(ref regs) = w.input_region {
                    let (px, py) = (surf_pt.x as i32, surf_pt.y as i32);
                    if !regs
                        .iter()
                        .any(|&[x, y, rw, rh]| px >= x && px < x + rw && py >= y && py < y + rh)
                    {
                        continue;
                    }
                }
                return Some((wk, surf_pt));
            }
        }
        None
    }

    pub fn draw_items(&self, motion: &MotionConfig, theme: ThemeMode) -> Vec<DrawItem> {
        let vp = self.viewport();
        let focal = focal_distance(vp);
        let mut out = Vec::new();
        let dark = theme == ThemeMode::Dark;
        let active_border = if dark {
            Vec4::new(1.0, 0.0, 0.0, 1.0)
        } else {
            Vec4::new(0.08, 0.09, 0.12, 0.92)
        };
        let inactive_border = if dark {
            Vec4::new(0.25, 0.27, 0.33, 0.60)
        } else {
            Vec4::new(0.75, 0.77, 0.84, 0.72)
        };

        let push_layer = |level: LayerLevel, dst: &mut Vec<DrawItem>| {
            for &lk in &self.layer_order {
                if let Some(ls) = self.layers.get(&lk)
                    && ls.layer == level
                    && ls.visible_on(self.active_workspace)
                    && ls.pres.buffer_key.is_some()
                {
                    dst.push(DrawItem {
                        center: ls.position + ls.pres.size * 0.5,
                        size: ls.pres.size,
                        tilt: [0.0, 0.0],
                        tex_rect: ls.pres.tex_rect(),
                        content_info: Vec4::new(
                            0.0,
                            0.0,
                            ls.pres.size.x.max(1.0),
                            ls.pres.size.y.max(1.0),
                        ),
                        motion_vel: Vec2::ZERO,
                        size_vel: Vec2::ZERO,
                        corner_radius: 0.0,
                        border_thickness: 0.0,
                        border_color: Vec4::ZERO,
                        mode: 1,
                        focused: self.focused_layer == Some(lk),
                        screen_bounds: ls.cached_bounds,
                        buffer_key: ls.pres.buffer_key,
                        lease: ls.pres.lease.clone(),
                    });
                }
            }
        };
        let push_windows = |ov: LayerOverride, dst: &mut Vec<DrawItem>| {
            for &wk in &self.window_order {
                if let Some(w) = self.windows.get(&wk)
                    && w.workspace == self.active_workspace
                    && w.layer_override == ov
                {
                    let is_f = self.focused == Some(wk);
                    let corner_radius = if w.fullscreen {
                        0.0
                    } else {
                        motion.corner_radius
                    };
                    let border_thickness = if w.fullscreen {
                        0.0
                    } else {
                        motion.border_thickness
                    };
                    let border_color = if is_f { active_border } else { inactive_border };

                    // Collect direct child subsurfaces (e.g. Tao/Compose, mpv, Electron swapchains).
                    let child_subs: Vec<(&Subsurface, Vec2)> = self
                        .subsurface_order
                        .iter()
                        .filter_map(|&sk| {
                            let s = self.subsurfaces.get(&sk)?;
                            s.pres.buffer_key?;
                            let (root, off) = self.direct_window_subsurface(sk)?;
                            (root.key == wk).then_some((s, off))
                        })
                        .collect();

                    let has_subs = !child_subs.is_empty();
                    dst.push(DrawItem {
                        center: w.center(),
                        size: w.display_size(),
                        tilt: w.tilt,
                        tex_rect: w.pres.tex_rect(),
                        content_info: w.content_info(),
                        motion_vel: w.motion_vel,
                        size_vel: w.size_vel,
                        corner_radius,
                        border_thickness: if has_subs { 0.0 } else { border_thickness },
                        border_color,
                        mode: 0,
                        focused: is_f,
                        screen_bounds: w.cached_bounds,
                        buffer_key: w.pres.buffer_key,
                        lease: w.pres.lease.clone(),
                    });

                    if has_subs {
                        for (s, off) in child_subs {
                            dst.push(DrawItem {
                                center: w.center(),
                                size: w.display_size(),
                                tilt: w.tilt,
                                tex_rect: s.pres.tex_rect(),
                                content_info: Vec4::new(
                                    off.x,
                                    off.y,
                                    s.pres.size.x.max(1.0),
                                    s.pres.size.y.max(1.0),
                                ),
                                motion_vel: w.motion_vel,
                                size_vel: w.size_vel,
                                corner_radius,
                                border_thickness: 0.0,
                                border_color: Vec4::ZERO,
                                mode: 2,
                                focused: is_f,
                                screen_bounds: w.cached_bounds,
                                buffer_key: s.pres.buffer_key,
                                lease: s.pres.lease.clone(),
                            });
                        }
                        if border_thickness > 0.0 {
                            dst.push(DrawItem {
                                center: w.center(),
                                size: w.display_size(),
                                tilt: w.tilt,
                                tex_rect: Vec4::ZERO,
                                content_info: Vec4::new(
                                    0.0,
                                    0.0,
                                    w.display_size().x.max(1.0),
                                    w.display_size().y.max(1.0),
                                ),
                                motion_vel: w.motion_vel,
                                size_vel: w.size_vel,
                                corner_radius,
                                border_thickness,
                                border_color,
                                mode: 3,
                                focused: is_f,
                                screen_bounds: w.cached_bounds,
                                buffer_key: None,
                                lease: None,
                            });
                        }
                    }
                }
            }
        };

        push_layer(LayerLevel::Background, &mut out);
        push_windows(LayerOverride::Background, &mut out);
        push_layer(LayerLevel::Bottom, &mut out);
        push_windows(LayerOverride::Bottom, &mut out);
        push_windows(LayerOverride::Normal, &mut out);
        for &pk in &self.popup_order {
            if let Some(p) = self.popups.get(&pk)
                && let Some((root, off)) = self.resolve_popup_root(pk)
                && root.workspace == self.active_workspace
            {
                let c = Self::child_projected_center(root, off, p.pres.size, focal);
                out.push(DrawItem {
                    center: c,
                    size: p.pres.size,
                    tilt: root.tilt,
                    tex_rect: p.pres.tex_rect(),
                    content_info: Vec4::new(
                        0.0,
                        0.0,
                        p.pres.size.x.max(1.0),
                        p.pres.size.y.max(1.0),
                    ),
                    motion_vel: root.motion_vel,
                    size_vel: Vec2::ZERO,
                    corner_radius: if p.grabbed { 14.0 } else { 8.0 },
                    border_thickness: if p.grabbed { 1.5 } else { 0.0 },
                    border_color: if p.grabbed { active_border } else { Vec4::ZERO },
                    mode: 1,
                    focused: p.grabbed,
                    screen_bounds: projected_bounds(
                        c,
                        p.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ),
                    buffer_key: p.pres.buffer_key,
                    lease: p.pres.lease.clone(),
                });
            }
        }
        // Popup-attached subsurfaces render above popups.
        for &sk in &self.subsurface_order {
            if let Some(s) = self.subsurfaces.get(&sk)
                && s.pres.buffer_key.is_some()
                && self.direct_window_subsurface(sk).is_none()
                && let Some((root, off)) = self.resolve_subsurface_root(sk)
                && root.workspace == self.active_workspace
            {
                let c = Self::child_projected_center(root, off, s.pres.size, focal);
                out.push(DrawItem {
                    center: c,
                    size: s.pres.size,
                    tilt: root.tilt,
                    tex_rect: s.pres.tex_rect(),
                    content_info: Vec4::new(
                        0.0,
                        0.0,
                        s.pres.size.x.max(1.0),
                        s.pres.size.y.max(1.0),
                    ),
                    motion_vel: root.motion_vel,
                    size_vel: Vec2::ZERO,
                    corner_radius: 0.0,
                    border_thickness: 0.0,
                    border_color: Vec4::ZERO,
                    mode: 1,
                    focused: false,
                    screen_bounds: projected_bounds(
                        c,
                        s.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ),
                    buffer_key: s.pres.buffer_key,
                    lease: s.pres.lease.clone(),
                });
            }
        }
        push_windows(LayerOverride::Top, &mut out);
        push_layer(LayerLevel::Top, &mut out);
        push_windows(LayerOverride::Overlay, &mut out);
        push_layer(LayerLevel::Overlay, &mut out);
        out
    }
}

impl WaylandHost for SceneState {
    fn on_wayland_event(&mut self, ev: CompositorWaylandEvent) {
        match ev {
            CompositorWaylandEvent::WindowMapped { key, title, app_id } => {
                let size = Vec2::new(1120.0, 720.0);
                let pos = self.centered_pos_in_usable(size, self.window_order.len());
                let vp = self.viewport();
                info!(?key, %title, %app_id, "Mapped window");
                let mut w = Window {
                    key,
                    title,
                    app_id,
                    parent: None,
                    workspace: self.active_workspace,
                    position: pos,
                    needs_initial_center: true,
                    saved_rect: None,
                    fullscreen: false,
                    layer_override: LayerOverride::Normal,
                    forced_region: None,
                    input_passthrough: false,
                    input_region: None,
                    pres: SurfacePresentation::new(size),
                    configured_size: None,
                    resize_in_flight: false,
                    pending_resize: None,
                    last_resize: Instant::now(),
                    resize_preview: None,
                    resize_finishing: None,
                    tilt: [0.0, 0.0],
                    held_tilt: [0.0, 0.0],
                    tilt_vel: [0.0, 0.0],
                    prev_center: pos + size * 0.5,
                    prev_size: size,
                    motion_vel: Vec2::ZERO,
                    size_vel: Vec2::ZERO,
                    cached_bounds: DamageRect::EMPTY,
                };
                w.cached_bounds = w.bounds(vp);
                let b = w.cached_bounds;
                self.windows.insert(key, w);
                self.window_order.push(key);
                self.focused = Some(key);
                if !self.has_exclusive_layer() {
                    self.focused_layer = None;
                    self.pending_focus = Some(Some(key));
                }
                self.pos_updates.push((key, pos.x as i32, pos.y as i32));
                self.damage(b);
            }
            CompositorWaylandEvent::WindowParentChanged { key, parent } => {
                let pinfo = parent
                    .and_then(|pk| self.windows.get(&pk))
                    .map(|pw| (pw.workspace, pw.position, pw.pres.size));
                if let Some(w) = self.windows.get_mut(&key) {
                    w.parent = parent;
                    if let Some((ws, pp, ps)) = pinfo {
                        w.workspace = ws;
                        w.position = pp + (ps - w.pres.size) * 0.5;
                        w.prev_center = w.position + w.pres.size * 0.5;
                        w.prev_size = w.pres.size;
                        w.needs_initial_center = false;
                        self.pos_updates
                            .push((key, w.position.x as i32, w.position.y as i32));
                    }
                }
                self.damage_all();
            }
            CompositorWaylandEvent::WindowUnmapped(key) => {
                if let Some(w) = self.windows.remove(&key) {
                    self.damage(w.cached_bounds);
                }
                self.window_order.retain(|&k| k != key);
                self.popup_order.retain(|pk| {
                    let rm = self.popups.get(pk).is_some_and(|p| p.parent == key);
                    if rm {
                        self.popups.remove(pk);
                    }
                    !rm
                });
                self.subsurfaces.retain(|_, s| s.parent != key);
                self.subsurface_order
                    .retain(|k| self.subsurfaces.contains_key(k));
                if self.focused == Some(key) {
                    self.focused = self.window_order.iter().rev().copied().find(|k| {
                        self.windows
                            .get(k)
                            .is_some_and(|w| w.workspace == self.active_workspace)
                    });
                    if !self.has_exclusive_layer() && self.focused_layer.is_none() {
                        self.pending_focus = Some(self.focused);
                    }
                }
            }
            CompositorWaylandEvent::LayerUnmapped(key) => {
                if let Some(ls) = self.layers.remove(&key) {
                    self.damage(ls.cached_bounds);
                }
                self.layer_order.retain(|&k| k != key);
                if self.focused_layer == Some(key) {
                    self.focused_layer = self.exclusive_layer();
                    self.pending_focus = Some(self.effective_keyboard_focus());
                }
                self.recompute_layers();
                self.damage_all();
            }
            CompositorWaylandEvent::PopupMapped {
                key,
                parent,
                rectangle,
                grabbed,
            } => {
                self.popups.insert(
                    key,
                    Popup {
                        parent,
                        rel_rect: rectangle,
                        grabbed,
                        pres: SurfacePresentation::new(Vec2::new(
                            rectangle[2].max(1) as f32,
                            rectangle[3].max(1) as f32,
                        )),
                    },
                );
                if !self.popup_order.contains(&key) {
                    self.popup_order.push(key);
                }
                if grabbed {
                    self.pending_focus = Some(Some(key));
                }
                let vp = self.viewport();
                let focal = focal_distance(vp);
                if let Some((root, off)) = self.resolve_popup_root(key)
                    && let Some(p) = self.popups.get(&key)
                {
                    let c = Self::child_projected_center(root, off, p.pres.size, focal);
                    self.damage(projected_bounds(
                        c,
                        p.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ));
                } else {
                    self.damage_all();
                }
            }
            CompositorWaylandEvent::PopupUnmapped(key) => {
                let vp = self.viewport();
                let focal = focal_distance(vp);
                let old_b = self.resolve_popup_root(key).and_then(|(root, off)| {
                    let p = self.popups.get(&key)?;
                    let c = Self::child_projected_center(root, off, p.pres.size, focal);
                    Some(projected_bounds(
                        c,
                        p.pres.size,
                        root.tilt,
                        root.blur_trail(),
                        vp,
                    ))
                });
                self.popup_order.retain(|&k| k != key);
                if let Some(p) = self.popups.remove(&key)
                    && p.grabbed
                {
                    self.pending_focus = Some(self.effective_keyboard_focus());
                }
                if let Some(b) = old_b {
                    self.damage(b);
                } else {
                    self.damage_all();
                }
            }
            CompositorWaylandEvent::SubsurfaceUnmapped(key) => {
                let vp = self.viewport();
                let focal = focal_distance(vp);
                let old_b = self
                    .direct_window_subsurface(key)
                    .map(|(root, _)| root.cached_bounds)
                    .or_else(|| {
                        self.resolve_subsurface_root(key).and_then(|(root, off)| {
                            let s = self.subsurfaces.get(&key)?;
                            let c = Self::child_projected_center(root, off, s.pres.size, focal);
                            Some(projected_bounds(
                                c,
                                s.pres.size,
                                root.tilt,
                                root.blur_trail(),
                                vp,
                            ))
                        })
                    });
                self.subsurface_order.retain(|&k| k != key);
                self.subsurfaces.remove(&key);
                if let Some(b) = old_b {
                    self.damage(b);
                } else {
                    self.damage_all();
                }
            }
            CompositorWaylandEvent::ClientDisconnected(cid) => {
                let rm_wins: Vec<WindowKey> = self
                    .windows
                    .keys()
                    .copied()
                    .filter(|k| k.parts().0 == cid)
                    .collect();
                for k in rm_wins {
                    if let Some(w) = self.windows.remove(&k) {
                        self.damage(w.cached_bounds);
                    }
                }
                self.window_order.retain(|k| k.parts().0 != cid);

                let rm_layers: Vec<WindowKey> = self
                    .layers
                    .keys()
                    .copied()
                    .filter(|k| k.parts().0 == cid)
                    .collect();
                let layer_removed = !rm_layers.is_empty();
                for k in rm_layers {
                    if let Some(ls) = self.layers.remove(&k) {
                        self.damage(ls.cached_bounds);
                    }
                }
                self.layer_order.retain(|k| k.parts().0 != cid);

                self.popups.retain(|k, _| k.parts().0 != cid);
                self.popup_order.retain(|k| k.parts().0 != cid);
                self.subsurfaces.retain(|k, _| k.parts().0 != cid);
                self.subsurface_order.retain(|k| k.parts().0 != cid);

                if self.focused_layer.is_some_and(|k| k.parts().0 == cid) {
                    self.focused_layer = self.exclusive_layer();
                }
                if self.focused.is_some_and(|k| k.parts().0 == cid) {
                    self.focused = self.window_order.iter().rev().copied().find(|k| {
                        self.windows
                            .get(k)
                            .is_some_and(|w| w.workspace == self.active_workspace)
                    });
                    self.pending_focus = Some(self.effective_keyboard_focus());
                }
                if layer_removed {
                    self.recompute_layers();
                }
                self.damage_all();
            }
            CompositorWaylandEvent::ToplevelActivateRequested(key) => {
                if let Some(w) = self.windows.get(&key) {
                    if w.workspace != self.active_workspace {
                        self.pending_workspace = Some(w.workspace);
                    }
                    self.raise_window(key);
                    self.focused = Some(key);
                    if !self.has_exclusive_layer() {
                        self.focused_layer = None;
                        self.pending_focus = Some(Some(key));
                    }
                }
            }
            CompositorWaylandEvent::ToplevelCloseRequested(key) => self.close_requests.push(key),
            CompositorWaylandEvent::WorkspaceSwitchRequested(ws) => {
                self.pending_workspace = Some(ws)
            }
            _ => {}
        }
    }
}
