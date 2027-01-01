use super::syncobj::{SyncobjPoint, SyncobjTimeline};
use noir_core::fsm::SurfaceCommitMachine;
use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum LayerLevel {
    Background = 0,
    Bottom = 1,
    #[default]
    Top = 2,
    Overlay = 3,
}

impl LayerLevel {
    pub const fn from_wl(raw: u32) -> Self {
        match raw {
            0 => Self::Background,
            1 => Self::Bottom,
            3 => Self::Overlay,
            _ => Self::Top,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LayerSurfaceState {
    pub layer_surface_id: u32,
    pub layer: LayerLevel,
    pub anchor: u32,
    pub desired_size: [u32; 2],
    pub exclusive_zone: i32,
    pub exclusive_edge: u32,
    pub margin: [i32; 4],
    pub keyboard_interactivity: u32,
    pub namespace: [u8; 64],
    pub namespace_len: usize,
}

impl Default for LayerSurfaceState {
    fn default() -> Self {
        Self {
            layer_surface_id: 0,
            layer: LayerLevel::default(),
            anchor: 0,
            desired_size: [0; 2],
            exclusive_zone: 0,
            exclusive_edge: 0,
            margin: [0; 4],
            keyboard_interactivity: 0,
            namespace: [0u8; 64],
            namespace_len: 0,
        }
    }
}

impl LayerSurfaceState {
    pub fn set_namespace(&mut self, ns: &str) {
        let bytes = ns.as_bytes();
        let len = bytes.len().min(self.namespace.len());
        self.namespace[..len].copy_from_slice(&bytes[..len]);
        self.namespace_len = len;
    }
    pub fn namespace_str(&self) -> &str {
        std::str::from_utf8(&self.namespace[..self.namespace_len]).unwrap_or("")
    }
}

pub mod xdg_pos {
    pub const TOP: u32 = 1;
    pub const BOTTOM: u32 = 2;
    pub const LEFT: u32 = 3;
    pub const RIGHT: u32 = 4;
    pub const TOP_LEFT: u32 = 5;
    pub const BOTTOM_LEFT: u32 = 6;
    pub const TOP_RIGHT: u32 = 7;
    pub const BOTTOM_RIGHT: u32 = 8;

    pub const SLIDE_X: u32 = 1 << 0;
    pub const SLIDE_Y: u32 = 1 << 1;
    pub const FLIP_X: u32 = 1 << 2;
    pub const FLIP_Y: u32 = 1 << 3;
    pub const RESIZE_X: u32 = 1 << 4;
    pub const RESIZE_Y: u32 = 1 << 5;

    pub const fn flip_x(d: u32) -> u32 {
        match d {
            LEFT => RIGHT,
            RIGHT => LEFT,
            TOP_LEFT => TOP_RIGHT,
            TOP_RIGHT => TOP_LEFT,
            BOTTOM_LEFT => BOTTOM_RIGHT,
            BOTTOM_RIGHT => BOTTOM_LEFT,
            x => x,
        }
    }
    pub const fn flip_y(d: u32) -> u32 {
        match d {
            TOP => BOTTOM,
            BOTTOM => TOP,
            TOP_LEFT => BOTTOM_LEFT,
            BOTTOM_LEFT => TOP_LEFT,
            TOP_RIGHT => BOTTOM_RIGHT,
            BOTTOM_RIGHT => TOP_RIGHT,
            x => x,
        }
    }
    pub const fn has_left(d: u32) -> bool {
        matches!(d, LEFT | TOP_LEFT | BOTTOM_LEFT)
    }
    pub const fn has_right(d: u32) -> bool {
        matches!(d, RIGHT | TOP_RIGHT | BOTTOM_RIGHT)
    }
    pub const fn has_top(d: u32) -> bool {
        matches!(d, TOP | TOP_LEFT | TOP_RIGHT)
    }
    pub const fn has_bottom(d: u32) -> bool {
        matches!(d, BOTTOM | BOTTOM_LEFT | BOTTOM_RIGHT)
    }
}

#[derive(Debug)]
pub struct DmaBufPlane {
    pub file_descriptor: OwnedFd,
    pub plane_index: u32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}
impl DmaBufPlane {
    pub fn try_clone(&self) -> std::io::Result<Self> {
        Ok(Self {
            file_descriptor: self.file_descriptor.try_clone()?,
            plane_index: self.plane_index,
            offset: self.offset,
            stride: self.stride,
            modifier: self.modifier,
        })
    }
}

#[derive(Debug)]
pub enum BufferData {
    ShmPool {
        file_descriptor: Arc<OwnedFd>,
        #[allow(dead_code)]
        size: i32,
    },
    Shm {
        file_descriptor: Arc<OwnedFd>,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
    },
    DmaBuf {
        planes: Vec<DmaBufPlane>,
        width: i32,
        height: i32,
        format: u32,
    },
}

impl BufferData {
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::ShmPool { .. } => (0, 0),
            Self::Shm { width, height, .. } | Self::DmaBuf { width, height, .. } => {
                ((*width).max(0) as u32, (*height).max(0) as u32)
            }
        }
    }
    pub fn try_clone_for_export(&self) -> std::io::Result<Option<Self>> {
        match self {
            Self::ShmPool { .. } => Ok(None),
            Self::Shm {
                file_descriptor,
                offset,
                width,
                height,
                stride,
                format,
            } => Ok(Some(Self::Shm {
                file_descriptor: Arc::clone(file_descriptor),
                offset: *offset,
                width: *width,
                height: *height,
                stride: *stride,
                format: *format,
            })),
            Self::DmaBuf {
                planes,
                width,
                height,
                format,
            } => {
                let mut cloned = Vec::with_capacity(planes.len());
                for p in planes {
                    cloned.push(p.try_clone()?);
                }
                Ok(Some(Self::DmaBuf {
                    planes: cloned,
                    width: *width,
                    height: *height,
                    format: *format,
                }))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SurfaceRole {
    #[default]
    None,
    Toplevel,
    Popup,
    Subsurface,
    Layer,
    Cursor,
    DndIcon,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PositionerState {
    pub width: i32,
    pub height: i32,
    pub anchor_rect: [i32; 4],
    pub anchor: u32,
    pub gravity: u32,
    pub constraint: u32,
    pub offset: [i32; 2],
}
impl PositionerState {
    fn ux(&self, anchor: u32, gravity: u32, ox: i32, w: i32) -> i32 {
        let [ax, _, aw, _] = self.anchor_rect;
        let orig = if xdg_pos::has_left(anchor) {
            ax
        } else if xdg_pos::has_right(anchor) {
            ax + aw
        } else {
            ax + aw / 2
        };
        let left = if xdg_pos::has_left(gravity) {
            orig - w
        } else if xdg_pos::has_right(gravity) {
            orig
        } else {
            orig - w / 2
        };
        left + ox
    }
    fn uy(&self, anchor: u32, gravity: u32, oy: i32, h: i32) -> i32 {
        let [_, ay, _, ah] = self.anchor_rect;
        let orig = if xdg_pos::has_top(anchor) {
            ay
        } else if xdg_pos::has_bottom(anchor) {
            ay + ah
        } else {
            ay + ah / 2
        };
        let top = if xdg_pos::has_top(gravity) {
            orig - h
        } else if xdg_pos::has_bottom(gravity) {
            orig
        } else {
            orig - h / 2
        };
        top + oy
    }
    pub fn resolve(&self, parent: [i32; 2], screen: [i32; 2]) -> [i32; 4] {
        let (mut w, mut h) = (self.width.max(1), self.height.max(1));
        let mut x = parent[0] + self.ux(self.anchor, self.gravity, self.offset[0], w);
        let mut y = parent[1] + self.uy(self.anchor, self.gravity, self.offset[1], h);
        if x < 0 || x + w > screen[0] {
            if self.constraint & xdg_pos::FLIP_X != 0 {
                let fx = parent[0]
                    + self.ux(
                        xdg_pos::flip_x(self.anchor),
                        xdg_pos::flip_x(self.gravity),
                        -self.offset[0],
                        w,
                    );
                if fx >= 0 && fx + w <= screen[0] {
                    x = fx;
                }
            }
            if self.constraint & xdg_pos::SLIDE_X != 0 && (x < 0 || x + w > screen[0]) {
                x = x.clamp(0, (screen[0] - w).max(0));
            }
            if self.constraint & xdg_pos::RESIZE_X != 0 {
                if x < 0 {
                    w = (w + x).max(1);
                    x = 0;
                }
                if x + w > screen[0] {
                    w = (screen[0] - x).max(1);
                }
            }
        }
        if y < 0 || y + h > screen[1] {
            if self.constraint & xdg_pos::FLIP_Y != 0 {
                let fy = parent[1]
                    + self.uy(
                        xdg_pos::flip_y(self.anchor),
                        xdg_pos::flip_y(self.gravity),
                        -self.offset[1],
                        h,
                    );
                if fy >= 0 && fy + h <= screen[1] {
                    y = fy;
                }
            }
            if self.constraint & xdg_pos::SLIDE_Y != 0 && (y < 0 || y + h > screen[1]) {
                y = y.clamp(0, (screen[1] - h).max(0));
            }
            if self.constraint & xdg_pos::RESIZE_Y != 0 {
                if y < 0 {
                    h = (h + y).max(1);
                    y = 0;
                }
                if y + h > screen[1] {
                    h = (screen[1] - y).max(1);
                }
            }
        }
        [x - parent[0], y - parent[1], w, h]
    }
}

#[derive(Clone, Debug)]
pub struct PopupState {
    pub xdg_popup_id: u32,
    pub parent_surface_id: u32,
    pub rectangle: [i32; 4],
    pub grabbed: bool,
}
#[derive(Clone, Debug)]
pub struct SubsurfaceState {
    pub parent_surface_id: u32,
    pub position: [i32; 2],
    pub pending_position: Option<[i32; 2]>,
    pub synchronized: bool,
}

pub struct PendingCommit {
    pub attached_buffer: Option<Option<u32>>,
    pub window_geometry: Option<[i32; 4]>,
    pub viewport_source: Option<Option<[f32; 4]>>,
    pub viewport_destination: Option<Option<[i32; 2]>>,
    pub input_region: Option<Option<Vec<[i32; 4]>>>,
    pub damage: Vec<[i32; 4]>,
    pub frame_callbacks: Vec<u32>,
    pub presentation_feedbacks: Vec<u32>,
    pub acquire_point: Option<SyncobjPoint>,
    pub release_point: Option<SyncobjPoint>,
    pub set_fifo_barrier: bool,
    pub wait_fifo_barrier: bool,
    pub target_presentation_time: Option<Instant>,
}

#[derive(Default)]
pub struct SurfaceState {
    pub role: SurfaceRole,
    pub commit_machine: SurfaceCommitMachine,
    pub pending_buffer: Option<Option<u32>>,
    pub attached_buffer: Option<u32>,
    pub pending_geometry: Option<[i32; 4]>,
    pub current_geometry: Option<[i32; 4]>,
    pub pending_viewport_source: Option<Option<[f32; 4]>>,
    pub viewport_source: Option<[f32; 4]>,
    pub pending_viewport_destination: Option<Option<[i32; 2]>>,
    pub viewport_destination: Option<[i32; 2]>,
    pub pending_input_region: Option<Option<Vec<[i32; 4]>>>,
    pub input_region: Option<Vec<[i32; 4]>>,
    pub buffer_scale: i32,
    pub pending_damage: Vec<[i32; 4]>,
    pub frame_callbacks: Vec<u32>,
    pub presentation_feedbacks: Vec<u32>,
    pub title: Option<String>,
    pub app_id: Option<String>,
    pub mapped: bool,
    pub xdg_surface_id: Option<u32>,
    pub toplevel_id: Option<u32>,
    pub parent_toplevel_surface: Option<u32>,
    pub popup: Option<PopupState>,
    pub subsurface: Option<SubsurfaceState>,
    pub layer_state: Option<LayerSurfaceState>,
    pub synchronized_cached_commits: VecDeque<PendingCommit>,
    pub pending_acquire_point: Option<SyncobjPoint>,
    pub pending_release_point: Option<SyncobjPoint>,
    pub active_release_point: Option<SyncobjPoint>,
    pub pending_set_fifo_barrier: bool,
    pub pending_wait_fifo_barrier: bool,
    pub fifo_barrier_active: bool,
    pub fifo_set_at: Option<Instant>,
    pub pending_target_time: Option<Instant>,
    pub commit_queue: VecDeque<PendingCommit>,
}

#[derive(Clone)]
pub struct PendingClipboardPayload {
    inner: Arc<(Mutex<Option<Arc<[u8]>>>, Condvar)>,
}
impl PendingClipboardPayload {
    pub fn new_pending() -> Self {
        Self {
            inner: Arc::new((Mutex::new(None), Condvar::new())),
        }
    }
    pub fn fulfill(&self, bytes: Arc<[u8]>) {
        let (m, cv) = &*self.inner;
        *m.lock().unwrap() = Some(bytes);
        cv.notify_all();
    }
    pub fn wait_bytes(&self) -> Option<Arc<[u8]>> {
        let (m, cv) = &*self.inner;
        let mut g = m.lock().unwrap();
        while g.is_none() {
            let (ng, to) = cv
                .wait_timeout(g, std::time::Duration::from_secs(5))
                .unwrap();
            g = ng;
            if to.timed_out() && g.is_none() {
                return None;
            }
        }
        g.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceKind {
    WaylandData,
    WlrDataControl,
    ExtDataControl,
    PrimarySelection,
}
#[derive(Clone)]
pub enum ClipboardOwner {
    Client {
        client_id: u32,
        source_id: u32,
        kind: SourceKind,
    },
    Compositor {
        entries: HashMap<String, PendingClipboardPayload>,
    },
}
#[derive(Clone)]
pub struct GlobalClipboard {
    pub owner: ClipboardOwner,
    pub mime_types: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct DragSession {
    pub source_client_id: u32,
    pub source_id: Option<u32>,
    pub origin_client_id: u32,
    pub origin_surface_id: u32,
    pub mime_types: Vec<String>,
    pub source_actions: u32,
    pub current_target_client: Option<u32>,
    pub current_target_surface: Option<u32>,
    pub accepted_mime: Option<String>,
    pub chosen_action: u32,
    pub active_offer_ids: Vec<(u32, u32)>,
}

#[derive(Default)]
pub struct ClientProtocolData {
    pub wm_base_id: Option<u32>,
    pub pending_ping: Option<(u32, Instant)>,
    pub unresponsive: bool,
    pub last_ping: Option<Instant>,
    pub surfaces: HashMap<u32, SurfaceState>,
    pub buffers: HashMap<u32, BufferData>,
    pub buffer_gens: HashMap<u32, u64>,
    pub next_buf_gen: u64,
    pub regions: HashMap<u32, Vec<[i32; 4]>>,
    pub dmabuf_parameters: HashMap<u32, Vec<DmaBufPlane>>,
    pub xdg_surface_to_surface: HashMap<u32, u32>,
    pub toplevel_to_surface: HashMap<u32, u32>,
    pub popup_to_surface: HashMap<u32, u32>,
    pub layer_to_surface: HashMap<u32, u32>,
    pub positioners: HashMap<u32, PositionerState>,
    pub subsurface_to_surface: HashMap<u32, u32>,
    pub viewport_to_surface: HashMap<u32, u32>,
    pub data_sources: HashMap<u32, Vec<String>>,
    pub data_source_actions: HashMap<u32, u32>,
    pub data_offers: HashMap<u32, ClipboardOwner>,
    pub primary_offers: HashMap<u32, ClipboardOwner>,
    pub syncobj_timelines: HashMap<u32, Arc<SyncobjTimeline>>,
    pub syncobj_surface_to_surface: HashMap<u32, u32>,
    pub fifo_to_surface: HashMap<u32, u32>,
    pub timer_to_surface: HashMap<u32, u32>,
    pub locked_pointers: HashMap<u32, (u32, bool)>,
    pub confined_pointers: HashMap<u32, (u32, bool)>,
    pub shortcut_inhibitors: HashMap<u32, (u32, bool)>,
    pub exported_handles: HashMap<u32, String>,
    pub imported_to_window: HashMap<u32, u64>,
    pub wlr_foreign_toplevels: HashMap<u64, u32>,
    pub ext_foreign_toplevels: HashMap<u64, u32>,
    pub ext_workspaces: HashMap<u8, u32>,
}

impl ClientProtocolData {
    pub fn alloc_buffer_gen(&mut self, buffer_id: u32) -> u64 {
        self.next_buf_gen = self.next_buf_gen.wrapping_add(1).max(1);
        let g = self.next_buf_gen;
        self.buffer_gens.insert(buffer_id, g);
        g
    }

    pub fn primary_mapped_toplevel(&self) -> Option<(String, String)> {
        self.surfaces.values().find_map(|sf| {
            (sf.mapped && sf.role == SurfaceRole::Toplevel).then(|| {
                (
                    sf.title.clone().unwrap_or_else(|| String::from("Window")),
                    sf.app_id.clone().unwrap_or_default(),
                )
            })
        })
    }
}
