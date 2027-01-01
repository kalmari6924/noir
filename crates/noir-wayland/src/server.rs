//! Wayland protocol server with:
//! - Strict `is_alive` object-kind validation (prevents fatal protocol errors in `xwayland-satellite`)
//! - Per-buffer `wp_linux_drm_syncobj_v1` release-point forwarding via `defer_release_point`
//! - Non-stalling `SurfaceCommitMachine` `BufferMapped` / `WaitingFifo` transitions
//! - `explicit_sync` hint propagation on rendered surface commits
//! - Pointer-lock enforcement in `update_pointer` + clean unlock on focus change + cursor position hints
//! - Spec-complete `wl_pointer` v5/v8/v9 axis scrolling (with locked/kbd fallback)
//! - Immediate `cancelled` propagation when replacing clipboard/primary selections
//! - Proper DnD origin leave, offer action negotiation, and offer-destroy handling
//! - `buffer_scale` + `input_region` propagation on toplevels, popups, subsurfaces, and layers
//! - Live foreign-toplevel sync & per-window user-activation-gated cursor hiding

use super::generated::{ObjectKind, ObjectTable, dispatch_packet};
use super::protocols::{
    ExtDataControlProtocol, ExtForeignToplevelProtocol, ForeignToplevelProtocol,
    PrimarySelectionProtocol, WaylandDataProtocol, WlrDataControlProtocol,
    WlrForeignToplevelProtocol, announce_toplevel, close_toplevel, push_selection_to_all,
    send_source_cancelled, send_source_request, update_toplevel,
};
use super::state::{
    BufferData, ClientProtocolData, ClipboardOwner, DmaBufPlane, DragSession, GlobalClipboard,
    LayerLevel, PendingClipboardPayload, PendingCommit, SourceKind, SurfaceRole, SurfaceState,
};
use super::syncobj::{DrmRenderDevice, SyncobjPoint};
use super::wire::{ClientConnection, PacketHeader, WireReader};
use super::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ABGR2101010, DRM_FORMAT_ABGR16161616F, DRM_FORMAT_ARGB8888,
    DRM_FORMAT_ARGB2101010, DRM_FORMAT_XBGR8888, DRM_FORMAT_XBGR2101010, DRM_FORMAT_XBGR16161616F,
    DRM_FORMAT_XRGB8888, DRM_FORMAT_XRGB2101010, WL_SHM_FORMAT_ARGB8888, WL_SHM_FORMAT_XRGB8888,
};
use glam::Vec2;
use noir_core::config::GlobalShortcutRule;
use noir_core::fsm::{SurfaceCommitEvent, SurfaceCommitGuards, SurfaceCommitState};
use noir_core::hotkey::GlobalShortcutRegistry;
use noir_input_xkb::{ModifierValues, compile_xkb_keymap};
use rustix::fs::{self, FlockOperation, MemfdFlags, Mode, OFlags, SealFlags, SeekFrom};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt};
use rustix::process::{Pid, Signal, kill_process};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, trace, warn};

const PING_INTERVAL: Duration = Duration::from_secs(3);
const UNRESPONSIVE_TIMEOUT: Duration = Duration::from_secs(5);
const FIFO_SAFETY_TIMEOUT: Duration = Duration::from_millis(60);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WindowKey(pub u64);
impl WindowKey {
    #[inline]
    pub const fn from_parts(client_id: u32, surface_id: u32) -> Self {
        Self(((client_id as u64) << 32) | (surface_id as u64))
    }
    #[inline]
    pub const fn parts(self) -> (u32, u32) {
        ((self.0 >> 32) as u32, self.0 as u32)
    }
}

#[derive(Clone, Debug)]
pub struct OutputMode {
    pub width: i32,
    pub height: i32,
    pub refresh_millihertz: i32,
    pub is_current: bool,
    pub is_preferred: bool,
}

#[derive(Clone, Debug)]
pub struct OutputConfiguration {
    pub name: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub width: i32,
    pub height: i32,
    pub refresh_millihertz: i32,
    pub scale: i32,
    pub physical_width_mm: i32,
    pub physical_height_mm: i32,
    pub modes: Vec<OutputMode>,
}
impl Default for OutputConfiguration {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            make: String::new(),
            model: String::new(),
            width: 1920,
            height: 1080,
            refresh_millihertz: 60_000,
            scale: 1,
            physical_width_mm: 0,
            physical_height_mm: 0,
            modes: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerConstraintState {
    None,
    Locked(WindowKey),
    Confined(WindowKey),
}

#[derive(Debug)]
pub enum WindowBuffer {
    Shm {
        fd: Arc<OwnedFd>,
        offset: i32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    },
    DmaBuf {
        planes: Vec<DmaBufPlane>,
        width: u32,
        height: u32,
        format: u32,
    },
}

#[derive(Debug)]
pub struct ScreencopyRequest {
    pub client_id: u32,
    pub frame_id: u32,
    pub fd: Arc<OwnedFd>,
    pub offset: i32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub region: Option<[i32; 4]>,
}

pub struct LayerSurfaceCommit {
    pub key: WindowKey,
    pub layer: LayerLevel,
    pub anchor: u32,
    pub desired_size: [u32; 2],
    pub exclusive_zone: i32,
    pub exclusive_edge: u32,
    pub margin: [i32; 4],
    pub keyboard_interactivity: u32,
    pub namespace: String,
    pub width: u32,
    pub height: u32,
    pub buffer_scale: i32,
    pub viewport_source: Option<[f32; 4]>,
    pub viewport_destination: Option<[i32; 2]>,
    pub input_region: Option<Vec<[i32; 4]>>,
    pub damage: Vec<[i32; 4]>,
    pub buffer_id: Option<u32>,
    pub buffer_gen: u64,
    pub buffer: Option<WindowBuffer>,
    pub explicit_sync: bool,
    pub release_point: Option<SyncobjPoint>,
}

pub enum CompositorWaylandEvent {
    WindowMapped {
        key: WindowKey,
        title: String,
        app_id: String,
    },
    WindowUnmapped(WindowKey),
    WindowCommitted {
        key: WindowKey,
        width: u32,
        height: u32,
        buffer_scale: i32,
        window_geometry: Option<[i32; 4]>,
        viewport_source: Option<[f32; 4]>,
        viewport_destination: Option<[i32; 2]>,
        input_region: Option<Vec<[i32; 4]>>,
        damage: Vec<[i32; 4]>,
        buffer_id: Option<u32>,
        buffer_gen: u64,
        buffer: Option<WindowBuffer>,
        explicit_sync: bool,
        release_point: Option<SyncobjPoint>,
    },
    LayerCommitted(LayerSurfaceCommit),
    LayerUnmapped(WindowKey),
    PopupMapped {
        key: WindowKey,
        parent: WindowKey,
        rectangle: [i32; 4],
        grabbed: bool,
    },
    PopupUnmapped(WindowKey),
    PopupCommitted {
        key: WindowKey,
        width: u32,
        height: u32,
        buffer_scale: i32,
        window_geometry: Option<[i32; 4]>,
        viewport_source: Option<[f32; 4]>,
        viewport_destination: Option<[i32; 2]>,
        damage: Vec<[i32; 4]>,
        buffer_id: Option<u32>,
        buffer_gen: u64,
        buffer: Option<WindowBuffer>,
        explicit_sync: bool,
        release_point: Option<SyncobjPoint>,
    },
    SubsurfaceCommitted {
        key: WindowKey,
        parent: WindowKey,
        position: [i32; 2],
        width: u32,
        height: u32,
        buffer_scale: i32,
        viewport_source: Option<[f32; 4]>,
        viewport_destination: Option<[i32; 2]>,
        input_region: Option<Vec<[i32; 4]>>,
        damage: Vec<[i32; 4]>,
        buffer_id: Option<u32>,
        buffer_gen: u64,
        buffer: Option<WindowBuffer>,
        explicit_sync: bool,
        release_point: Option<SyncobjPoint>,
    },
    SubsurfaceUnmapped(WindowKey),
    BufferDestroyed {
        client_id: u32,
        buffer_id: u32,
        buffer_gen: u64,
    },
    ClientDisconnected(u32),
    ClientCrashed {
        client_id: u32,
        title: String,
        app_id: String,
        pid: Option<u32>,
    },
    ClientUnresponsive {
        client_id: u32,
        title: String,
        pid: Option<u32>,
    },
    ClientResponsive {
        client_id: u32,
        title: String,
    },
    WindowParentChanged {
        key: WindowKey,
        parent: Option<WindowKey>,
    },
    PointerConstraintChanged(PointerConstraintState),
    CursorPositionHint {
        key: WindowKey,
        local: Vec2,
    },
    CursorVisibilityChanged(bool),
    ShortcutsInhibitedChanged(bool),
    ToplevelActivateRequested(WindowKey),
    ToplevelCloseRequested(WindowKey),
    ToplevelMoveRequested(WindowKey),
    ToplevelResizeRequested {
        key: WindowKey,
        edges: u32,
    },
    WorkspaceSwitchRequested(u8),
}

pub trait WaylandHost {
    fn on_wayland_event(&mut self, event: CompositorWaylandEvent);
}

#[derive(Clone)]
pub struct ToplevelSummary {
    pub id: WindowKey,
    pub title: String,
    pub app_id: String,
    pub activated: bool,
    pub fullscreen: bool,
    pub on_active_workspace: bool,
}

pub(crate) struct SyncobjGuard(pub bool);
impl SurfaceCommitGuards for SyncobjGuard {
    fn no_ancestor_synced(&self) -> bool {
        self.0
    }
}

struct ClientSlot {
    conn: ClientConnection,
    table: ObjectTable,
    data: ClientProtocolData,
    pid: Option<u32>,
}

impl ClientSlot {
    #[inline]
    fn is_alive(&self, id: u32, kind: ObjectKind) -> bool {
        matches!(self.table.objects.get(&id), Some(&(k, _)) if k == kind)
    }
}

pub(crate) struct SharedState {
    pub output: OutputConfiguration,
    pub drm_dev: Option<Arc<DrmRenderDevice>>,
    pub dmabuf_mods: HashMap<u32, Vec<u64>>,
    pub serial: u32,
    pub start: Instant,
    pub focused_kbd: Option<WindowKey>,
    pub focused_ptr: Option<WindowKey>,
    pub mods: ModifierValues,
    pub clipboard: Option<GlobalClipboard>,
    pub primary: Option<GlobalClipboard>,
    pub clipboard_dirty: bool,
    pub primary_dirty: bool,
    pub pending_cancelled_sources: Vec<(u32, u32, SourceKind)>,
    pub pending_transfers: Vec<(ClipboardOwner, String, OwnedFd)>,
    pub pending_events: Vec<CompositorWaylandEvent>,
    pub pending_toplevel_updates: Vec<WindowKey>,
    pub immediate_releases: Vec<(u32, u32, u64)>,
    pub screencopy_regions: HashMap<(u32, u32), Option<[i32; 4]>>,
    pub pending_screencopy: Vec<ScreencopyRequest>,
    pub frame_callbacks: Vec<(u32, u32)>,
    pub latched_feedbacks: Vec<(u32, u32)>,
    pub discarded_feedbacks: Vec<(u32, u32)>,
    pub pending_syncobj_waits: Vec<(WindowKey, OwnedFd)>,
    pub active_release_points: Vec<SyncobjPoint>,
    pub keymap: Option<(OwnedFd, u32)>,
    pub exported: HashMap<String, WindowKey>,
    pub positions: HashMap<WindowKey, [i32; 2]>,
    pub toplevels: HashMap<WindowKey, ToplevelSummary>,
    pub active_workspace: u8,
    pub pointer_constraint: PointerConstraintState,
    pub shortcuts_inhibited: bool,
    pub cursor_hidden: bool,
    pub window_cursor_hidden: HashMap<WindowKey, bool>,
    pub user_activated: HashSet<WindowKey>,
    pub pending_locks: HashSet<WindowKey>,
    pub active_cursor_surface: Option<WindowKey>,
    pub drag_session: Option<DragSession>,
    pub pending_dnd_target: Vec<(u32, Option<u32>, Option<String>)>,
    pub pending_dnd_action: Vec<(u32, Option<u32>, u32)>,
    pub pending_dnd_finish: Vec<(u32, Option<u32>)>,
    pub global_shortcuts: GlobalShortcutRegistry,
    pub shortcut_rules: Vec<GlobalShortcutRule>,
}

impl SharedState {
    pub(crate) fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }
    pub(crate) fn elapsed_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }
    pub(crate) fn sync_cursor_visibility(&mut self) {
        let hidden = self
            .focused_ptr
            .and_then(|k| self.window_cursor_hidden.get(&k).copied())
            .unwrap_or(false);
        if self.cursor_hidden != hidden {
            self.cursor_hidden = hidden;
            self.pending_events
                .push(CompositorWaylandEvent::CursorVisibilityChanged(!hidden));
        }
    }
    pub(crate) fn ensure_keymap(&mut self) -> Option<(&OwnedFd, u32)> {
        if self.keymap.is_none()
            && let Some(bytes) = compile_xkb_keymap()
            && let Ok(fd) = create_sealed_memfd("noir-xkb", &bytes)
        {
            self.keymap = Some((fd, bytes.len() as u32));
        }
        self.keymap.as_ref().map(|(f, l)| (f, *l))
    }
}

pub(crate) struct DispatchCtx<'a> {
    pub shared: &'a mut SharedState,
    pub data: &'a mut ClientProtocolData,
}

pub struct WaylandServer {
    listener: OwnedFd,
    _lock: OwnedFd,
    socket_path: PathBuf,
    lock_path: PathBuf,
    clients: HashMap<u32, ClientSlot>,
    next_client_id: u32,
    shared: SharedState,
}

impl Drop for WaylandServer {
    fn drop(&mut self) {
        let _ = fs::unlink(&self.socket_path);
        let _ = fs::unlink(&self.lock_path);
    }
}

impl WaylandServer {
    pub fn bind_auto(shortcut_rules: Vec<GlobalShortcutRule>) -> io::Result<Self> {
        let rt = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        for idx in 0..64 {
            let name = format!("wayland-{idx}");
            let (sock_path, lock_path) = (rt.join(&name), rt.join(format!("{name}.lock")));
            let Ok(lock) = fs::open(
                &lock_path,
                OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) else {
                continue;
            };
            if fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
                continue;
            }
            let _ = fs::unlink(&sock_path);
            let Ok(listener) = rustix::net::socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                None,
            ) else {
                continue;
            };
            let Ok(addr) = SocketAddrUnix::new(&sock_path) else {
                continue;
            };
            if rustix::net::bind(&listener, &addr).is_err()
                || rustix::net::listen(&listener, 128).is_err()
            {
                continue;
            }
            unsafe { std::env::set_var("WAYLAND_DISPLAY", &name) };
            return Ok(Self {
                listener,
                _lock: lock,
                socket_path: sock_path,
                lock_path,
                clients: HashMap::new(),
                next_client_id: 1,
                shared: SharedState {
                    output: OutputConfiguration::default(),
                    drm_dev: DrmRenderDevice::open().ok(),
                    dmabuf_mods: HashMap::new(),
                    serial: 1,
                    start: Instant::now(),
                    focused_kbd: None,
                    focused_ptr: None,
                    mods: ModifierValues::default(),
                    clipboard: None,
                    primary: None,
                    clipboard_dirty: false,
                    primary_dirty: false,
                    pending_cancelled_sources: Vec::new(),
                    pending_transfers: Vec::new(),
                    pending_events: Vec::new(),
                    pending_toplevel_updates: Vec::new(),
                    immediate_releases: Vec::new(),
                    screencopy_regions: HashMap::new(),
                    pending_screencopy: Vec::new(),
                    frame_callbacks: Vec::new(),
                    latched_feedbacks: Vec::new(),
                    discarded_feedbacks: Vec::new(),
                    pending_syncobj_waits: Vec::new(),
                    active_release_points: Vec::new(),
                    keymap: None,
                    exported: HashMap::new(),
                    positions: HashMap::new(),
                    toplevels: HashMap::new(),
                    active_workspace: 1,
                    pointer_constraint: PointerConstraintState::None,
                    shortcuts_inhibited: false,
                    cursor_hidden: false,
                    window_cursor_hidden: HashMap::new(),
                    user_activated: HashSet::new(),
                    pending_locks: HashSet::new(),
                    active_cursor_surface: None,
                    drag_session: None,
                    pending_dnd_target: Vec::new(),
                    pending_dnd_action: Vec::new(),
                    pending_dnd_finish: Vec::new(),
                    global_shortcuts: GlobalShortcutRegistry::default(),
                    shortcut_rules,
                },
            });
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "no free wayland slot",
        ))
    }

    #[inline]
    pub fn listener(&self) -> &OwnedFd {
        &self.listener
    }
    #[inline]
    pub fn is_cursor_hidden(&self) -> bool {
        self.shared.cursor_hidden
    }
    #[inline]
    pub fn pointer_constraint(&self) -> PointerConstraintState {
        self.shared.pointer_constraint
    }
    #[inline]
    pub fn focused_ptr(&self) -> Option<WindowKey> {
        self.shared.focused_ptr
    }
    #[inline]
    pub fn defer_release_point(&mut self, point: SyncobjPoint) {
        self.shared.active_release_points.push(point);
    }
    #[inline]
    pub fn shortcuts_inhibited(&self) -> bool {
        self.shared.shortcuts_inhibited
    }
    #[inline]
    pub fn is_dragging(&self) -> bool {
        self.shared.drag_session.is_some()
    }
    #[inline]
    pub fn set_output_configuration(&mut self, cfg: OutputConfiguration) {
        self.shared.output = cfg;
    }
    #[inline]
    pub fn set_dmabuf_modifiers(&mut self, fmt: u32, mods: Vec<u64>) {
        self.shared.dmabuf_mods.insert(fmt, mods);
    }
    #[inline]
    pub fn set_window_position(&mut self, key: WindowKey, x: i32, y: i32) {
        self.shared.positions.insert(key, [x, y]);
    }
    #[inline]
    pub fn has_pending_frame_callbacks(&self) -> bool {
        !self.shared.frame_callbacks.is_empty() || !self.shared.latched_feedbacks.is_empty()
    }
    #[inline]
    pub fn has_pending_release_points(&self) -> bool {
        !self.shared.active_release_points.is_empty()
    }
    #[inline]
    pub fn has_mapped_toplevels(&self) -> bool {
        !self.shared.toplevels.is_empty()
    }
    pub fn has_fifo_barriers(&self) -> bool {
        self.clients.values().any(|s| {
            s.data
                .surfaces
                .values()
                .any(|sf| sf.fifo_barrier_active || !sf.commit_queue.is_empty())
        })
    }
    pub fn client_pid(&self, cid: u32) -> Option<u32> {
        self.clients.get(&cid).and_then(|s| s.pid)
    }

    pub fn unlock_pointer_constraint(&mut self) {
        self.clear_pointer_constraint_for(None);
    }

    fn clear_pointer_constraint_for(&mut self, only_key: Option<WindowKey>) {
        let key = match self.shared.pointer_constraint {
            PointerConstraintState::None => return,
            PointerConstraintState::Locked(k) | PointerConstraintState::Confined(k) => k,
        };
        if let Some(expected) = only_key
            && key != expected
        {
            return;
        }
        let (cid, sid) = key.parts();
        if let Some(slot) = self.clients.get_mut(&cid) {
            let mut touched = false;
            for (&lid, (owner, active)) in &mut slot.data.locked_pointers {
                if *owner == sid
                    && *active
                    && matches!(
                        slot.table.objects.get(&lid),
                        Some(&(ObjectKind::ZwpLockedPointerV1, _))
                    )
                {
                    *active = false;
                    slot.conn.send_zwp_locked_pointer_v1_unlocked(lid);
                    touched = true;
                }
            }
            for (&cp, (owner, active)) in &mut slot.data.confined_pointers {
                if *owner == sid
                    && *active
                    && matches!(
                        slot.table.objects.get(&cp),
                        Some(&(ObjectKind::ZwpConfinedPointerV1, _))
                    )
                {
                    *active = false;
                    slot.conn.send_zwp_confined_pointer_v1_unconfined(cp);
                    touched = true;
                }
            }
            if touched {
                let _ = slot.conn.flush();
            }
        }
        self.shared.pointer_constraint = PointerConstraintState::None;
        self.shared.sync_cursor_visibility();
    }

    pub fn update_shortcut_rules(&mut self, rules: Vec<GlobalShortcutRule>) {
        self.shared.shortcut_rules = rules;
        self.shared
            .global_shortcuts
            .reload_bindings(&self.shared.shortcut_rules);
    }

    pub fn fire_global_shortcuts(
        &mut self,
        mods: u32,
        scancode: u16,
        pressed: bool,
    ) -> Vec<String> {
        let fired = self
            .shared
            .global_shortcuts
            .match_key(mods, scancode, pressed);
        if fired.is_empty() {
            return Vec::new();
        }
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let (hi, lo, ns) = (
            (ts.tv_sec.max(0) as u64 >> 32) as u32,
            ts.tv_sec.max(0) as u32,
            ts.tv_nsec.max(0) as u32,
        );
        let mut labels = Vec::with_capacity(fired.len());
        for (cid, oid, label) in fired {
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(oid, ObjectKind::HyprlandGlobalShortcutV1)
            {
                if pressed {
                    slot.conn
                        .send_hyprland_global_shortcut_v1_pressed(oid, hi, lo, ns);
                    labels.push(label);
                } else {
                    slot.conn
                        .send_hyprland_global_shortcut_v1_released(oid, hi, lo, ns);
                }
                let _ = slot.conn.flush();
            }
        }
        labels
    }

    pub fn shortcut_count(&self) -> usize {
        self.shared.global_shortcuts.list().len()
    }
    pub fn has_pending_commits(&self) -> bool {
        self.clients.values().any(|s| {
            s.data
                .surfaces
                .values()
                .any(|sf| !sf.commit_queue.is_empty())
        })
    }
    pub fn take_pending_syncobj_waits(&mut self) -> Vec<(WindowKey, OwnedFd)> {
        std::mem::take(&mut self.shared.pending_syncobj_waits)
    }

    fn broadcast_toplevel_update(&mut self, key: WindowKey) {
        let Some(summary) = self.shared.toplevels.get(&key).cloned() else {
            return;
        };
        for slot in self.clients.values_mut() {
            let mut touched = false;
            if !slot.data.wlr_foreign_toplevels.is_empty() {
                update_toplevel::<WlrForeignToplevelProtocol>(
                    &mut slot.conn,
                    &slot.table,
                    &slot.data,
                    &summary,
                );
                touched = true;
            }
            if !slot.data.ext_foreign_toplevels.is_empty() {
                update_toplevel::<ExtForeignToplevelProtocol>(
                    &mut slot.conn,
                    &slot.table,
                    &slot.data,
                    &summary,
                );
                touched = true;
            }
            if touched {
                let _ = slot.conn.flush();
            }
        }
    }

    fn flush_toplevel_updates(&mut self) {
        let keys: Vec<WindowKey> = self
            .shared
            .pending_toplevel_updates
            .drain(..)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for key in keys {
            self.broadcast_toplevel_update(key);
        }
    }

    fn flush_cancelled_sources(&mut self) {
        for (cid, sid, kind) in self.shared.pending_cancelled_sources.drain(..) {
            let expected = match kind {
                SourceKind::WaylandData => ObjectKind::WlDataSource,
                SourceKind::WlrDataControl => ObjectKind::ZwlrDataControlSourceV1,
                SourceKind::ExtDataControl => ObjectKind::ExtDataControlSourceV1,
                SourceKind::PrimarySelection => ObjectKind::ZwpPrimarySelectionSourceV1,
            };
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(sid, expected)
            {
                send_source_cancelled(&mut slot.conn, kind, sid);
                let _ = slot.conn.flush();
            }
        }
    }

    pub fn set_window_fullscreen(&mut self, key: WindowKey, fullscreen: bool) {
        if let Some(s) = self.shared.toplevels.get_mut(&key)
            && s.fullscreen != fullscreen
        {
            s.fullscreen = fullscreen;
            self.broadcast_toplevel_update(key);
        }
    }

    pub fn sync_workspace_toplevels(&mut self, active_ws_keys: &HashSet<WindowKey>) {
        let mut changed = Vec::new();
        for (&key, s) in &mut self.shared.toplevels {
            let on_ws = active_ws_keys.contains(&key);
            if s.on_active_workspace != on_ws {
                s.on_active_workspace = on_ws;
                if !on_ws {
                    s.activated = false;
                }
                changed.push(key);
            }
        }
        for key in changed {
            self.broadcast_toplevel_update(key);
        }
    }

    fn mark_user_activation(&mut self, key: WindowKey) {
        self.shared.user_activated.insert(key);
        if self.shared.pending_locks.remove(&key)
            && self.shared.focused_ptr == Some(key)
            && self.shared.pointer_constraint == PointerConstraintState::None
        {
            let (cid, sid) = key.parts();
            if let Some(slot) = self.clients.get_mut(&cid) {
                for (&lid, (owner, active)) in &mut slot.data.locked_pointers {
                    if *owner == sid
                        && matches!(
                            slot.table.objects.get(&lid),
                            Some(&(ObjectKind::ZwpLockedPointerV1, _))
                        )
                    {
                        *active = true;
                        self.shared.pointer_constraint = PointerConstraintState::Locked(key);
                        slot.conn.send_zwp_locked_pointer_v1_locked(lid);
                        let _ = slot.conn.flush();
                        self.shared.pending_events.push(
                            CompositorWaylandEvent::PointerConstraintChanged(
                                PointerConstraintState::Locked(key),
                            ),
                        );
                        break;
                    }
                }
            }
        }
    }

    pub fn accept_clients(&mut self, mut on_client: impl FnMut(u32, &OwnedFd) -> bool) {
        loop {
            match rustix::net::accept_with(
                &self.listener,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            ) {
                Ok(fd) => {
                    let cid = self.next_client_id;
                    self.next_client_id = self.next_client_id.wrapping_add(1).max(1);
                    let pid = sockopt::socket_peercred(&fd)
                        .ok()
                        .map(|c| c.pid.as_raw_nonzero().get() as u32);
                    if !on_client(cid, &fd) {
                        continue;
                    }
                    self.clients.insert(
                        cid,
                        ClientSlot {
                            conn: ClientConnection::new(fd),
                            table: ObjectTable::new(),
                            data: ClientProtocolData::default(),
                            pid,
                        },
                    );
                }
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
        }
    }

    pub fn client_fd(&self, cid: u32) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.clients.get(&cid).map(|s| s.conn.as_fd())
    }
    pub fn client_wants_write(&self, cid: u32) -> bool {
        self.clients
            .get(&cid)
            .is_some_and(|s| s.conn.has_pending_outgoing())
    }
    pub fn all_client_ids(&self) -> Vec<u32> {
        self.clients.keys().copied().collect()
    }

    pub fn force_kill_client<H: WaylandHost>(
        &mut self,
        cid: u32,
        protect_pid: Option<u32>,
        host: &mut H,
        mut on_disconnect: impl FnMut(std::os::fd::BorrowedFd<'_>),
    ) -> Option<(bool, String)> {
        let (pid, title) = {
            let slot = self.clients.get(&cid)?;
            let title = slot
                .data
                .primary_mapped_toplevel()
                .map_or_else(|| format!("Client #{cid}"), |(t, _)| t);
            (slot.pid, title)
        };
        if pid.is_some() && pid == protect_pid {
            return Some((false, title));
        }
        if let Some(p) = pid
            && let Some(raw_pid) = Pid::from_raw(p as i32)
        {
            let _ = kill_process(raw_pid, Signal::KILL);
            warn!(cid, pid = p, %title, "Force-killed client via SIGKILL");
        }
        if let Some(slot) = self.clients.remove(&cid) {
            on_disconnect(slot.conn.as_fd());
            self.cleanup_client(cid, slot, host, false);
        }
        Some((true, title))
    }

    pub fn poll_watchdog<H: WaylandHost>(&mut self, host: &mut H) {
        let now = Instant::now();
        let mut events = Vec::new();
        for (&cid, slot) in &mut self.clients {
            let Some((title, _)) = slot.data.primary_mapped_toplevel() else {
                continue;
            };
            let Some(wm_base_id) = slot.data.wm_base_id else {
                continue;
            };
            if !slot.is_alive(wm_base_id, ObjectKind::XdgWmBase) {
                continue;
            }
            if let Some((_, sent_at)) = slot.data.pending_ping {
                if !slot.data.unresponsive && now.duration_since(sent_at) >= UNRESPONSIVE_TIMEOUT {
                    slot.data.unresponsive = true;
                    events.push(CompositorWaylandEvent::ClientUnresponsive {
                        client_id: cid,
                        title,
                        pid: slot.pid,
                    });
                }
            } else if slot
                .data
                .last_ping
                .is_none_or(|t| now.duration_since(t) >= PING_INTERVAL)
            {
                let serial = self.shared.next_serial();
                slot.conn.send_xdg_wm_base_ping(wm_base_id, serial);
                slot.data.pending_ping = Some((serial, now));
                slot.data.last_ping = Some(now);
                let _ = slot.conn.flush();
            }
        }
        for ev in events {
            host.on_wayland_event(ev);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process_client<H: WaylandHost>(
        &mut self,
        cid: u32,
        readable: bool,
        writable: bool,
        hangup: bool,
        error: bool,
        host: &mut H,
        mut on_disconnect: impl FnMut(std::os::fd::BorrowedFd<'_>),
    ) {
        let mut disconnected = hangup || error;
        let mut abnormal = error;
        if let Some(slot) = self.clients.get_mut(&cid) {
            if writable
                && let Err(e) = slot.conn.flush()
                && matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                )
            {
                disconnected = true;
                abnormal = true;
            }
            if readable {
                match slot.conn.read_incoming() {
                    Ok(false) => disconnected = true,
                    Err(e) => {
                        disconnected = true;
                        abnormal = e.kind() == io::ErrorKind::ConnectionReset || error;
                    }
                    Ok(true) => {
                        let mut fds = std::mem::take(slot.conn.incoming_fds());
                        loop {
                            let bytes = slot.conn.incoming_bytes();
                            let Some(hdr) = PacketHeader::decode(bytes) else {
                                if bytes.len() >= 8
                                    && (u32::from_ne_bytes(bytes[4..8].try_into().unwrap()) >> 16)
                                        < 8
                                {
                                    disconnected = true;
                                    abnormal = true;
                                }
                                break;
                            };
                            let pkt: Vec<u8> = bytes.drain(0..hdr.size).collect();
                            let mut reader = WireReader::new(&pkt[8..], &mut fds);
                            let mut ctx = DispatchCtx {
                                shared: &mut self.shared,
                                data: &mut slot.data,
                            };
                            if let Err(err) = dispatch_packet(
                                &mut ctx,
                                cid,
                                hdr.object_id,
                                hdr.opcode,
                                &mut reader,
                                &mut slot.table,
                                &mut slot.conn,
                            ) {
                                trace!(cid, ?err, "Wayland dispatch error");
                            }
                        }
                        *slot.conn.incoming_fds() = fds;
                        if let Err(e) = slot.conn.flush()
                            && matches!(
                                e.kind(),
                                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                            )
                        {
                            disconnected = true;
                            abnormal = true;
                        }
                    }
                }
            }
        }
        if disconnected {
            if let Some(slot) = self.clients.remove(&cid) {
                on_disconnect(slot.conn.as_fd());
                let had_mapped = slot.data.primary_mapped_toplevel().is_some();
                self.cleanup_client(cid, slot, host, abnormal || had_mapped);
            }
        } else {
            self.flush_cancelled_sources();
            if self.shared.clipboard_dirty {
                self.shared.clipboard_dirty = false;
                self.broadcast_selection(false);
            }
            if self.shared.primary_dirty {
                self.shared.primary_dirty = false;
                self.broadcast_selection(true);
            }
            self.flush_toplevel_updates();
            self.flush_dnd_source_events();
            let rel = std::mem::take(&mut self.shared.immediate_releases);
            if !rel.is_empty() {
                self.release_buffers(rel);
            }
            self.flush_transfers();
            self.drain_events(host);
        }
    }

    fn flush_dnd_source_events(&mut self) {
        for (src_cid, src_id, mime) in self.shared.pending_dnd_target.drain(..) {
            if let (Some(sid), Some(slot)) = (src_id, self.clients.get_mut(&src_cid))
                && slot.is_alive(sid, ObjectKind::WlDataSource)
            {
                slot.conn.send_wl_data_source_target(sid, mime.as_deref());
                let _ = slot.conn.flush();
            }
        }
        for (src_cid, src_id, action) in self.shared.pending_dnd_action.drain(..) {
            if let (Some(sid), Some(slot)) = (src_id, self.clients.get_mut(&src_cid))
                && slot.is_alive(sid, ObjectKind::WlDataSource)
            {
                slot.conn.send_wl_data_source_action(sid, action);
                let _ = slot.conn.flush();
            }
        }
        for (src_cid, src_id) in self.shared.pending_dnd_finish.drain(..) {
            if let (Some(sid), Some(slot)) = (src_id, self.clients.get_mut(&src_cid))
                && slot.is_alive(sid, ObjectKind::WlDataSource)
            {
                slot.conn.send_wl_data_source_dnd_finished(sid);
                let _ = slot.conn.flush();
            }
        }
    }

    pub fn on_syncobj_ready<H: WaylandHost>(&mut self, key: WindowKey, host: &mut H) {
        self.tick_commits_for(key, false, host);
    }

    pub fn tick_pending_commits<H: WaylandHost>(&mut self, clear_fifo: bool, host: &mut H) {
        let now = Instant::now();
        let keys: Vec<WindowKey> = self
            .clients
            .iter()
            .flat_map(|(&cid, s)| {
                s.data
                    .surfaces
                    .iter()
                    .filter(|(_, sf)| {
                        !sf.commit_queue.is_empty()
                            || (clear_fifo && sf.fifo_barrier_active)
                            || sf
                                .fifo_set_at
                                .is_some_and(|t| now.duration_since(t) >= FIFO_SAFETY_TIMEOUT)
                            || matches!(
                                sf.commit_machine.state(),
                                SurfaceCommitState::WaitingSyncobj
                                    | SurfaceCommitState::WaitingFifo
                            )
                    })
                    .map(move |(&sid, _)| WindowKey::from_parts(cid, sid))
            })
            .collect();
        for key in keys {
            self.tick_commits_for(key, clear_fifo, host);
        }
    }

    fn tick_commits_for<H: WaylandHost>(&mut self, key: WindowKey, clear_fifo: bool, host: &mut H) {
        let (cid, sid) = key.parts();
        let now = Instant::now();
        if let Some(slot) = self.clients.get_mut(&cid) {
            if let Some(sf) = slot.data.surfaces.get_mut(&sid)
                && sf.fifo_barrier_active
                && (clear_fifo
                    || sf
                        .fifo_set_at
                        .is_some_and(|t| now.duration_since(t) >= FIFO_SAFETY_TIMEOUT))
            {
                sf.fifo_barrier_active = false;
                sf.fifo_set_at = None;
                let _ = sf
                    .commit_machine
                    .transition(SurfaceCommitEvent::RefreshCompleted, &SyncobjGuard(true));
            }
            let out_id = slot.table.outputs.first().map(|o| o.id);
            let mut any = false;
            while let Some(commit) = slot.data.surfaces.get_mut(&sid).and_then(|sf| {
                let fifo = sf.fifo_barrier_active;
                sf.commit_queue.pop_front_if(|c| {
                    !(c.wait_fifo_barrier && fifo)
                        && c.acquire_point
                            .as_ref()
                            .is_none_or(SyncobjPoint::is_signaled)
                        && c.target_presentation_time.is_none_or(|t| now >= t)
                })
            }) {
                if let Some(sf) = slot.data.surfaces.get_mut(&sid) {
                    match sf.commit_machine.state() {
                        SurfaceCommitState::WaitingSyncobj => {
                            let _ = sf.commit_machine.transition(
                                SurfaceCommitEvent::AcquireFenceSignaled,
                                &SyncobjGuard(true),
                            );
                        }
                        SurfaceCommitState::WaitingFifo if !sf.fifo_barrier_active => {
                            let _ = sf.commit_machine.transition(
                                SurfaceCommitEvent::RefreshCompleted,
                                &SyncobjGuard(true),
                            );
                        }
                        _ => {}
                    }
                }
                apply_commit_tree(
                    cid,
                    sid,
                    commit,
                    &mut slot.data,
                    &mut self.shared,
                    &mut slot.conn,
                    out_id,
                );
                any = true;
            }
            if let Some(sf) = slot.data.surfaces.get_mut(&sid)
                && sf.commit_queue.is_empty()
                && !sf.fifo_barrier_active
            {
                match sf.commit_machine.state() {
                    SurfaceCommitState::WaitingSyncobj => {
                        let _ = sf.commit_machine.transition(
                            SurfaceCommitEvent::AcquireFenceSignaled,
                            &SyncobjGuard(true),
                        );
                    }
                    SurfaceCommitState::WaitingFifo => {
                        let _ = sf
                            .commit_machine
                            .transition(SurfaceCommitEvent::RefreshCompleted, &SyncobjGuard(true));
                    }
                    _ => {}
                }
            }
            if any {
                let _ = slot.conn.flush();
            }
        }
        let rel = std::mem::take(&mut self.shared.immediate_releases);
        if !rel.is_empty() {
            self.release_buffers(rel);
        }
        self.drain_events(host);
    }

    pub fn set_internal_clipboard(&mut self, mime: &str, payload: PendingClipboardPayload) {
        let mut entries = HashMap::new();
        entries.insert(mime.to_string(), payload);
        if let Some(prev) = self.shared.clipboard.take()
            && let ClipboardOwner::Client {
                client_id,
                source_id,
                kind,
            } = prev.owner
            && let Some(slot) = self.clients.get_mut(&client_id)
            && slot.table.objects.contains_key(&source_id)
        {
            send_source_cancelled(&mut slot.conn, kind, source_id);
            let _ = slot.conn.flush();
        }
        self.shared.clipboard = Some(GlobalClipboard {
            owner: ClipboardOwner::Compositor { entries },
            mime_types: vec![mime.to_string()],
        });
        self.broadcast_selection(false);
    }

    fn broadcast_selection(&mut self, is_primary: bool) {
        let clip = if is_primary {
            self.shared.primary.clone()
        } else {
            self.shared.clipboard.clone()
        };
        let focused_cid = self.shared.focused_kbd.map(|k| k.parts().0);
        for (&cid, slot) in &mut self.clients {
            push_selection_to_all::<WlrDataControlProtocol>(
                &mut slot.conn,
                &mut slot.table,
                &mut slot.data,
                clip.as_ref(),
                is_primary,
            );
            push_selection_to_all::<ExtDataControlProtocol>(
                &mut slot.conn,
                &mut slot.table,
                &mut slot.data,
                clip.as_ref(),
                is_primary,
            );
            if Some(cid) == focused_cid {
                if is_primary {
                    push_selection_to_all::<PrimarySelectionProtocol>(
                        &mut slot.conn,
                        &mut slot.table,
                        &mut slot.data,
                        clip.as_ref(),
                        true,
                    );
                } else {
                    push_selection_to_all::<WaylandDataProtocol>(
                        &mut slot.conn,
                        &mut slot.table,
                        &mut slot.data,
                        clip.as_ref(),
                        false,
                    );
                }
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn flush_all(&mut self) {
        for slot in self.clients.values_mut() {
            let _ = slot.conn.flush();
        }
    }

    pub fn release_buffers(&mut self, triples: Vec<(u32, u32, u64)>) {
        let mut touched = HashSet::new();
        for (cid, bid, bgen) in triples {
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(bid, ObjectKind::WlBuffer)
                && slot.data.buffer_gens.get(&bid).copied() == Some(bgen)
                && matches!(
                    slot.data.buffers.get(&bid),
                    Some(BufferData::Shm { .. } | BufferData::DmaBuf { .. })
                )
            {
                slot.conn.send_wl_buffer_release(bid);
                touched.insert(cid);
            }
        }
        for cid in touched {
            if let Some(slot) = self.clients.get_mut(&cid) {
                let _ = slot.conn.flush();
            }
        }
    }

    pub fn signal_syncobj_releases(&mut self) {
        for pt in self.shared.active_release_points.drain(..) {
            pt.signal();
        }
    }

    pub fn configure_window(&mut self, key: WindowKey, w: i32, h: i32, resizing: bool) {
        let (cid, sid) = key.parts();
        let serial = self.shared.next_serial();
        let mut states = Vec::with_capacity(12);
        if resizing {
            states.extend_from_slice(&3u32.to_ne_bytes());
        }
        if self.shared.focused_kbd == Some(key) {
            states.extend_from_slice(&4u32.to_ne_bytes());
        }
        if self
            .shared
            .toplevels
            .get(&key)
            .is_some_and(|s| s.fullscreen)
        {
            states.extend_from_slice(&2u32.to_ne_bytes());
        }
        if let Some(slot) = self.clients.get_mut(&cid)
            && let Some(sf) = slot.data.surfaces.get(&sid)
            && let (Some(top), Some(xdg)) = (sf.toplevel_id, sf.xdg_surface_id)
            && slot.is_alive(top, ObjectKind::XdgToplevel)
            && slot.is_alive(xdg, ObjectKind::XdgSurface)
        {
            slot.conn.send_xdg_toplevel_configure(top, w, h, &states);
            slot.conn.send_xdg_surface_configure(xdg, serial);
            let _ = slot.conn.flush();
        }
    }

    pub fn configure_layer(&mut self, key: WindowKey, w: u32, h: u32) {
        let (cid, sid) = key.parts();
        let serial = self.shared.next_serial();
        if let Some(slot) = self.clients.get_mut(&cid)
            && let Some(sf) = slot.data.surfaces.get(&sid)
            && let Some(ref ls) = sf.layer_state
            && slot.is_alive(ls.layer_surface_id, ObjectKind::ZwlrLayerSurfaceV1)
        {
            slot.conn
                .send_zwlr_layer_surface_v1_configure(ls.layer_surface_id, serial, w, h);
            let _ = slot.conn.flush();
        }
    }

    pub fn close_window(&mut self, key: WindowKey) {
        let (cid, sid) = key.parts();
        if let Some(slot) = self.clients.get_mut(&cid)
            && let Some(sf) = slot.data.surfaces.get(&sid)
        {
            if let Some(top) = sf.toplevel_id
                && slot.is_alive(top, ObjectKind::XdgToplevel)
            {
                slot.conn.send_xdg_toplevel_close(top);
            } else if let Some(ref ls) = sf.layer_state
                && slot.is_alive(ls.layer_surface_id, ObjectKind::ZwlrLayerSurfaceV1)
            {
                slot.conn
                    .send_zwlr_layer_surface_v1_closed(ls.layer_surface_id);
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn dismiss_popup(&mut self, key: WindowKey) {
        let (cid, sid) = key.parts();
        let Some(slot) = self.clients.get_mut(&cid) else {
            return;
        };
        let mut order = Vec::new();
        collect_popups_postorder(&slot.data.surfaces, sid, &mut order);
        for target in order {
            if let Some(sf) = slot.data.surfaces.get(&target)
                && let Some(ref p) = sf.popup
                && slot.is_alive(p.xdg_popup_id, ObjectKind::XdgPopup)
            {
                slot.conn.send_xdg_popup_popup_done(p.xdg_popup_id);
            }
        }
        let _ = slot.conn.flush();
    }

    pub fn sync_modifiers(&mut self, mods: ModifierValues) {
        if self.shared.mods == mods {
            return;
        }
        self.shared.mods = mods;
        let Some(key) = self.shared.focused_kbd else {
            return;
        };
        let (cid, sid) = key.parts();
        let serial = self.shared.next_serial();
        if let Some(slot) = self.clients.get_mut(&cid)
            && slot.is_alive(sid, ObjectKind::WlSurface)
        {
            for kbd in &slot.table.keyboards {
                slot.conn.send_wl_keyboard_modifiers(
                    kbd.id,
                    serial,
                    mods.depressed,
                    mods.latched,
                    mods.locked,
                    mods.group,
                );
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn set_keyboard_focus(&mut self, target: Option<WindowKey>) {
        if self.shared.focused_kbd == target {
            return;
        }
        let serial = self.shared.next_serial();
        let prev_key = self.shared.focused_kbd;
        if let Some(prev) = prev_key {
            self.clear_pointer_constraint_for(Some(prev));
            let (cid, sid) = prev.parts();
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(sid, ObjectKind::WlSurface)
            {
                for kbd in &slot.table.keyboards {
                    slot.conn.send_wl_keyboard_leave(kbd.id, serial, sid);
                }
                for (&inh, (owner, active)) in &mut slot.data.shortcut_inhibitors {
                    if *owner == sid
                        && *active
                        && matches!(
                            slot.table.objects.get(&inh),
                            Some(&(ObjectKind::ZwpKeyboardShortcutsInhibitorV1, _))
                        )
                    {
                        *active = false;
                        slot.conn
                            .send_zwp_keyboard_shortcuts_inhibitor_v1_inactive(inh);
                    }
                }
                if let Some(sf) = slot.data.surfaces.get(&sid)
                    && let (Some(top), Some(xdg)) = (sf.toplevel_id, sf.xdg_surface_id)
                    && slot.is_alive(top, ObjectKind::XdgToplevel)
                    && slot.is_alive(xdg, ObjectKind::XdgSurface)
                {
                    let mut st = Vec::with_capacity(4);
                    if self
                        .shared
                        .toplevels
                        .get(&prev)
                        .is_some_and(|s| s.fullscreen)
                    {
                        st.extend_from_slice(&2u32.to_ne_bytes());
                    }
                    slot.conn.send_xdg_toplevel_configure(top, 0, 0, &st);
                    slot.conn.send_xdg_surface_configure(xdg, serial);
                }
                let _ = slot.conn.flush();
            }
            if let Some(s) = self.shared.toplevels.get_mut(&prev) {
                s.activated = false;
            }
            self.broadcast_toplevel_update(prev);
        }
        self.shared.focused_kbd = target;
        self.shared.shortcuts_inhibited = false;
        let Some(next) = target else { return };
        let (cid, sid) = next.parts();
        let mods = self.shared.mods;
        let (clip, prim) = (self.shared.clipboard.clone(), self.shared.primary.clone());
        if let Some(slot) = self.clients.get_mut(&cid)
            && slot.is_alive(sid, ObjectKind::WlSurface)
        {
            if let Some(sf) = slot.data.surfaces.get(&sid)
                && let (Some(top), Some(xdg)) = (sf.toplevel_id, sf.xdg_surface_id)
                && slot.is_alive(top, ObjectKind::XdgToplevel)
                && slot.is_alive(xdg, ObjectKind::XdgSurface)
            {
                let mut st = Vec::with_capacity(8);
                st.extend_from_slice(&4u32.to_ne_bytes());
                if self
                    .shared
                    .toplevels
                    .get(&next)
                    .is_some_and(|s| s.fullscreen)
                {
                    st.extend_from_slice(&2u32.to_ne_bytes());
                }
                slot.conn.send_xdg_toplevel_configure(top, 0, 0, &st);
                slot.conn.send_xdg_surface_configure(xdg, serial);
            }
            for kbd in &slot.table.keyboards {
                slot.conn.send_wl_keyboard_enter(kbd.id, serial, sid, &[]);
                slot.conn.send_wl_keyboard_modifiers(
                    kbd.id,
                    serial,
                    mods.depressed,
                    mods.latched,
                    mods.locked,
                    mods.group,
                );
            }
            for (&inh, (owner, active)) in &mut slot.data.shortcut_inhibitors {
                if *owner == sid
                    && matches!(
                        slot.table.objects.get(&inh),
                        Some(&(ObjectKind::ZwpKeyboardShortcutsInhibitorV1, _))
                    )
                {
                    *active = true;
                    self.shared.shortcuts_inhibited = true;
                    slot.conn
                        .send_zwp_keyboard_shortcuts_inhibitor_v1_active(inh);
                }
            }
            push_selection_to_all::<WaylandDataProtocol>(
                &mut slot.conn,
                &mut slot.table,
                &mut slot.data,
                clip.as_ref(),
                false,
            );
            push_selection_to_all::<PrimarySelectionProtocol>(
                &mut slot.conn,
                &mut slot.table,
                &mut slot.data,
                prim.as_ref(),
                true,
            );
            let _ = slot.conn.flush();
        }
        if let Some(s) = self.shared.toplevels.get_mut(&next) {
            s.activated = true;
        }
        self.broadcast_toplevel_update(next);
    }

    pub fn update_pointer(&mut self, target: Option<WindowKey>, local: Vec2) {
        let serial = self.shared.next_serial();
        let ms = self.shared.elapsed_ms();
        let (fx, fy) = ((local.x * 256.0) as i32, (local.y * 256.0) as i32);

        if self.shared.drag_session.is_some() {
            self.update_dnd_pointer(target, serial, ms, fx, fy);
            return;
        }

        // Per `zwp_pointer_constraints_v1`: while pointer lock is active, never send
        // `wl_pointer::motion` or break the lock via hit-testing.
        if matches!(
            self.shared.pointer_constraint,
            PointerConstraintState::Locked(_)
        ) {
            return;
        }

        if self.shared.focused_ptr != target {
            if let Some(prev) = self.shared.focused_ptr {
                let (cid, sid) = prev.parts();
                if let Some(slot) = self.clients.get_mut(&cid)
                    && slot.is_alive(sid, ObjectKind::WlSurface)
                {
                    for (&lid, (owner, active)) in &mut slot.data.locked_pointers {
                        if *owner == sid
                            && *active
                            && matches!(
                                slot.table.objects.get(&lid),
                                Some(&(ObjectKind::ZwpLockedPointerV1, _))
                            )
                        {
                            *active = false;
                            slot.conn.send_zwp_locked_pointer_v1_unlocked(lid);
                        }
                    }
                    for (&cp, (owner, active)) in &mut slot.data.confined_pointers {
                        if *owner == sid
                            && *active
                            && matches!(
                                slot.table.objects.get(&cp),
                                Some(&(ObjectKind::ZwpConfinedPointerV1, _))
                            )
                        {
                            *active = false;
                            slot.conn.send_zwp_confined_pointer_v1_unconfined(cp);
                        }
                    }
                    for ptr in &slot.table.pointers {
                        slot.conn.send_wl_pointer_leave(ptr.id, serial, sid);
                        if ptr.version >= 5 {
                            slot.conn.send_wl_pointer_frame(ptr.id);
                        }
                    }
                    let _ = slot.conn.flush();
                }
            }
            self.shared.focused_ptr = target;
            self.shared.pointer_constraint = PointerConstraintState::None;
            self.shared.sync_cursor_visibility();
            if let Some(next) = target {
                let (cid, sid) = next.parts();
                let activated = self.shared.user_activated.contains(&next);
                if let Some(slot) = self.clients.get_mut(&cid)
                    && slot.is_alive(sid, ObjectKind::WlSurface)
                {
                    for ptr in &slot.table.pointers {
                        slot.conn.send_wl_pointer_enter(ptr.id, serial, sid, fx, fy);
                        if ptr.version >= 5 {
                            slot.conn.send_wl_pointer_frame(ptr.id);
                        }
                    }
                    if activated {
                        for (&lid, (owner, active)) in &mut slot.data.locked_pointers {
                            if *owner == sid
                                && matches!(
                                    slot.table.objects.get(&lid),
                                    Some(&(ObjectKind::ZwpLockedPointerV1, _))
                                )
                            {
                                *active = true;
                                self.shared.pointer_constraint =
                                    PointerConstraintState::Locked(next);
                                slot.conn.send_zwp_locked_pointer_v1_locked(lid);
                                break;
                            }
                        }
                    }
                    if self.shared.pointer_constraint == PointerConstraintState::None {
                        for (&cp, (owner, active)) in &mut slot.data.confined_pointers {
                            if *owner == sid
                                && matches!(
                                    slot.table.objects.get(&cp),
                                    Some(&(ObjectKind::ZwpConfinedPointerV1, _))
                                )
                            {
                                *active = true;
                                self.shared.pointer_constraint =
                                    PointerConstraintState::Confined(next);
                                slot.conn.send_zwp_confined_pointer_v1_confined(cp);
                                break;
                            }
                        }
                    }
                    let _ = slot.conn.flush();
                }
            }
            return;
        }
        if let Some(key) = target {
            let (cid, sid) = key.parts();
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(sid, ObjectKind::WlSurface)
            {
                for ptr in &slot.table.pointers {
                    slot.conn.send_wl_pointer_motion(ptr.id, ms, fx, fy);
                    if ptr.version >= 5 {
                        slot.conn.send_wl_pointer_frame(ptr.id);
                    }
                }
                let _ = slot.conn.flush();
            }
        }
    }

    fn update_dnd_pointer(
        &mut self,
        target: Option<WindowKey>,
        serial: u32,
        ms: u32,
        fx: i32,
        fy: i32,
    ) {
        let Some(mut drag) = self.shared.drag_session.take() else {
            return;
        };
        let next = target.map(WindowKey::parts);
        let prev = drag.current_target_client.zip(drag.current_target_surface);

        if prev != next {
            if let Some((pcid, _)) = prev
                && let Some(slot) = self.clients.get_mut(&pcid)
            {
                for dev in &slot.table.data_devices {
                    slot.conn.send_wl_data_device_leave(dev.id);
                }
                let _ = slot.conn.flush();
            }
            drag.active_offer_ids.clear();
            drag.accepted_mime = None;
            drag.chosen_action = 0;

            if let Some((ncid, nsid)) = next
                && let Some(slot) = self.clients.get_mut(&ncid)
                && slot.is_alive(nsid, ObjectKind::WlSurface)
            {
                let dev_ids: Vec<(u32, u32)> = slot
                    .table
                    .data_devices
                    .iter()
                    .map(|d| (d.id, d.version))
                    .collect();
                let default_action = if drag.source_actions & 1 != 0 {
                    1
                } else if drag.source_actions & 2 != 0 {
                    2
                } else {
                    1
                };
                for (dev_id, dev_ver) in dev_ids {
                    let oid = slot.table.allocate_server_id();
                    slot.table
                        .insert_object(oid, ObjectKind::WlDataOffer, dev_ver);
                    if let Some(src_id) = drag.source_id {
                        slot.data.data_offers.insert(
                            oid,
                            ClipboardOwner::Client {
                                client_id: drag.source_client_id,
                                source_id: src_id,
                                kind: SourceKind::WaylandData,
                            },
                        );
                    }
                    slot.conn.send_wl_data_device_data_offer(dev_id, oid);
                    for mime in &drag.mime_types {
                        slot.conn.send_wl_data_offer_offer(oid, mime);
                    }
                    if dev_ver >= 3 {
                        slot.conn
                            .send_wl_data_offer_source_actions(oid, drag.source_actions.max(1 | 2));
                        slot.conn.send_wl_data_offer_action(oid, default_action);
                    }
                    slot.conn
                        .send_wl_data_device_enter(dev_id, serial, nsid, fx, fy, Some(oid));
                    drag.active_offer_ids.push((ncid, oid));
                }
                let _ = slot.conn.flush();
                drag.current_target_client = Some(ncid);
                drag.current_target_surface = Some(nsid);
                drag.chosen_action = default_action;
                if let Some(sid) = drag.source_id {
                    self.shared.pending_dnd_action.push((
                        drag.source_client_id,
                        Some(sid),
                        default_action,
                    ));
                }
            } else {
                drag.current_target_client = None;
                drag.current_target_surface = None;
            }
        } else if let Some((cid, _)) = next
            && let Some(slot) = self.clients.get_mut(&cid)
        {
            for dev in &slot.table.data_devices {
                slot.conn.send_wl_data_device_motion(dev.id, ms, fx, fy);
            }
            let _ = slot.conn.flush();
        }
        self.shared.drag_session = Some(drag);
        self.flush_dnd_source_events();
    }

    pub fn finish_drag(&mut self) {
        let Some(drag) = self.shared.drag_session.take() else {
            return;
        };
        let accepted = drag.accepted_mime.is_some();
        if let Some(tcid) = drag.current_target_client
            && let Some(slot) = self.clients.get_mut(&tcid)
        {
            for dev in &slot.table.data_devices {
                if accepted {
                    slot.conn.send_wl_data_device_drop(dev.id);
                } else {
                    slot.conn.send_wl_data_device_leave(dev.id);
                }
            }
            let _ = slot.conn.flush();
        }
        if let Some(sid) = drag.source_id
            && let Some(slot) = self.clients.get_mut(&drag.source_client_id)
            && slot.is_alive(sid, ObjectKind::WlDataSource)
        {
            if accepted {
                slot.conn.send_wl_data_source_dnd_drop_performed(sid);
            } else {
                slot.conn.send_wl_data_source_cancelled(sid);
            }
            let _ = slot.conn.flush();
        }
        let _ = (drag.origin_client_id, drag.origin_surface_id);
    }

    pub fn send_relative_motion(&mut self, dx: f32, dy: f32) {
        let Some(key) = self.shared.focused_ptr else {
            return;
        };
        let (cid, sid) = key.parts();
        let us = self.shared.start.elapsed().as_micros() as u64;
        let (fx, fy) = ((dx * 256.0) as i32, (dy * 256.0) as i32);
        if let Some(slot) = self.clients.get_mut(&cid)
            && slot.is_alive(sid, ObjectKind::WlSurface)
            && !slot.table.relative_pointers.is_empty()
        {
            for rp in &slot.table.relative_pointers {
                slot.conn.send_zwp_relative_pointer_v1_relative_motion(
                    rp.id,
                    (us >> 32) as u32,
                    us as u32,
                    fx,
                    fy,
                    fx,
                    fy,
                );
            }
            for ptr in &slot.table.pointers {
                if ptr.version >= 5 {
                    slot.conn.send_wl_pointer_frame(ptr.id);
                }
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn send_pointer_button(&mut self, target: Option<WindowKey>, button: u32, pressed: bool) {
        let Some(key) = target.or(self.shared.focused_ptr) else {
            if !pressed && self.shared.drag_session.is_some() {
                self.finish_drag();
            }
            return;
        };
        if pressed {
            self.mark_user_activation(key);
        } else if self.shared.drag_session.is_some() {
            self.finish_drag();
            return;
        }
        let (cid, sid) = key.parts();
        let (serial, ms) = (self.shared.next_serial(), self.shared.elapsed_ms());
        if let Some(slot) = self.clients.get_mut(&cid)
            && slot.is_alive(sid, ObjectKind::WlSurface)
        {
            for ptr in &slot.table.pointers {
                slot.conn
                    .send_wl_pointer_button(ptr.id, serial, ms, button, u32::from(pressed));
                if ptr.version >= 5 {
                    slot.conn.send_wl_pointer_frame(ptr.id);
                }
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn send_pointer_axis(&mut self, vertical: f32, horizontal: f32) {
        let candidates = [
            match self.shared.pointer_constraint {
                PointerConstraintState::Locked(lk) => Some(lk),
                _ => None,
            },
            self.shared.focused_ptr,
            self.shared.focused_kbd,
        ];
        let Some(key) = candidates.into_iter().flatten().find(|k| {
            let (cid, sid) = k.parts();
            self.clients.get(&cid).is_some_and(|slot| {
                slot.is_alive(sid, ObjectKind::WlSurface) && !slot.table.pointers.is_empty()
            })
        }) else {
            return;
        };
        let (cid, _sid) = key.parts();
        let ms = self.shared.elapsed_ms();
        if let Some(slot) = self.clients.get_mut(&cid) {
            debug!(
                cid,
                vertical,
                horizontal,
                ptrs = slot.table.pointers.len(),
                "wl_pointer axis"
            );
            for ptr in &slot.table.pointers {
                if ptr.version >= 5 {
                    slot.conn.send_wl_pointer_axis_source(ptr.id, 0);
                }
                for (axis_id, delta) in [(0u32, vertical), (1u32, horizontal)] {
                    if delta == 0.0 {
                        continue;
                    }
                    let mut steps = (delta / 15.0).round() as i32;
                    if steps == 0 {
                        steps = if delta > 0.0 { 1 } else { -1 };
                    }
                    let mut v120 = ((delta / 15.0) * 120.0).round() as i32;
                    if v120 == 0 {
                        v120 = if delta > 0.0 { 120 } else { -120 };
                    }
                    if ptr.version >= 9 {
                        slot.conn
                            .send_wl_pointer_axis_relative_direction(ptr.id, axis_id, 0);
                    }
                    if ptr.version >= 8 {
                        slot.conn
                            .send_wl_pointer_axis_value120(ptr.id, axis_id, v120);
                    } else if ptr.version >= 5 {
                        slot.conn
                            .send_wl_pointer_axis_discrete(ptr.id, axis_id, steps);
                    }
                    slot.conn
                        .send_wl_pointer_axis(ptr.id, ms, axis_id, (delta * 256.0) as i32);
                }
                if ptr.version >= 5 {
                    slot.conn.send_wl_pointer_frame(ptr.id);
                }
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn send_key(
        &mut self,
        scancode: u32,
        pressed: bool,
        mods: ModifierValues,
        mods_changed: bool,
    ) {
        self.shared.mods = mods;
        let Some(key) = self.shared.focused_kbd else {
            return;
        };
        if pressed {
            self.mark_user_activation(key);
        }
        let (cid, sid) = key.parts();
        let (serial, mserial, ms) = (
            self.shared.next_serial(),
            self.shared.next_serial(),
            self.shared.elapsed_ms(),
        );
        if let Some(slot) = self.clients.get_mut(&cid)
            && slot.is_alive(sid, ObjectKind::WlSurface)
        {
            for kbd in &slot.table.keyboards {
                slot.conn
                    .send_wl_keyboard_key(kbd.id, serial, ms, scancode, u32::from(pressed));
                if mods_changed {
                    slot.conn.send_wl_keyboard_modifiers(
                        kbd.id,
                        mserial,
                        mods.depressed,
                        mods.latched,
                        mods.locked,
                        mods.group,
                    );
                }
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn notify_workspace_changed(&mut self, active: u8) {
        self.shared.active_workspace = active;
        for slot in self.clients.values_mut() {
            if slot.table.workspace_managers.is_empty() {
                continue;
            }
            for ws in 1..=5u8 {
                if let Some(&hid) = slot.data.ext_workspaces.get(&ws)
                    && slot.is_alive(hid, ObjectKind::ExtWorkspaceHandleV1)
                {
                    slot.conn
                        .send_ext_workspace_handle_v1_state(hid, u32::from(ws == active));
                }
            }
            for mgr in &slot.table.workspace_managers {
                slot.conn.send_ext_workspace_manager_v1_done(mgr.id);
            }
            let _ = slot.conn.flush();
        }
    }

    pub fn complete_frame_callbacks(&mut self, refresh_ns: u32, seq: u64) {
        let ms = self.shared.elapsed_ms();
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let mut touched = HashSet::new();
        for (cid, cb) in self.shared.frame_callbacks.drain(..) {
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(cb, ObjectKind::WlCallback)
            {
                slot.conn.send_wl_callback_done(cb, ms);
                slot.table.remove_object(cb);
                touched.insert(cid);
            }
        }
        for (cid, fb) in self.shared.latched_feedbacks.drain(..) {
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(fb, ObjectKind::WpPresentationFeedback)
            {
                if let Some(out) = slot.table.outputs.first() {
                    slot.conn
                        .send_wp_presentation_feedback_sync_output(fb, out.id);
                }
                slot.conn.send_wp_presentation_feedback_presented(
                    fb,
                    (ts.tv_sec as u64 >> 32) as u32,
                    ts.tv_sec as u32,
                    ts.tv_nsec as u32,
                    refresh_ns,
                    (seq >> 32) as u32,
                    seq as u32,
                    0x7,
                );
                slot.table.remove_object(fb);
                touched.insert(cid);
            }
        }
        for (cid, fb) in self.shared.discarded_feedbacks.drain(..) {
            if let Some(slot) = self.clients.get_mut(&cid)
                && slot.is_alive(fb, ObjectKind::WpPresentationFeedback)
            {
                slot.conn.send_wp_presentation_feedback_discarded(fb);
                slot.table.remove_object(fb);
                touched.insert(cid);
            }
        }
        for cid in touched {
            if let Some(slot) = self.clients.get_mut(&cid) {
                let _ = slot.conn.flush();
            }
        }
    }

    pub fn take_pending_screencopy(&mut self) -> Vec<ScreencopyRequest> {
        std::mem::take(&mut self.shared.pending_screencopy)
    }
    pub fn finish_screencopy(&mut self, req: ScreencopyRequest, rgba: &[u8]) {
        let map_len = (req.height as usize).saturating_mul(req.stride as usize);
        let mapped = map_rw(req.fd.as_fd(), req.offset.max(0) as u64, map_len);
        let Some(slot) = self.clients.get_mut(&req.client_id) else {
            return;
        };
        if !slot.is_alive(req.frame_id, ObjectKind::ZwlrScreencopyFrameV1) {
            return;
        }
        let Ok((ptr, len, off)) = mapped else {
            slot.conn.send_zwlr_screencopy_frame_v1_failed(req.frame_id);
            slot.table.remove_object(req.frame_id);
            let _ = slot.conn.flush();
            return;
        };
        unsafe {
            let dst = std::slice::from_raw_parts_mut(ptr.cast::<u8>().add(off), map_len);
            let row_bytes = req.width as usize * 4;
            let swap_rb =
                req.format == WL_SHM_FORMAT_ARGB8888 || req.format == WL_SHM_FORMAT_XRGB8888;
            for (src_row, dst_row) in rgba
                .chunks_exact(row_bytes)
                .zip(dst.chunks_mut(req.stride as usize))
            {
                if swap_rb {
                    let (sp, _) = src_row.as_chunks::<4>();
                    let (dp, _) = dst_row.as_chunks_mut::<4>();
                    for (&[r, g, b, a], o) in sp.iter().zip(dp.iter_mut()) {
                        *o = [b, g, r, a];
                    }
                } else {
                    let n = src_row.len().min(dst_row.len());
                    dst_row[..n].copy_from_slice(&src_row[..n]);
                }
            }
            let _ = munmap(ptr, len);
        }
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        slot.conn
            .send_zwlr_screencopy_frame_v1_flags(req.frame_id, 0);
        slot.conn.send_zwlr_screencopy_frame_v1_ready(
            req.frame_id,
            (ts.tv_sec as u64 >> 32) as u32,
            ts.tv_sec as u32,
            ts.tv_nsec as u32,
        );
        slot.table.remove_object(req.frame_id);
        let _ = slot.conn.flush();
    }

    fn flush_transfers(&mut self) {
        for (owner, mime, pipe_fd) in self.shared.pending_transfers.drain(..) {
            match owner {
                ClipboardOwner::Client {
                    client_id,
                    source_id,
                    kind,
                } => {
                    let expected = match kind {
                        SourceKind::WaylandData => ObjectKind::WlDataSource,
                        SourceKind::WlrDataControl => ObjectKind::ZwlrDataControlSourceV1,
                        SourceKind::ExtDataControl => ObjectKind::ExtDataControlSourceV1,
                        SourceKind::PrimarySelection => ObjectKind::ZwpPrimarySelectionSourceV1,
                    };
                    if let Some(slot) = self.clients.get_mut(&client_id)
                        && slot.is_alive(source_id, expected)
                        && slot.data.data_sources.contains_key(&source_id)
                    {
                        send_source_request(
                            &mut slot.conn,
                            kind,
                            source_id,
                            &mime,
                            pipe_fd.as_fd(),
                        );
                        let _ = slot.conn.flush();
                    }
                }
                ClipboardOwner::Compositor { entries } => {
                    if let Some(pending) = entries.get(&mime).cloned() {
                        std::thread::spawn(move || {
                            if let Some(bytes) = pending.wait_bytes() {
                                let mut f = std::fs::File::from(pipe_fd);
                                let _ = f.write_all(&bytes);
                            }
                        });
                    }
                }
            }
        }
    }

    fn drain_events<H: WaylandHost>(&mut self, host: &mut H) {
        for ev in std::mem::take(&mut self.shared.pending_events) {
            self.sync_foreign_toplevels(&ev);
            host.on_wayland_event(ev);
        }
    }

    fn sync_foreign_toplevels(&mut self, ev: &CompositorWaylandEvent) {
        match ev {
            CompositorWaylandEvent::WindowMapped { key, title, app_id } => {
                let summary = ToplevelSummary {
                    id: *key,
                    title: title.clone(),
                    app_id: app_id.clone(),
                    activated: self.shared.focused_kbd == Some(*key),
                    fullscreen: false,
                    on_active_workspace: true,
                };
                self.shared.toplevels.insert(*key, summary.clone());
                for slot in self.clients.values_mut() {
                    if let Some(m) = WlrForeignToplevelProtocol::manager(&slot.table) {
                        announce_toplevel::<WlrForeignToplevelProtocol>(
                            &mut slot.conn,
                            &mut slot.table,
                            &mut slot.data,
                            m,
                            &summary,
                        );
                    }
                    if let Some(m) = ExtForeignToplevelProtocol::manager(&slot.table) {
                        announce_toplevel::<ExtForeignToplevelProtocol>(
                            &mut slot.conn,
                            &mut slot.table,
                            &mut slot.data,
                            m,
                            &summary,
                        );
                    }
                    let _ = slot.conn.flush();
                }
            }
            CompositorWaylandEvent::WindowUnmapped(key) => {
                self.shared.toplevels.remove(key);
                for slot in self.clients.values_mut() {
                    close_toplevel::<WlrForeignToplevelProtocol>(
                        &mut slot.conn,
                        &mut slot.data,
                        key.0,
                    );
                    close_toplevel::<ExtForeignToplevelProtocol>(
                        &mut slot.conn,
                        &mut slot.data,
                        key.0,
                    );
                    let _ = slot.conn.flush();
                }
            }
            _ => {}
        }
    }

    fn cleanup_client<H: WaylandHost>(
        &mut self,
        cid: u32,
        slot: ClientSlot,
        host: &mut H,
        crashed: bool,
    ) {
        self.shared.global_shortcuts.remove_client(cid);
        if self
            .shared
            .drag_session
            .as_ref()
            .is_some_and(|d| d.source_client_id == cid || d.current_target_client == Some(cid))
        {
            self.shared.drag_session = None;
        }
        let crashed_top = crashed
            .then(|| slot.data.primary_mapped_toplevel())
            .flatten();
        if self
            .shared
            .active_cursor_surface
            .is_some_and(|k| k.parts().0 == cid)
        {
            self.shared.active_cursor_surface = None;
        }
        self.shared
            .window_cursor_hidden
            .retain(|k, _| k.parts().0 != cid);
        self.shared.user_activated.retain(|k| k.parts().0 != cid);
        self.shared.pending_locks.retain(|k| k.parts().0 != cid);
        for (&sid, sf) in &slot.data.surfaces {
            let key = WindowKey::from_parts(cid, sid);
            self.shared.positions.remove(&key);
            self.shared.toplevels.remove(&key);
            if sf.mapped {
                if self.shared.focused_kbd == Some(key) {
                    self.shared.focused_kbd = None;
                }
                if self.shared.focused_ptr == Some(key) {
                    self.shared.focused_ptr = None;
                    self.shared.pointer_constraint = PointerConstraintState::None;
                    self.shared.cursor_hidden = false;
                    host.on_wayland_event(CompositorWaylandEvent::PointerConstraintChanged(
                        PointerConstraintState::None,
                    ));
                    host.on_wayland_event(CompositorWaylandEvent::CursorVisibilityChanged(true));
                }
                let ev = match sf.role {
                    SurfaceRole::Popup => CompositorWaylandEvent::PopupUnmapped(key),
                    SurfaceRole::Subsurface => CompositorWaylandEvent::SubsurfaceUnmapped(key),
                    SurfaceRole::Layer => CompositorWaylandEvent::LayerUnmapped(key),
                    _ => CompositorWaylandEvent::WindowUnmapped(key),
                };
                self.sync_foreign_toplevels(&ev);
                host.on_wayland_event(ev);
            }
        }
        if let Some((title, app_id)) = crashed_top {
            warn!(cid, pid = ?slot.pid, %title, %app_id, "Wayland client crashed/disconnected abnormally");
            host.on_wayland_event(CompositorWaylandEvent::ClientCrashed {
                client_id: cid,
                title,
                app_id,
                pid: slot.pid,
            });
        }
        host.on_wayland_event(CompositorWaylandEvent::ClientDisconnected(cid));
        self.shared.exported.retain(|_, k| k.parts().0 != cid);
        self.shared.screencopy_regions.retain(|&(o, _), _| o != cid);
        self.shared
            .pending_screencopy
            .retain(|r| r.client_id != cid);
        self.shared.immediate_releases.retain(|&(o, _, _)| o != cid);
        if let Some(ref c) = self.shared.clipboard
            && matches!(c.owner, ClipboardOwner::Client { client_id: o, .. } if o == cid)
        {
            self.shared.clipboard = None;
            self.broadcast_selection(false);
        }
        if let Some(ref p) = self.shared.primary
            && matches!(p.owner, ClipboardOwner::Client { client_id: o, .. } if o == cid)
        {
            self.shared.primary = None;
            self.broadcast_selection(true);
        }
    }
}

pub(crate) fn collect_popups_postorder(
    surfaces: &HashMap<u32, SurfaceState>,
    root: u32,
    out: &mut Vec<u32>,
) {
    let children: Vec<u32> = surfaces
        .iter()
        .filter_map(|(&sid, sf)| {
            sf.popup
                .as_ref()
                .and_then(|p| (p.parent_surface_id == root && sid != root).then_some(sid))
        })
        .collect();
    for ch in children {
        if !out.contains(&ch) {
            collect_popups_postorder(surfaces, ch, out);
        }
    }
    if surfaces.get(&root).is_some_and(|sf| sf.popup.is_some()) && !out.contains(&root) {
        out.push(root);
    }
}

pub(crate) fn unmap_child_popups(
    cid: u32,
    surfaces: &mut HashMap<u32, SurfaceState>,
    parent: u32,
    shared: &mut SharedState,
) {
    let mut order = Vec::new();
    collect_popups_postorder(surfaces, parent, &mut order);
    for pid in order {
        if pid == parent {
            continue;
        }
        if let Some(sf) = surfaces.get_mut(&pid)
            && sf.mapped
        {
            sf.mapped = false;
            shared
                .pending_events
                .push(CompositorWaylandEvent::PopupUnmapped(
                    WindowKey::from_parts(cid, pid),
                ));
        }
    }
}

pub(crate) fn is_effectively_synced(surfaces: &HashMap<u32, SurfaceState>, mut sid: u32) -> bool {
    for _ in 0..16 {
        let Some(sf) = surfaces.get(&sid) else {
            return false;
        };
        let Some(ref sub) = sf.subsurface else {
            return false;
        };
        if sub.synchronized {
            return true;
        }
        if sub.parent_surface_id == sid {
            return false;
        }
        sid = sub.parent_surface_id;
    }
    false
}

pub(crate) fn apply_commit_tree(
    cid: u32,
    sid: u32,
    commit: PendingCommit,
    data: &mut ClientProtocolData,
    shared: &mut SharedState,
    conn: &mut ClientConnection,
    out_id: Option<u32>,
) {
    if let Some(sf) = data.surfaces.get_mut(&sid) {
        apply_single_commit(
            cid,
            sid,
            sf,
            commit,
            &mut data.buffers,
            &data.buffer_gens,
            shared,
            conn,
            out_id,
        );
    }
    flush_synced_children(cid, sid, data, shared, conn, out_id, 0);
}

fn flush_synced_children(
    cid: u32,
    parent: u32,
    data: &mut ClientProtocolData,
    shared: &mut SharedState,
    conn: &mut ClientConnection,
    out_id: Option<u32>,
    depth: u8,
) {
    if depth >= 16 {
        return;
    }
    let children: Vec<u32> = data
        .surfaces
        .iter()
        .filter_map(|(&id, sf)| {
            sf.subsurface
                .as_ref()
                .and_then(|s| (s.parent_surface_id == parent && id != parent).then_some(id))
        })
        .collect();
    for ch in children {
        let mut pos_only = false;
        let cached: Vec<PendingCommit> = if let Some(sf) = data.surfaces.get_mut(&ch) {
            if let Some(ref mut sub) = sf.subsurface
                && let Some(np) = sub.pending_position.take()
                && sub.position != np
            {
                sub.position = np;
                if sf.synchronized_cached_commits.is_empty() && sf.mapped {
                    pos_only = true;
                }
            }
            if sf.subsurface.as_ref().is_some_and(|s| s.synchronized)
                && !sf.synchronized_cached_commits.is_empty()
            {
                let _ = sf
                    .commit_machine
                    .transition(SurfaceCommitEvent::ParentCommitted, &SyncobjGuard(true));
                sf.synchronized_cached_commits.drain(..).collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if pos_only
            && let Some(sf) = data.surfaces.get(&ch)
            && let Some(ref sub) = sf.subsurface
        {
            shared
                .pending_events
                .push(CompositorWaylandEvent::SubsurfaceCommitted {
                    key: WindowKey::from_parts(cid, ch),
                    parent: WindowKey::from_parts(cid, sub.parent_surface_id),
                    position: sub.position,
                    width: 0,
                    height: 0,
                    buffer_scale: sf.buffer_scale.max(1),
                    viewport_source: sf.viewport_source,
                    viewport_destination: sf.viewport_destination,
                    input_region: sf.input_region.clone(),
                    damage: Vec::new(),
                    buffer_id: None,
                    buffer_gen: 0,
                    buffer: None,
                    explicit_sync: false,
                    release_point: None,
                });
        }
        for c in cached {
            if let Some(sf) = data.surfaces.get_mut(&ch) {
                apply_single_commit(
                    cid,
                    ch,
                    sf,
                    c,
                    &mut data.buffers,
                    &data.buffer_gens,
                    shared,
                    conn,
                    out_id,
                );
            }
        }
        flush_synced_children(cid, ch, data, shared, conn, out_id, depth + 1);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_single_commit(
    cid: u32,
    sid: u32,
    sf: &mut SurfaceState,
    commit: PendingCommit,
    buffers: &mut HashMap<u32, BufferData>,
    buffer_gens: &HashMap<u32, u64>,
    shared: &mut SharedState,
    conn: &mut ClientConnection,
    out_id: Option<u32>,
) {
    let key = WindowKey::from_parts(cid, sid);
    let explicit_sync = commit.acquire_point.is_some();
    if commit.set_fifo_barrier {
        sf.fifo_barrier_active = true;
        sf.fifo_set_at = Some(Instant::now());
        let _ = sf
            .commit_machine
            .transition(SurfaceCommitEvent::FifoBarrierSet, &SyncobjGuard(true));
    }
    for cb in commit.frame_callbacks {
        shared.frame_callbacks.push((cid, cb));
    }
    for fb in commit.presentation_feedbacks {
        shared.latched_feedbacks.push((cid, fb));
    }
    if let Some(g) = commit.window_geometry {
        sf.current_geometry = Some(g);
    }
    if let Some(s) = commit.viewport_source {
        sf.viewport_source = s;
    }
    if let Some(d) = commit.viewport_destination {
        sf.viewport_destination = d;
    }
    if let Some(r) = commit.input_region {
        sf.input_region = r;
    }

    let is_rendered_role = matches!(
        sf.role,
        SurfaceRole::Toplevel | SurfaceRole::Layer | SurfaceRole::Popup | SurfaceRole::Subsurface
    );
    let mut release_point = commit.release_point;
    if !is_rendered_role {
        if let Some(rel) = release_point.take() {
            if let Some(prev) = sf.active_release_point.replace(rel) {
                shared.active_release_points.push(prev);
            }
        } else if let Some(prev) = sf.active_release_point.take() {
            shared.active_release_points.push(prev);
        }
    }

    let mut buf_updated = false;
    if let Some(pending_buf) = commit.attached_buffer {
        let prev = sf.attached_buffer;
        sf.attached_buffer = pending_buf;
        buf_updated = true;
        if let Some(pid) = prev
            && Some(pid) != pending_buf
            && (!sf.mapped || matches!(sf.role, SurfaceRole::Cursor | SurfaceRole::None))
            && let Some(&pgen) = buffer_gens.get(&pid)
        {
            shared.immediate_releases.push((cid, pid, pgen));
        }
        if sf.role == SurfaceRole::Cursor
            && shared.active_cursor_surface == Some(key)
            && let Some(fkey) = shared.focused_ptr
        {
            let want_hidden = pending_buf.is_none();
            if !want_hidden || shared.user_activated.contains(&fkey) {
                shared.window_cursor_hidden.insert(fkey, want_hidden);
                shared.sync_cursor_visibility();
            }
        }
        if pending_buf.is_none() && sf.mapped {
            sf.mapped = false;
            sf.fifo_barrier_active = false;
            sf.fifo_set_at = None;
            sf.commit_queue.clear();
            let _ = sf
                .commit_machine
                .transition(SurfaceCommitEvent::NullBufferCommitted, &SyncobjGuard(true));
            if let Some(rel) = release_point.take() {
                shared.active_release_points.push(rel);
            }
            let ev = match sf.role {
                SurfaceRole::Toplevel => CompositorWaylandEvent::WindowUnmapped(key),
                SurfaceRole::Popup => CompositorWaylandEvent::PopupUnmapped(key),
                SurfaceRole::Subsurface => CompositorWaylandEvent::SubsurfaceUnmapped(key),
                SurfaceRole::Layer => CompositorWaylandEvent::LayerUnmapped(key),
                _ => return,
            };
            shared.pending_events.push(ev);
            return;
        }
    }

    let buf_id = buf_updated.then_some(sf.attached_buffer).flatten();
    let buf_gen = buf_id
        .and_then(|id| buffer_gens.get(&id).copied())
        .unwrap_or(0);
    let buffer_scale = sf.buffer_scale.max(1);
    let (w, h, exported) = if let Some(bid) = buf_id
        && let Some(bd) = buffers.get(&bid)
    {
        let (bw, bh) = bd.dimensions();
        (
            bw,
            bh,
            bd.try_clone_for_export()
                .ok()
                .flatten()
                .and_then(convert_buf),
        )
    } else {
        (0, 0, None)
    };

    if sf.role == SurfaceRole::Layer {
        if let Some(ref ls) = sf.layer_state {
            if !buf_updated && !sf.mapped {
                if let Some(rel) = release_point.take() {
                    shared.active_release_points.push(rel);
                }
                shared
                    .pending_events
                    .push(CompositorWaylandEvent::LayerCommitted(LayerSurfaceCommit {
                        key,
                        layer: ls.layer,
                        anchor: ls.anchor,
                        desired_size: ls.desired_size,
                        exclusive_zone: ls.exclusive_zone,
                        exclusive_edge: ls.exclusive_edge,
                        margin: ls.margin,
                        keyboard_interactivity: ls.keyboard_interactivity,
                        namespace: ls.namespace_str().to_string(),
                        width: 0,
                        height: 0,
                        buffer_scale,
                        viewport_source: sf.viewport_source,
                        viewport_destination: sf.viewport_destination,
                        input_region: sf.input_region.clone(),
                        damage: commit.damage,
                        buffer_id: None,
                        buffer_gen: 0,
                        buffer: None,
                        explicit_sync: false,
                        release_point: None,
                    }));
                return;
            }
            if !sf.mapped && sf.attached_buffer.is_some() {
                sf.mapped = true;
                let _ = sf
                    .commit_machine
                    .transition(SurfaceCommitEvent::BufferMapped, &SyncobjGuard(true));
                if let Some(oid) = out_id {
                    conn.send_wl_surface_enter(sid, oid);
                }
            }
            shared
                .pending_events
                .push(CompositorWaylandEvent::LayerCommitted(LayerSurfaceCommit {
                    key,
                    layer: ls.layer,
                    anchor: ls.anchor,
                    desired_size: ls.desired_size,
                    exclusive_zone: ls.exclusive_zone,
                    exclusive_edge: ls.exclusive_edge,
                    margin: ls.margin,
                    keyboard_interactivity: ls.keyboard_interactivity,
                    namespace: ls.namespace_str().to_string(),
                    width: w,
                    height: h,
                    buffer_scale,
                    viewport_source: sf.viewport_source,
                    viewport_destination: sf.viewport_destination,
                    input_region: sf.input_region.clone(),
                    damage: commit.damage,
                    buffer_id: buf_id,
                    buffer_gen: buf_gen,
                    buffer: exported,
                    explicit_sync,
                    release_point: release_point.take(),
                }));
        }
        if let Some(rel) = release_point {
            shared.active_release_points.push(rel);
        }
        return;
    }

    if !buf_updated && !sf.mapped {
        if let Some(rel) = release_point {
            shared.active_release_points.push(rel);
        }
        return;
    }
    match sf.role {
        SurfaceRole::Toplevel => {
            if !sf.mapped && sf.attached_buffer.is_some() {
                sf.mapped = true;
                let _ = sf
                    .commit_machine
                    .transition(SurfaceCommitEvent::BufferMapped, &SyncobjGuard(true));
                if let Some(oid) = out_id {
                    conn.send_wl_surface_enter(sid, oid);
                }
                shared
                    .pending_events
                    .push(CompositorWaylandEvent::WindowMapped {
                        key,
                        title: sf.title.clone().unwrap_or_else(|| format!("Window #{sid}")),
                        app_id: sf.app_id.clone().unwrap_or_default(),
                    });
            }
            if sf.mapped {
                shared
                    .pending_events
                    .push(CompositorWaylandEvent::WindowCommitted {
                        key,
                        width: w,
                        height: h,
                        buffer_scale,
                        window_geometry: sf.current_geometry,
                        viewport_source: sf.viewport_source,
                        viewport_destination: sf.viewport_destination,
                        input_region: sf.input_region.clone(),
                        damage: commit.damage,
                        buffer_id: buf_id,
                        buffer_gen: buf_gen,
                        buffer: exported,
                        explicit_sync,
                        release_point: release_point.take(),
                    });
            }
        }
        SurfaceRole::Popup => {
            if let Some(ref p) = sf.popup {
                let parent = WindowKey::from_parts(cid, p.parent_surface_id);
                if !sf.mapped && sf.attached_buffer.is_some() {
                    sf.mapped = true;
                    let _ = sf
                        .commit_machine
                        .transition(SurfaceCommitEvent::BufferMapped, &SyncobjGuard(true));
                    if let Some(oid) = out_id {
                        conn.send_wl_surface_enter(sid, oid);
                    }
                    shared
                        .pending_events
                        .push(CompositorWaylandEvent::PopupMapped {
                            key,
                            parent,
                            rectangle: p.rectangle,
                            grabbed: p.grabbed,
                        });
                }
                if sf.mapped {
                    shared
                        .pending_events
                        .push(CompositorWaylandEvent::PopupCommitted {
                            key,
                            width: w,
                            height: h,
                            buffer_scale,
                            window_geometry: sf.current_geometry,
                            viewport_source: sf.viewport_source,
                            viewport_destination: sf.viewport_destination,
                            damage: commit.damage,
                            buffer_id: buf_id,
                            buffer_gen: buf_gen,
                            buffer: exported,
                            explicit_sync,
                            release_point: release_point.take(),
                        });
                }
            }
        }
        SurfaceRole::Subsurface => {
            if let Some(ref sub) = sf.subsurface {
                let was = sf.mapped;
                sf.mapped = sf.attached_buffer.is_some();
                if sf.mapped {
                    if !was {
                        let _ = sf
                            .commit_machine
                            .transition(SurfaceCommitEvent::BufferMapped, &SyncobjGuard(true));
                        if let Some(oid) = out_id {
                            conn.send_wl_surface_enter(sid, oid);
                        }
                    }
                    shared
                        .pending_events
                        .push(CompositorWaylandEvent::SubsurfaceCommitted {
                            key,
                            parent: WindowKey::from_parts(cid, sub.parent_surface_id),
                            position: sub.position,
                            width: w,
                            height: h,
                            buffer_scale,
                            viewport_source: sf.viewport_source,
                            viewport_destination: sf.viewport_destination,
                            input_region: sf.input_region.clone(),
                            damage: commit.damage,
                            buffer_id: buf_id,
                            buffer_gen: buf_gen,
                            buffer: exported,
                            explicit_sync,
                            release_point: release_point.take(),
                        });
                }
            }
        }
        _ => {}
    }
    if let Some(rel) = release_point {
        shared.active_release_points.push(rel);
    }
}

pub(crate) const SUPPORTED_DMABUF_FORMATS: [u32; 10] = [
    DRM_FORMAT_ARGB8888,
    DRM_FORMAT_XRGB8888,
    DRM_FORMAT_ABGR8888,
    DRM_FORMAT_XBGR8888,
    DRM_FORMAT_ARGB2101010,
    DRM_FORMAT_XRGB2101010,
    DRM_FORMAT_ABGR2101010,
    DRM_FORMAT_XBGR2101010,
    DRM_FORMAT_ABGR16161616F,
    DRM_FORMAT_XBGR16161616F,
];

fn convert_buf(d: BufferData) -> Option<WindowBuffer> {
    match d {
        BufferData::Shm {
            file_descriptor,
            offset,
            width,
            height,
            stride,
            format,
        } if width > 0 && height > 0 && stride > 0 => Some(WindowBuffer::Shm {
            fd: file_descriptor,
            offset,
            width: width as u32,
            height: height as u32,
            stride: stride as u32,
            format,
        }),
        BufferData::DmaBuf {
            planes,
            width,
            height,
            format,
        } if width > 0 && height > 0 => Some(WindowBuffer::DmaBuf {
            planes,
            width: width as u32,
            height: height as u32,
            format,
        }),
        _ => None,
    }
}

fn create_sealed_memfd(name: &str, bytes: &[u8]) -> io::Result<OwnedFd> {
    let fd = fs::memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    fs::ftruncate(&fd, bytes.len() as u64)?;
    let mut rem = bytes;
    while !rem.is_empty() {
        match rustix::io::write(&fd, rem) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => rem = &rem[n..],
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(io::Error::from(e)),
        }
    }
    fs::seek(&fd, SeekFrom::Start(0))?;
    fs::fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(fd)
}

fn map_rw(
    fd: std::os::fd::BorrowedFd<'_>,
    offset: u64,
    data_len: usize,
) -> io::Result<(*mut std::ffi::c_void, usize, usize)> {
    let ps = rustix::param::page_size() as u64;
    let aligned = (offset / ps) * ps;
    let off = (offset - aligned) as usize;
    let len = off + data_len;
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            len,
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::SHARED,
            fd,
            aligned,
        )?
    };
    Ok((ptr, len, off))
}

pub(crate) fn send_dmabuf_feedback(
    conn: &mut ClientConnection,
    feedback_id: u32,
    mods: &HashMap<u32, Vec<u64>>,
) {
    let (mut tbl, mut indices, mut idx) = (Vec::new(), Vec::new(), 0u16);
    for fmt in SUPPORTED_DMABUF_FORMATS {
        if let Some(list) = mods.get(&fmt) {
            for &m in list {
                tbl.extend_from_slice(&fmt.to_ne_bytes());
                tbl.extend_from_slice(&0u32.to_ne_bytes());
                tbl.extend_from_slice(&m.to_ne_bytes());
                indices.extend_from_slice(&idx.to_ne_bytes());
                idx = idx.wrapping_add(1);
            }
        }
    }
    let Ok(fd) = create_sealed_memfd("noir-dmabuf-tbl", &tbl) else {
        return;
    };
    let dev_bytes = rustix::fs::stat("/dev/dri/renderD128")
        .or_else(|_| rustix::fs::stat("/dev/dri/card0"))
        .map(|s| s.st_rdev.to_ne_bytes())
        .unwrap_or_else(|_| 0xE280u64.to_ne_bytes());
    conn.send_zwp_linux_dmabuf_feedback_v1_format_table(feedback_id, fd.as_fd(), tbl.len() as u32);
    conn.send_zwp_linux_dmabuf_feedback_v1_main_device(feedback_id, &dev_bytes);
    conn.send_zwp_linux_dmabuf_feedback_v1_tranche_target_device(feedback_id, &dev_bytes);
    conn.send_zwp_linux_dmabuf_feedback_v1_tranche_flags(feedback_id, 0);
    conn.send_zwp_linux_dmabuf_feedback_v1_tranche_formats(feedback_id, &indices);
    conn.send_zwp_linux_dmabuf_feedback_v1_tranche_done(feedback_id);
    conn.send_zwp_linux_dmabuf_feedback_v1_done(feedback_id);
}
