//! Main epoll event loop tying together:
//! - Real DRM/EDID monitor identity (`make`, `model`, `serial`, `description`, physical size)
//! - Full GNOME/Mutter ScreenCast portal integration with zero-copy PipeWire DMA-BUF
//! - Strict FIFO event ordering across map / commit / unmap / destroy
//! - Non-stalling `wp_fifo_v1` barrier refresh & prompt syncobj release signaling
//! - Fast pacing (`min_gap = 0` for FIFO/Immediate, `refresh_ns / 2` for Mailbox)
//! - Pointer-lock/confine safety for XWayland/CS:GO + `CursorPositionHint`
//! - Subsurface/popup hits resolve to owning `xdg_toplevel` for focus, raise, move, and resize
//! - Head-anchored swept cursor motion blur & direction-reversal reset (zero lag vs app cursors)
//! - Fast 10-tap motion blur for window movement & crisp-content edge-blur for resizing
//! - Guaranteed client surface purge on `ClientDisconnected` / `force_kill`
//! - Accurate GTK4/Nautilus CSD `buffer_scale` + `wp_viewporter` + `window_geometry` alignment

use crate::capture::{IntrospectWindow, ScreenCastHost, VideoRecorder, save_screenshot_async};
use crate::platform::{Events, Interest, Poll, TimerFd, Token};
use crate::render::{CompositorRenderer, FrameConsumer, FramePresentStatus, OffscreenCapture};
use crate::scene::{BufferKey, DragData, SceneState};
use crate::ui::{CaptureKind, CaptureScope, RegionDrag, UiAction, UiState};
use crate::xwayland::XwaylandManager;
use glam::Vec2;
use noir_core::config::{ConfigWatcher, NoirConfig, PresentModeSetting};
use noir_core::damage::{DamageRect, Extent2D};
use noir_core::fsm::{
    CaptureUiEffect, CaptureUiEvent, CaptureUiGuards, CaptureUiMachine, RecordingEffect,
    RecordingEvent, RecordingGuards, RecordingMachine, SessionEffect, SessionEvent, SessionMachine,
    SessionState,
};
use noir_gpu::LatencyMarker;
use noir_input_xkb::{
    InputDeviceId, InputEvent, InputManager, KeyAction, ModifierState, MouseButton,
};
use noir_session_seatd::{HotplugAction, SeatClient, SeatEvent, UeventMonitor};
use noir_wayland::{
    CompositorWaylandEvent, OutputConfiguration, OutputMode, PendingClipboardPayload,
    PointerConstraintState, WaylandHost, WaylandServer, WindowKey,
};
use std::collections::HashMap;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use tracing::{error, info};

const CLOSE_ESCALATION_WINDOW: Duration = Duration::from_millis(2500);
const CURSOR_SHUTTER_SCALE: f32 = 1.65;
const CURSOR_MAX_TRAIL_PX: f32 = 96.0;

#[derive(Clone, Debug)]
struct DisplayIdentity {
    name: String,
    make: String,
    model: String,
    serial: String,
    description: String,
    physical_width_mm: i32,
    physical_height_mm: i32,
}

#[derive(Clone, Debug)]
struct DrmEdidInfo {
    connector: String,
    make: String,
    model: String,
    serial: String,
    width_mm: i32,
    height_mm: i32,
    modes: String,
}

fn pnp_char(bits: u16) -> char {
    let v = bits & 0x1F;
    if (1..=26).contains(&v) {
        (b'A' + (v as u8) - 1) as char
    } else {
        '?'
    }
}

fn pnp_vendor_name(pnp: &str) -> String {
    let known = match pnp {
        "ACR" => Some("Acer"),
        "AOC" => Some("AOC"),
        "APP" => Some("Apple"),
        "AUO" => Some("AUO"),
        "AUS" | "ACI" | "ASU" => Some("ASUS"),
        "BNQ" => Some("BenQ"),
        "BOE" => Some("BOE"),
        "CMN" => Some("Innolux"),
        "DEL" => Some("Dell"),
        "ENC" => Some("EIZO"),
        "GBT" | "GIG" => Some("Gigabyte"),
        "GSM" | "LGD" => Some("LG Electronics"),
        "HKC" => Some("HKC"),
        "HUA" => Some("Huawei"),
        "HWP" | "HPN" => Some("HP"),
        "IVM" => Some("Iiyama"),
        "KTC" => Some("KTC"),
        "LEN" => Some("Lenovo"),
        "MSI" => Some("MSI"),
        "PHL" => Some("Philips"),
        "RGT" => Some("Razer"),
        "SAM" | "SDC" => Some("Samsung"),
        "SHP" => Some("Sharp"),
        "SNY" => Some("Sony"),
        "VSC" => Some("ViewSonic"),
        "XMI" => Some("Xiaomi"),
        "ZOW" => Some("ZOWIE"),
        _ => None,
    };
    known.map_or_else(|| pnp.to_string(), String::from)
}

fn parse_edid_text(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == 0x0A || b == 0x00 {
            break;
        }
        if (0x20..=0x7E).contains(&b) {
            out.push(b as char);
        }
    }
    out.trim().to_string()
}

fn parse_drm_edid(connector: String, edid: &[u8], modes: String) -> Option<DrmEdidInfo> {
    if edid.len() < 128 || edid[0..8] != [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00] {
        return None;
    }
    let mfg_raw = u16::from_be_bytes([edid[8], edid[9]]);
    let pnp = format!(
        "{}{}{}",
        pnp_char(mfg_raw >> 10),
        pnp_char(mfg_raw >> 5),
        pnp_char(mfg_raw)
    );
    let make = pnp_vendor_name(&pnp);
    let product_code = u16::from_le_bytes([edid[10], edid[11]]);
    let numeric_serial = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
    let width_mm = i32::from(edid[21]) * 10;
    let height_mm = i32::from(edid[22]) * 10;

    let mut model: Option<String> = None;
    let mut serial: Option<String> = None;
    for off in [54usize, 72, 90, 108] {
        let blk = &edid[off..off + 18];
        if blk[0..3] != [0, 0, 0] {
            continue;
        }
        let text = parse_edid_text(&blk[5..18]);
        if text.is_empty() {
            continue;
        }
        match blk[3] {
            0xFC if model.is_none() => model = Some(text),
            0xFF if serial.is_none() => serial = Some(text),
            _ => {}
        }
    }

    let model = model.unwrap_or_else(|| format!("{product_code:#06X}"));
    let serial = serial
        .or_else(|| (numeric_serial != 0).then(|| numeric_serial.to_string()))
        .unwrap_or_default();

    Some(DrmEdidInfo {
        connector,
        make,
        model,
        serial,
        width_mm,
        height_mm,
        modes,
    })
}

fn query_display_identity(
    vk_display_name: &str,
    width: u32,
    height: u32,
    vk_w_mm: u32,
    vk_h_mm: u32,
) -> DisplayIdentity {
    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            let Some((_, connector)) = fname.split_once('-') else {
                continue;
            };
            let path = entry.path();
            let connected =
                std::fs::read_to_string(path.join("status")).is_ok_and(|s| s.trim() == "connected");
            if !connected {
                continue;
            }
            let Ok(edid_bytes) = std::fs::read(path.join("edid")) else {
                continue;
            };
            let modes = std::fs::read_to_string(path.join("modes")).unwrap_or_default();
            if let Some(info) = parse_drm_edid(connector.to_string(), &edid_bytes, modes) {
                candidates.push(info);
            }
        }
    }

    let target_mode = format!("{width}x{height}");
    let matched = candidates
        .iter()
        .find(|c| vk_display_name.contains(&c.connector))
        .or_else(|| {
            candidates
                .iter()
                .find(|c| c.modes.lines().any(|l| l.trim() == target_mode))
        })
        .or_else(|| candidates.first());

    if let Some(edid) = matched {
        let name = if vk_display_name.starts_with("Display-") || vk_display_name.is_empty() {
            edid.connector.clone()
        } else {
            vk_display_name.to_string()
        };
        let description = format!("{} {} ({})", edid.make, edid.model, edid.connector);
        let physical_width_mm = if vk_w_mm > 0 {
            vk_w_mm as i32
        } else {
            edid.width_mm
        };
        let physical_height_mm = if vk_h_mm > 0 {
            vk_h_mm as i32
        } else {
            edid.height_mm
        };
        DisplayIdentity {
            name,
            make: edid.make.clone(),
            model: edid.model.clone(),
            serial: edid.serial.clone(),
            description,
            physical_width_mm,
            physical_height_mm,
        }
    } else {
        DisplayIdentity {
            name: vk_display_name.to_string(),
            make: String::new(),
            model: vk_display_name.to_string(),
            serial: String::new(),
            description: vk_display_name.to_string(),
            physical_width_mm: vk_w_mm as i32,
            physical_height_mm: vk_h_mm as i32,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EventKind {
    Seat,
    Hotplug,
    Input(InputDeviceId),
    WaylandListen,
    WaylandClient(u32),
    Syncobj(WindowKey),
    BgTimer,
    PaceTimer,
    WatchdogTimer,
    ConfigWatch,
    XwlUnix,
    XwlAbs,
    XwlExit,
    ScreenCastWake,
}

struct TokenReg {
    next: u64,
    map: HashMap<Token, EventKind>,
}
impl TokenReg {
    fn new() -> Self {
        Self {
            next: 1,
            map: HashMap::new(),
        }
    }
    fn alloc(&mut self, k: EventKind) -> Token {
        let t = Token(self.next);
        self.next += 1;
        self.map.insert(t, k);
        t
    }
    fn get(&self, t: Token) -> Option<EventKind> {
        self.map.get(&t).copied()
    }
    fn remove(&mut self, t: Token) {
        self.map.remove(&t);
    }
}

struct CommitCollector<'a> {
    pending: &'a mut Vec<CompositorWaylandEvent>,
    toasts: &'a mut Vec<String>,
    cursor_changed: &'a mut bool,
}
impl WaylandHost for CommitCollector<'_> {
    fn on_wayland_event(&mut self, ev: CompositorWaylandEvent) {
        match ev {
            CompositorWaylandEvent::CursorVisibilityChanged(_)
            | CompositorWaylandEvent::PointerConstraintChanged(_) => {
                *self.cursor_changed = true;
            }
            CompositorWaylandEvent::ClientCrashed { title, pid, .. } => {
                let msg = match pid {
                    Some(p) => format!("Crashed: {title} (PID {p})"),
                    None => format!("Crashed: {title}"),
                };
                self.toasts.push(msg);
            }
            CompositorWaylandEvent::ClientUnresponsive { title, .. } => {
                self.toasts
                    .push(format!("Hung: {title} (Alt+Shift+X kill)"));
            }
            CompositorWaylandEvent::ClientResponsive { title, .. } => {
                self.toasts.push(format!("Recovered: {title}"));
            }
            other => self.pending.push(other),
        }
    }
}

struct SelGuard(bool);
impl CaptureUiGuards for SelGuard {
    fn selection_valid(&self) -> bool {
        self.0
    }
}
struct RecGuard(bool);
impl RecordingGuards for RecGuard {
    fn direct_mode(&self) -> bool {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PaceArm {
    None,
    Oneshot,
    Interval(Duration),
}

pub struct Compositor {
    poll: Poll,
    tokens: TokenReg,
    seat: SeatClient,
    hotplug: UeventMonitor,
    input: InputManager,
    mods: ModifierState,
    pressed_targets: HashMap<MouseButton, WindowKey>,
    grab_target: Option<WindowKey>,
    active_drag: Option<(WindowKey, DragData)>,
    close_attempts: Option<(WindowKey, u8, Instant)>,
    wayland: WaylandServer,
    renderer: CompositorRenderer,
    bg_timer: TimerFd,
    pace_timer: TimerFd,
    watchdog_timer: TimerFd,
    armed_pace: PaceArm,
    watchdog_armed: bool,
    cfg_path: PathBuf,
    cfg: NoirConfig,
    cfg_watch: Option<ConfigWatcher>,
    xwl: Option<XwaylandManager>,
    screencast: Option<ScreenCastHost>,
    recorder: Option<VideoRecorder>,
    session_fsm: SessionMachine,
    capture_fsm: CaptureUiMachine,
    rec_fsm: RecordingMachine,
    frozen_capture: Option<OffscreenCapture>,
    ui: UiState,
    scene: SceneState,
    pending_commits: Vec<CompositorWaylandEvent>,
    pending_toasts: Vec<String>,
    cursor_vis_dirty: bool,
    last_cursor_visible: bool,
    frame_has_client_commit: bool,
    cursor: Vec2,
    prev_cursor: Vec2,
    cursor_vel: Vec2,
    start: Instant,
    last_phys: Instant,
    last_present: Instant,
    last_rec_sec: u64,
    refresh_ns: u32,
    bg_dirty: bool,
    scene_animating: bool,
    animating: bool,
    frame_seq: u64,
    running: bool,
    last_ui_instances: Vec<crate::ui::UiInstance>,
    client_tokens: HashMap<u32, Token>,
    syncobj_fds: HashMap<Token, (WindowKey, OwnedFd)>,
}

impl Compositor {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let cfg_path = NoirConfig::config_path();
        let cfg = NoirConfig::load(&cfg_path);
        let cfg_watch = ConfigWatcher::new(cfg_path.clone()).ok();
        let poll = Poll::new()?;
        let mut tokens = TokenReg::new();
        let mut seat = SeatClient::connect()?;
        let hotplug = UeventMonitor::new()?;
        let seat_name = seat.open_seat()?;
        seat.set_nonblocking(true)?;
        info!(%seat_name, "Bound seatd session");

        let renderer = CompositorRenderer::new(&cfg.display)?;
        let ext = renderer.extent();
        let screen = Vec2::new(ext.width as f32, ext.height as f32);
        let mode = renderer.active_mode.clone();
        let refresh_ns =
            (1_000_000_000_000u64 / u64::from(mode.refresh_millihertz.max(1000))) as u32;
        let max_key = renderer
            .display
            .modes
            .iter()
            .map(|m| {
                (
                    u64::from(m.width) * u64::from(m.height),
                    m.refresh_millihertz,
                )
            })
            .max();

        let mut modes: Vec<OutputMode> = renderer
            .display
            .modes
            .iter()
            .map(|m| OutputMode {
                width: m.width as i32,
                height: m.height as i32,
                refresh_millihertz: m.refresh_millihertz as i32,
                is_current: m.width == mode.width
                    && m.height == mode.height
                    && m.refresh_millihertz == mode.refresh_millihertz,
                is_preferred: max_key
                    == Some((
                        u64::from(m.width) * u64::from(m.height),
                        m.refresh_millihertz,
                    )),
            })
            .collect();
        if !modes.iter().any(|m| m.is_current) {
            modes.push(OutputMode {
                width: ext.width as i32,
                height: ext.height as i32,
                refresh_millihertz: mode.refresh_millihertz as i32,
                is_current: true,
                is_preferred: true,
            });
        }

        let ident = query_display_identity(
            &renderer.display.name,
            ext.width,
            ext.height,
            renderer.display.physical_width_mm,
            renderer.display.physical_height_mm,
        );
        info!(
            name = %ident.name,
            make = %ident.make,
            model = %ident.model,
            serial = %ident.serial,
            description = %ident.description,
            "Resolved physical display identity"
        );

        let mut wayland = WaylandServer::bind_auto(cfg.shortcuts.clone())?;
        wayland.set_output_configuration(OutputConfiguration {
            name: ident.name.clone(),
            description: ident.description.clone(),
            make: ident.make.clone(),
            model: ident.model.clone(),
            width: ext.width as i32,
            height: ext.height as i32,
            refresh_millihertz: mode.refresh_millihertz as i32,
            scale: 1,
            physical_width_mm: ident.physical_width_mm,
            physical_height_mm: ident.physical_height_mm,
            modes,
        });
        for fmt in [
            noir_wayland::DRM_FORMAT_ARGB8888,
            noir_wayland::DRM_FORMAT_XRGB8888,
            noir_wayland::DRM_FORMAT_ABGR8888,
            noir_wayland::DRM_FORMAT_XBGR8888,
            noir_wayland::DRM_FORMAT_ARGB2101010,
            noir_wayland::DRM_FORMAT_XRGB2101010,
            noir_wayland::DRM_FORMAT_ABGR2101010,
            noir_wayland::DRM_FORMAT_XBGR2101010,
            noir_wayland::DRM_FORMAT_ABGR16161616F,
            noir_wayland::DRM_FORMAT_XBGR16161616F,
        ] {
            wayland.set_dmabuf_modifiers(fmt, renderer.supported_drm_modifiers(fmt));
        }

        let bg_timer = TimerFd::new_monotonic()?;
        bg_timer.set_interval(interval_for(cfg.display.background_fps))?;
        let pace_timer = TimerFd::new_monotonic()?;
        let watchdog_timer = TimerFd::new_monotonic()?;

        let mut xwl = cfg
            .xwayland
            .enabled
            .then(|| {
                let (ut, at, et) = (
                    tokens.alloc(EventKind::XwlUnix),
                    tokens.alloc(EventKind::XwlAbs),
                    tokens.alloc(EventKind::XwlExit),
                );
                XwaylandManager::bind(cfg.xwayland.binary.clone(), ut, at, et, &poll).ok()
            })
            .flatten();
        if let Some(ref mut x) = xwl {
            x.spawn_now(&poll);
        }

        let screencast = ScreenCastHost::spawn(
            ident.name,
            ident.make,
            ident.model,
            ident.serial,
            ext.width,
            ext.height,
            (mode.refresh_millihertz / 1000).max(30),
        )
        .ok();
        poll.register(&seat, tokens.alloc(EventKind::Seat), Interest::READABLE)?;
        poll.register(
            &hotplug,
            tokens.alloc(EventKind::Hotplug),
            Interest::READABLE,
        )?;
        poll.register(
            wayland.listener(),
            tokens.alloc(EventKind::WaylandListen),
            Interest::READABLE,
        )?;
        poll.register(
            &bg_timer,
            tokens.alloc(EventKind::BgTimer),
            Interest::READABLE,
        )?;
        poll.register(
            &pace_timer,
            tokens.alloc(EventKind::PaceTimer),
            Interest::READABLE,
        )?;
        poll.register(
            &watchdog_timer,
            tokens.alloc(EventKind::WatchdogTimer),
            Interest::READABLE,
        )?;
        if let Some(ref w) = cfg_watch {
            poll.register(w, tokens.alloc(EventKind::ConfigWatch), Interest::READABLE)?;
        }
        if let Some(ref sc) = screencast {
            poll.register(
                sc,
                tokens.alloc(EventKind::ScreenCastWake),
                Interest::READABLE,
            )?;
        }

        if std::env::var_os("XDG_CURRENT_DESKTOP").is_none() {
            unsafe {
                std::env::set_var("XDG_CURRENT_DESKTOP", "noir");
                std::env::set_var("XDG_SESSION_TYPE", "wayland");
                std::env::set_var("_JAVA_AWT_WM_NONREPARENTING", "1");
            }
        }
        let dbus_vars = [
            "WAYLAND_DISPLAY",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_TYPE",
            "DISPLAY",
        ];
        if !Command::new("dbus-update-activation-environment")
            .arg("--systemd")
            .args(dbus_vars)
            .status()
            .is_ok_and(|s| s.success())
        {
            let _ = Command::new("dbus-update-activation-environment")
                .args(dbus_vars)
                .status();
        }
        std::thread::spawn(|| {
            let _ = Command::new("systemctl")
                .args([
                    "--user",
                    "try-restart",
                    "xdg-desktop-portal-gnome.service",
                    "xdg-desktop-portal.service",
                ])
                .status();
        });

        let (now, center) = (Instant::now(), screen * 0.5);
        Ok(Self {
            poll,
            tokens,
            seat,
            hotplug,
            input: InputManager::new(),
            mods: ModifierState::default(),
            pressed_targets: HashMap::new(),
            grab_target: None,
            active_drag: None,
            close_attempts: None,
            wayland,
            renderer,
            bg_timer,
            pace_timer,
            watchdog_timer,
            armed_pace: PaceArm::None,
            watchdog_armed: false,
            cfg_path,
            cfg,
            cfg_watch,
            xwl,
            screencast,
            recorder: None,
            session_fsm: SessionMachine::new(),
            capture_fsm: CaptureUiMachine::new(),
            rec_fsm: RecordingMachine::new(),
            frozen_capture: None,
            ui: UiState::default(),
            scene: SceneState::new(screen),
            pending_commits: Vec::new(),
            pending_toasts: Vec::new(),
            cursor_vis_dirty: false,
            last_cursor_visible: true,
            frame_has_client_commit: false,
            cursor: center,
            prev_cursor: center,
            cursor_vel: Vec2::ZERO,
            start: now,
            last_phys: now,
            last_present: now - Duration::from_secs(1),
            last_rec_sec: u64::MAX,
            refresh_ns,
            bg_dirty: true,
            scene_animating: false,
            animating: false,
            frame_seq: 0,
            running: true,
            last_ui_instances: Vec::new(),
            client_tokens: HashMap::new(),
            syncobj_fds: HashMap::new(),
        })
    }

    pub fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.scan_input_devices();
        let (mut events, mut input_buf) = (Events::with_capacity(64), Vec::new());
        info!(
            "noir 0.2 ready (Alt+S settings | Print capture | Alt+Enter mari-terminal | Alt+Shift+R record | Alt+Shift+C close x3 kill | Alt+Shift+X force-kill | Alt+L layer)"
        );

        while self.running {
            let live_cap = self
                .screencast
                .as_ref()
                .is_some_and(FrameConsumer::wants_frame)
                || self
                    .recorder
                    .as_ref()
                    .is_some_and(FrameConsumer::wants_frame);
            let min_gap = match self.cfg.display.present_mode {
                PresentModeSetting::Mailbox => Duration::from_nanos(u64::from(self.refresh_ns) / 2),
                PresentModeSetting::Fifo
                | PresentModeSetting::FifoRelaxed
                | PresentModeSetting::FifoLatestReady
                | PresentModeSetting::Immediate => Duration::ZERO,
            };
            let has_work = self.renderer.any_dirty()
                || self.ui.dirty
                || self.bg_dirty
                || self.wayland.has_pending_frame_callbacks()
                || self.wayland.has_fifo_barriers();
            self.update_pace_timer(live_cap, has_work, min_gap);
            self.update_watchdog_timer();

            self.poll.poll(&mut events, None)?;
            let now = Instant::now();
            let dt = now
                .duration_since(self.last_phys)
                .as_secs_f32()
                .clamp(0.001, 0.05);
            self.last_phys = now;
            let (mut pace_tick, mut input_events) = (false, Vec::new());

            for ev in events.iter() {
                let Some(kind) = self.tokens.get(ev.token()) else {
                    continue;
                };
                match kind {
                    EventKind::Seat => self.handle_seat()?,
                    EventKind::Hotplug => self.handle_hotplug()?,
                    EventKind::Input(id) => {
                        let _ = self.input.read_events(id, &mut input_buf);
                        input_events.append(&mut input_buf);
                    }
                    EventKind::WaylandListen => {
                        let (poll, tokens, ctokens) =
                            (&self.poll, &mut self.tokens, &mut self.client_tokens);
                        self.wayland.accept_clients(|cid, fd| {
                            let tok = tokens.alloc(EventKind::WaylandClient(cid));
                            if poll
                                .register(fd, tok, Interest::READABLE.or(Interest::EDGE_TRIGGERED))
                                .is_ok()
                            {
                                ctokens.insert(cid, tok);
                                true
                            } else {
                                tokens.remove(tok);
                                false
                            }
                        });
                    }
                    EventKind::WaylandClient(cid) => {
                        let poll = &self.poll;
                        let mut collector = CommitCollector {
                            pending: &mut self.pending_commits,
                            toasts: &mut self.pending_toasts,
                            cursor_changed: &mut self.cursor_vis_dirty,
                        };
                        self.wayland.process_client(
                            cid,
                            ev.is_readable(),
                            ev.is_writable(),
                            ev.is_hangup(),
                            ev.is_error(),
                            &mut collector,
                            |fd| {
                                let _ = poll.deregister(fd);
                            },
                        );
                        self.register_syncobj_waits();
                    }
                    EventKind::Syncobj(key) => {
                        let tok = ev.token();
                        self.tokens.remove(tok);
                        if let Some((_, fd)) = self.syncobj_fds.remove(&tok) {
                            let mut buf = [0u8; 8];
                            let _ = rustix::io::read(&fd, &mut buf);
                            let _ = self.poll.deregister(&fd);
                        }
                        let mut collector = CommitCollector {
                            pending: &mut self.pending_commits,
                            toasts: &mut self.pending_toasts,
                            cursor_changed: &mut self.cursor_vis_dirty,
                        };
                        self.wayland.on_syncobj_ready(key, &mut collector);
                        self.register_syncobj_waits();
                    }
                    EventKind::BgTimer => {
                        if self.bg_timer.drain()? > 0
                            && !self.ui.capture_open
                            && self.scene_animating
                        {
                            self.bg_dirty = true;
                        }
                    }
                    EventKind::PaceTimer => {
                        if self.pace_timer.drain()? > 0 {
                            pace_tick = true;
                            if matches!(self.armed_pace, PaceArm::Oneshot) {
                                self.armed_pace = PaceArm::None;
                            }
                        }
                    }
                    EventKind::WatchdogTimer => {
                        if self.watchdog_timer.drain()? > 0 {
                            let mut collector = CommitCollector {
                                pending: &mut self.pending_commits,
                                toasts: &mut self.pending_toasts,
                                cursor_changed: &mut self.cursor_vis_dirty,
                            };
                            self.wayland.poll_watchdog(&mut collector);
                        }
                    }
                    EventKind::ConfigWatch => self.reload_config(),
                    EventKind::XwlUnix | EventKind::XwlAbs => {
                        if let Some(ref mut x) = self.xwl {
                            x.on_listener_readable(&self.poll);
                        }
                    }
                    EventKind::XwlExit => {
                        if let Some(ref mut x) = self.xwl {
                            x.on_exit_readable(&self.poll);
                        }
                        self.ui.show_toast("xwayland-satellite exited");
                    }
                    EventKind::ScreenCastWake => {
                        if let Some(ref mut sc) = self.screencast {
                            sc.drain_commands(&self.renderer);
                        }
                    }
                }
            }

            if !input_events.is_empty() {
                self.renderer
                    .device
                    .reflex_mark(&self.renderer.swapchain, LatencyMarker::InputSample);
                self.process_input(&mut input_events);
            }
            if self.wayland.has_pending_commits() || self.wayland.has_fifo_barriers() {
                let mut collector = CommitCollector {
                    pending: &mut self.pending_commits,
                    toasts: &mut self.pending_toasts,
                    cursor_changed: &mut self.cursor_vis_dirty,
                };
                self.wayland.tick_pending_commits(pace_tick, &mut collector);
                self.register_syncobj_waits();
            }
            for msg in self.pending_toasts.drain(..) {
                self.ui.show_toast(msg);
            }
            self.flush_commits();
            self.flush_scene_requests();
            self.sync_introspect_windows();

            if self.wayland.is_dragging() {
                self.grab_target = None;
                self.pressed_targets.clear();
            }

            if let Ok(done) = self.renderer.queue.poll()
                && (done > 0
                    || (!self.renderer.queue.has_in_flight()
                        && self.wayland.has_pending_release_points()))
            {
                self.wayland.signal_syncobj_releases();
            }
            let rel = self.scene.release_sink.drain();
            if !rel.is_empty() {
                self.wayland.release_buffers(rel);
            }
            if self.session_fsm.state() != SessionState::Active {
                continue;
            }

            let cur_vis = self.effective_cursor_visible();
            if self.cursor_vis_dirty || cur_vis != self.last_cursor_visible {
                self.cursor_vis_dirty = false;
                self.last_cursor_visible = cur_vis;
                self.damage_cursor_now();
            }

            if self.renderer.device.reflex_check_idle_zero() {
                self.ui.dirty = true;
            }
            if self.ui.expire_toast() {
                self.renderer.invalidate_all();
            }
            if let Some(ref rec) = self.recorder {
                let s = rec.elapsed_recording().as_secs();
                if s != self.last_rec_sec {
                    self.last_rec_sec = s;
                    self.ui.dirty = true;
                }
            }
            let cursor_moving =
                (self.cursor - self.prev_cursor).length() >= 0.4 || self.cursor_vel.length() >= 0.4;
            self.scene_animating = if !self.ui.capture_open {
                self.scene
                    .step_physics(self.cursor, dt, &self.cfg.motion, self.active_drag)
            } else {
                false
            };
            self.animating = self.scene_animating || cursor_moving;
            if !self.scene.pending_damage.is_empty() {
                self.renderer.push_damage(&self.scene.pending_damage);
                self.scene.pending_damage.clear();
            }
            if self.bg_dirty {
                self.renderer.invalidate_all();
            }

            let want_frame = self.renderer.any_dirty()
                || self.ui.dirty
                || self.bg_dirty
                || self.wayland.has_pending_frame_callbacks()
                || self.wayland.has_fifo_barriers()
                || (pace_tick && (self.animating || live_cap));
            let need_render = want_frame && self.last_present.elapsed() >= min_gap;
            if need_render {
                let cursor_only = !self.frame_has_client_commit
                    && !self.scene_animating
                    && !live_cap
                    && !self.bg_dirty
                    && !self.wayland.has_pending_frame_callbacks()
                    && !self.wayland.has_fifo_barriers();
                self.frame_has_client_commit = false;
                self.render_frame(live_cap, cursor_only);
                self.flush_commits();
                self.flush_scene_requests();
            }
            self.process_screencopy();
            self.wayland.flush_all();
            self.reregister_clients();
        }
        if let Ok(efs) = self.session_fsm.transition(SessionEvent::ExitRequested) {
            self.apply_session_effects(efs);
        }
        Ok(())
    }

    fn sync_introspect_windows(&self) {
        let Some(ref sc) = self.screencast else {
            return;
        };
        let list = self
            .scene
            .window_order
            .iter()
            .filter_map(|wk| {
                let w = self.scene.windows.get(wk)?;
                Some(IntrospectWindow {
                    id: wk.0,
                    title: w.title.clone(),
                    app_id: w.app_id.clone(),
                    focused: self.scene.focused == Some(*wk),
                    hidden: w.workspace != self.scene.active_workspace,
                    width: w.pres.size.x.max(1.0) as u32,
                    height: w.pres.size.y.max(1.0) as u32,
                })
            })
            .collect();
        sc.sync_windows(list);
    }

    fn effective_cursor_visible(&self) -> bool {
        self.ui.capture_open
            || (!self.wayland.is_cursor_hidden()
                && !matches!(
                    self.wayland.pointer_constraint(),
                    PointerConstraintState::Locked(_)
                ))
    }

    fn damage_cursor_now(&mut self) {
        let vp = self.scene.viewport();
        let pad = self.cfg.motion.cursor_size + 12.0;
        self.renderer.push_damage_rect(DamageRect::from_f32_bounds(
            self.cursor.x.min(self.prev_cursor.x),
            self.cursor.y.min(self.prev_cursor.y),
            self.cursor.x.max(self.prev_cursor.x),
            self.cursor.y.max(self.prev_cursor.y),
            pad,
            vp,
        ));
    }

    fn sync_workspace_state(&mut self, ws: u8) {
        let active_keys = self.scene.active_workspace_window_keys();
        self.wayland.sync_workspace_toplevels(&active_keys);
        self.wayland.notify_workspace_changed(ws);
        match self.scene.topmost_hit(self.cursor) {
            Some((key, local)) => self.wayland.update_pointer(Some(key), local),
            None => self.wayland.update_pointer(None, Vec2::ZERO),
        }
        self.cursor_vis_dirty = true;
        self.renderer.invalidate_all();
        self.bg_dirty = true;
        self.ui.dirty = true;
    }

    fn render_frame(&mut self, live_cap: bool, cursor_only: bool) {
        let in_use = self.scene.active_buffer_keys();
        self.renderer.prune_retired_buffers(&in_use);

        if !cursor_only {
            self.renderer.device.reflex_sleep(&self.renderer.swapchain);
        }
        let pid = self
            .renderer
            .device
            .reflex_begin_frame(&self.renderer.swapchain);
        let now_s = self.start.elapsed().as_secs_f32();
        for b in self.ui.take_previous_bounds() {
            self.renderer.push_damage_rect(b);
        }
        let stats = self.renderer.latency_stats();
        let focused_layer = self
            .scene
            .focused
            .and_then(|k| self.scene.windows.get(&k))
            .map(|w| w.layer_override.label())
            .unwrap_or("None");
        let rec_state = self
            .recorder
            .as_ref()
            .map(|r| (r.is_paused(), r.elapsed_recording().as_secs()));
        let hide_bar =
            self.scene.focused_is_fullscreen() && !self.ui.settings_open && !self.ui.capture_open;
        let resize_hint = match self.active_drag {
            Some((dk, DragData::Resize { .. })) => self.scene.windows.get(&dk).map(|w| {
                let p = w.display_pos();
                let s = w.display_size();
                [p.x, p.y, s.x, s.y]
            }),
            _ => None,
        };
        let dmg_preview = self.renderer.last_damage_rects().to_vec();
        let (ui_insts, ui_bounds) = self.ui.build(
            self.scene.screen_size,
            &self.cfg,
            &self.renderer.font,
            stats,
            self.scene.active_workspace,
            self.wayland.shortcut_count(),
            rec_state,
            focused_layer,
            hide_bar,
            resize_hint,
            &dmg_preview,
        );
        for b in ui_bounds {
            self.renderer.push_damage_rect(b);
        }
        self.last_ui_instances = ui_insts;
        self.ui.dirty = false;

        let items = self.scene.draw_items(&self.cfg.motion, self.cfg.theme);
        let show_cursor = self.effective_cursor_visible();

        let raw_cv = self.cursor - self.prev_cursor;
        // Snap velocity immediately on direction reversal so the trail never swings ahead of the cursor.
        if raw_cv != Vec2::ZERO && self.cursor_vel.dot(raw_cv) < 0.0 {
            self.cursor_vel = raw_cv;
        } else {
            self.cursor_vel = self.cursor_vel * 0.38 + raw_cv * 0.62;
        }
        if self.cursor_vel.length() < 0.4 && raw_cv.length() < 0.4 {
            self.cursor_vel = Vec2::ZERO;
        }
        let raw_trail = self.cursor_vel * CURSOR_SHUTTER_SCALE;
        let trail = if raw_trail.length() > CURSOR_MAX_TRAIL_PX {
            raw_trail.normalize() * CURSOR_MAX_TRAIL_PX
        } else {
            raw_trail
        };
        let cursor_trail_origin = self.cursor - trail;

        self.renderer
            .device
            .reflex_mark(&self.renderer.swapchain, LatencyMarker::SimEnd);
        let status = self.renderer.render_incremental(
            now_s,
            self.cfg.theme,
            &self.cfg.display,
            self.cfg.capture.include_cursor,
            self.cfg.capture.include_hud,
            self.ui.capture_open,
            self.bg_dirty,
            live_cap,
            &items,
            &self.last_ui_instances,
            self.cursor,
            cursor_trail_origin,
            show_cursor,
            self.cfg.motion.cursor_size,
            pid,
        );
        self.prev_cursor = self.cursor;
        match status {
            FramePresentStatus::Ok => {
                self.bg_dirty = false;
                self.last_present = Instant::now();
                self.frame_seq += 1;
                self.wayland
                    .complete_frame_callbacks(self.refresh_ns, self.frame_seq);
                let mut collector = CommitCollector {
                    pending: &mut self.pending_commits,
                    toasts: &mut self.pending_toasts,
                    cursor_changed: &mut self.cursor_vis_dirty,
                };
                self.wayland.tick_pending_commits(true, &mut collector);
                self.register_syncobj_waits();
                if let Some(cap) = self.renderer.captured_live() {
                    if let Some(ref mut sc) = self.screencast {
                        sc.consume_captured_frame(&self.renderer, cap);
                    }
                    if let Some(ref mut rec) = self.recorder {
                        rec.consume_captured_frame(&self.renderer, cap);
                    }
                }
                let rel = self.scene.release_sink.drain();
                if !rel.is_empty() {
                    self.wayland.release_buffers(rel);
                }
            }
            FramePresentStatus::Timeout => {}
            FramePresentStatus::SwapchainOutOfDate => {
                if let Err(e) = self.renderer.recreate_swapchain() {
                    error!("recreate failed: {e}");
                }
                self.bg_dirty = true;
            }
            FramePresentStatus::DeviceLost => {
                if let Ok(efs) = self.session_fsm.transition(SessionEvent::VulkanDeviceLost) {
                    self.apply_session_effects(efs);
                }
            }
        }
    }

    fn process_input(&mut self, events: &mut Vec<InputEvent>) {
        let vp = self.scene.viewport();
        let mut pending_rel = Vec2::ZERO;
        let mut pending_abs: Option<Vec2> = None;

        let flush_motion = |this: &mut Self, rel: &mut Vec2, abs: &mut Option<Vec2>| {
            if let Some(pos) = abs.take() {
                this.move_cursor(pos, vp);
            }
            if *rel != Vec2::ZERO {
                let d = *rel;
                *rel = Vec2::ZERO;
                if !this.ui.capture_open
                    && !this.ui.settings_open
                    && matches!(
                        this.wayland.pointer_constraint(),
                        PointerConstraintState::Locked(_)
                    )
                {
                    this.wayland.send_relative_motion(d.x, d.y);
                } else {
                    this.move_cursor(this.cursor + d, vp);
                    if !this.ui.capture_open && !this.ui.settings_open {
                        this.wayland.send_relative_motion(d.x, d.y);
                    }
                }
            }
        };

        for ev in events.drain(..) {
            match ev {
                InputEvent::Motion { dx, dy } => pending_rel += Vec2::new(dx, dy),
                InputEvent::MotionAbs { nx, ny } => {
                    pending_abs = Some(Vec2::new(
                        nx * self.scene.screen_size.x,
                        ny * self.scene.screen_size.y,
                    ));
                }
                InputEvent::Axis { v, h } => {
                    flush_motion(self, &mut pending_rel, &mut pending_abs);
                    if !self.ui.capture_open && !self.ui.settings_open {
                        self.wayland.send_pointer_axis(v, h);
                    }
                }
                InputEvent::Button { code, pressed } => {
                    flush_motion(self, &mut pending_rel, &mut pending_abs);
                    self.handle_button(MouseButton::from_evdev(code), pressed);
                }
                InputEvent::Key { scancode, pressed } => {
                    flush_motion(self, &mut pending_rel, &mut pending_abs);
                    self.handle_key(scancode, pressed);
                }
            }
        }
        flush_motion(self, &mut pending_rel, &mut pending_abs);
    }

    fn move_cursor(&mut self, target: Vec2, vp: Extent2D) {
        let mut clamped = target.clamp(Vec2::ZERO, self.scene.screen_size);
        if !self.ui.capture_open
            && !self.ui.settings_open
            && self.active_drag.is_none()
            && let PointerConstraintState::Confined(confined_key) =
                self.wayland.pointer_constraint()
        {
            clamped = self.scene.clamp_to_surface(confined_key, clamped);
        }
        let old = self.cursor;
        self.cursor = clamped;
        let pad = self.cfg.motion.cursor_size + 12.0;
        self.renderer.push_damage_rect(DamageRect::from_f32_bounds(
            old.x.min(clamped.x),
            old.y.min(clamped.y),
            old.x.max(clamped.x),
            old.y.max(clamped.y),
            pad,
            vp,
        ));

        if self.ui.capture_open {
            self.ui.update_region_drag(clamped, self.scene.screen_size);
            return;
        }
        if let Some((dk, drag)) = self.active_drag
            && let Some(w) = self.scene.windows.get_mut(&dk)
        {
            match drag {
                DragData::Move { grab_offset } => {
                    let old_b = w.cached_bounds;
                    w.position = clamped - grab_offset;
                    w.cached_bounds = w.bounds(vp);
                    let nb = w.cached_bounds;
                    self.wayland
                        .set_window_position(dk, w.position.x as i32, w.position.y as i32);
                    self.scene.damage(old_b);
                    self.scene.damage(nb);
                }
                DragData::Resize {
                    anchor,
                    start_ptr,
                    start_size,
                    left,
                    top,
                } => {
                    let d = clamped - start_ptr;
                    let (nw, nh) = (
                        (start_size.x + if left { -d.x } else { d.x })
                            .max(240.0)
                            .round() as i32,
                        (start_size.y + if top { -d.y } else { d.y })
                            .max(160.0)
                            .round() as i32,
                    );
                    let ts = Vec2::new(nw as f32, nh as f32);
                    let new_pos = Vec2::new(
                        if left { anchor.x - ts.x } else { anchor.x },
                        if top { anchor.y - ts.y } else { anchor.y },
                    );
                    let old_b = w.cached_bounds;
                    w.resize_preview = Some((new_pos, ts, left, top));
                    w.resize_finishing = None;
                    w.cached_bounds = w.bounds(vp);
                    let nb = w.cached_bounds;
                    w.pending_resize = Some((nw, nh));
                    if (!w.resize_in_flight || w.last_resize.elapsed() >= Duration::from_millis(16))
                        && w.configured_size != Some(ts)
                    {
                        w.configured_size = Some(ts);
                        w.resize_in_flight = true;
                        w.last_resize = Instant::now();
                        self.wayland.configure_window(dk, nw, nh, true);
                    }
                    self.scene.damage(old_b);
                    self.scene.damage(nb);
                    self.ui.dirty = true;
                }
            }
            return;
        }
        if let Some(grab) = self.grab_target
            && !self.wayland.is_dragging()
        {
            let local = self.scene.local_coords_for(grab, clamped);
            self.wayland.update_pointer(Some(grab), local);
            return;
        }
        if self.ui.settings_open {
            return;
        }
        match self.scene.topmost_hit(clamped) {
            Some((key, local)) => {
                if !self.wayland.is_dragging()
                    && !self.scene.has_exclusive_layer()
                    && self.scene.focused_layer.is_none()
                    && let Some(root_key) = self.scene.root_window_for(key)
                    && self.scene.focused != Some(root_key)
                {
                    self.scene.focused = Some(root_key);
                    self.wayland.set_keyboard_focus(Some(root_key));
                }
                self.wayland.update_pointer(Some(key), local);
            }
            None => self.wayland.update_pointer(None, Vec2::ZERO),
        }
    }

    fn begin_move_window(&mut self, key: WindowKey) {
        self.scene.raise_window(key);
        self.scene.focused = Some(key);
        if !self.scene.has_exclusive_layer() {
            self.scene.focused_layer = None;
            self.wayland.set_keyboard_focus(Some(key));
        }
        if let Some(w) = self.scene.windows.get(&key) {
            self.active_drag = Some((
                key,
                DragData::Move {
                    grab_offset: self.cursor - w.position,
                },
            ));
            self.grab_target = None;
            self.pressed_targets.clear();
        }
    }

    fn begin_resize_window(&mut self, key: WindowKey, left: bool, top: bool) {
        self.scene.raise_window(key);
        self.scene.focused = Some(key);
        if !self.scene.has_exclusive_layer() {
            self.scene.focused_layer = None;
            self.wayland.set_keyboard_focus(Some(key));
        }
        if let Some(w) = self.scene.windows.get(&key) {
            let dpos = w.display_pos();
            let dsize = w.display_size();
            let anchor = Vec2::new(
                if left { dpos.x + dsize.x } else { dpos.x },
                if top { dpos.y + dsize.y } else { dpos.y },
            );
            self.active_drag = Some((
                key,
                DragData::Resize {
                    anchor,
                    start_ptr: self.cursor,
                    start_size: dsize,
                    left,
                    top,
                },
            ));
            self.grab_target = None;
            self.pressed_targets.clear();
            self.ui.dirty = true;
        }
    }

    fn handle_button(&mut self, btn: MouseButton, pressed: bool) {
        if pressed {
            let act = self.ui.hit_test(self.cursor);
            if act != UiAction::None {
                self.run_ui_action(act);
                return;
            }
        }
        if self.ui.capture_open {
            if !pressed {
                let valid = self.ui.selection_rect().is_some();
                if matches!(
                    self.ui.region_drag,
                    RegionDrag::Creating { .. }
                        | RegionDrag::Moving { .. }
                        | RegionDrag::Resizing { .. }
                ) && let Ok(efs) = self
                    .capture_fsm
                    .transition(CaptureUiEvent::EndDrag, &SelGuard(valid))
                {
                    for &e in efs {
                        if e == CaptureUiEffect::ClearSelection {
                            self.ui.drag_start = None;
                            self.ui.drag_end = None;
                        }
                    }
                }
                self.ui.region_drag = RegionDrag::None;
                self.ui.dirty = true;
                return;
            }
            if self.mods.alt()
                && let Some([x0, y0, x1, y1]) = self.ui.selection_rect()
            {
                self.ui.capture_scope = CaptureScope::Region;
                if btn == MouseButton::Left {
                    self.ui.region_drag = RegionDrag::Moving {
                        grab_offset: self.cursor - Vec2::new(x0, y0),
                        size: Vec2::new(x1 - x0, y1 - y0),
                    };
                } else if btn == MouseButton::Right {
                    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
                    let anchor = Vec2::new(
                        if self.cursor.x < cx { x1 } else { x0 },
                        if self.cursor.y < cy { y1 } else { y0 },
                    );
                    self.ui.region_drag = RegionDrag::Resizing { anchor };
                }
                return;
            }
            if btn == MouseButton::Left {
                self.ui.region_drag = RegionDrag::PendingNew {
                    origin: self.cursor,
                };
                let _ = self
                    .capture_fsm
                    .transition(CaptureUiEvent::BeginDrag, &SelGuard(false));
            } else if btn == MouseButton::Right {
                self.close_capture_hud();
            }
            return;
        }
        if pressed
            && self.mods.alt()
            && matches!(btn, MouseButton::Left | MouseButton::Right)
            && let Some((hit_key, _)) = self.scene.topmost_hit(self.cursor)
            && let Some(key) = self.scene.root_window_for(hit_key)
        {
            self.wayland.sync_modifiers(self.mods.mods);
            if btn == MouseButton::Left {
                self.begin_move_window(key);
            } else if let Some(w) = self.scene.windows.get(&key) {
                let mid = w.center();
                let (left, top) = (self.cursor.x < mid.x, self.cursor.y < mid.y);
                self.begin_resize_window(key, left, top);
            }
            return;
        }
        if !pressed && self.active_drag.is_some() {
            if let Some((
                dk,
                DragData::Resize {
                    anchor, left, top, ..
                },
            )) = self.active_drag.take()
                && let Some(w) = self.scene.windows.get_mut(&dk)
            {
                let target = w.pending_resize.take().unwrap_or((
                    w.display_size().x.round() as i32,
                    w.display_size().y.round() as i32,
                ));
                w.configured_size = Some(Vec2::new(target.0 as f32, target.1 as f32));
                w.resize_in_flight = false;
                w.resize_finishing = Some((Instant::now(), anchor, left, top));
                self.wayland.configure_window(dk, target.0, target.1, false);
                self.ui.dirty = true;
            } else {
                self.active_drag = None;
            }
            return;
        }
        // While pointer lock is active, route button events directly to the locked surface
        // without hit-testing the frozen cursor or sending spurious `wl_pointer::motion`.
        if !self.ui.settings_open
            && let PointerConstraintState::Locked(locked_key) = self.wayland.pointer_constraint()
        {
            if pressed {
                self.pressed_targets.insert(btn, locked_key);
                self.wayland
                    .send_pointer_button(Some(locked_key), u32::from(btn.to_evdev()), true);
            } else {
                let target = self.pressed_targets.remove(&btn).unwrap_or(locked_key);
                self.wayland
                    .send_pointer_button(Some(target), u32::from(btn.to_evdev()), false);
            }
            return;
        }
        if pressed {
            if let Some((key, local)) = self.scene.topmost_hit(self.cursor) {
                if let Some(kb) = self.scene.layer_keyboard_interactivity(key) {
                    if kb >= 1 {
                        let eff = self.scene.set_focused_layer(Some(key));
                        self.wayland.set_keyboard_focus(eff);
                    }
                } else if let Some(root_key) = self.scene.root_window_for(key) {
                    self.scene.raise_window(root_key);
                    self.scene.focused = Some(root_key);
                    let eff = self.scene.set_focused_layer(None);
                    self.wayland.set_keyboard_focus(eff);
                }
                if self.wayland.focused_ptr() != Some(key) {
                    self.wayland.update_pointer(Some(key), local);
                }
                if self.grab_target.is_none() {
                    self.grab_target = Some(key);
                }
                self.pressed_targets.insert(btn, key);
                self.wayland
                    .send_pointer_button(Some(key), u32::from(btn.to_evdev()), true);
            }
        } else {
            if self.wayland.is_dragging() {
                self.wayland.finish_drag();
                self.pressed_targets.clear();
                self.grab_target = None;
                return;
            }
            if let Some(target) = self.pressed_targets.remove(&btn) {
                self.wayland
                    .send_pointer_button(Some(target), u32::from(btn.to_evdev()), false);
            }
            if self.pressed_targets.is_empty() {
                self.grab_target = None;
            }
        }
    }

    fn force_kill_target(&mut self, key: WindowKey) {
        let cid = key.parts().0;
        let xwl_pid = self.xwl.as_ref().and_then(XwaylandManager::pid);
        let poll = &self.poll;
        let mut collector = CommitCollector {
            pending: &mut self.pending_commits,
            toasts: &mut self.pending_toasts,
            cursor_changed: &mut self.cursor_vis_dirty,
        };
        match self
            .wayland
            .force_kill_client(cid, xwl_pid, &mut collector, |fd| {
                let _ = poll.deregister(fd);
            }) {
            Some((true, title)) => {
                self.flush_commits();
                self.flush_scene_requests();
                self.renderer.invalidate_all();
                self.ui.show_toast(format!("Killed: {title}"));
            }
            Some((false, title)) => {
                self.wayland.close_window(key);
                self.ui.show_toast(format!("Close sent (X11): {title}"));
            }
            None => {
                self.scene
                    .on_wayland_event(CompositorWaylandEvent::ClientDisconnected(cid));
                self.renderer.invalidate_all();
                self.ui.show_toast("Client already gone");
            }
        }
    }

    fn force_kill_focused(&mut self) {
        let target = self.scene.focused.or_else(|| {
            self.scene
                .topmost_hit(self.cursor)
                .and_then(|(k, _)| self.scene.root_window_for(k))
        });
        let Some(key) = target else {
            self.ui.show_toast("No focused window");
            return;
        };
        self.force_kill_target(key);
    }

    fn handle_close_window_escalating(&mut self) {
        let Some(key) = self.scene.effective_keyboard_focus() else {
            return;
        };
        let now = Instant::now();
        let count = match self.close_attempts {
            Some((prev_key, c, at))
                if prev_key == key && now.duration_since(at) <= CLOSE_ESCALATION_WINDOW =>
            {
                c + 1
            }
            _ => 1,
        };
        if count >= 3 {
            self.close_attempts = None;
            self.force_kill_target(key);
        } else {
            self.close_attempts = Some((key, count, now));
            self.wayland.close_window(key);
            if count == 2 {
                self.ui.show_toast("Closing… (press again to force kill)");
            }
        }
    }

    fn handle_key(&mut self, sc: u16, pressed: bool) {
        let (action, mods_changed) = self.mods.update(sc, pressed);
        let mods = self.mods.mods;
        if pressed
            && matches!(sc, 56 | 100)
            && !self.ui.capture_open
            && !self.ui.settings_open
            && !self.scene.has_exclusive_layer()
            && self.scene.focused_layer.is_none()
            && !matches!(
                self.wayland.pointer_constraint(),
                PointerConstraintState::Locked(_)
            )
            && let Some((hit_key, _)) = self.scene.topmost_hit(self.cursor)
            && let Some(key) = self.scene.root_window_for(hit_key)
            && self.scene.focused != Some(key)
        {
            self.scene.raise_window(key);
            self.scene.focused = Some(key);
            self.wayland.set_keyboard_focus(Some(key));
        }
        if !self.wayland.shortcuts_inhibited() {
            let fired = self
                .wayland
                .fire_global_shortcuts(mods.depressed, sc, pressed);
            if let Some(first) = fired.into_iter().next() {
                self.ui.show_toast(format!("Bind: {first}"));
            }
        }
        if self.ui.capture_open && pressed {
            match sc {
                1 => self.close_capture_hud(),
                28 | 57 => self.execute_capture(),
                _ => {}
            }
            if mods_changed {
                self.wayland.sync_modifiers(mods);
            }
            return;
        }
        if self.ui.settings_open && pressed && sc == 1 {
            self.ui.settings_open = false;
            self.ui.dirty = true;
            if mods_changed {
                self.wayland.sync_modifiers(mods);
            }
            return;
        }
        if self.wayland.shortcuts_inhibited()
            && !matches!(
                action,
                KeyAction::Exit | KeyAction::ForceKillWindow | KeyAction::CloseWindow
            )
        {
            self.wayland
                .send_key(u32::from(sc), pressed, mods, mods_changed);
            return;
        }
        match action {
            KeyAction::Exit => self.running = false,
            KeyAction::CloseWindow => self.handle_close_window_escalating(),
            KeyAction::ForceKillWindow => self.force_kill_focused(),
            KeyAction::OpenSettings => {
                self.ui.settings_open = !self.ui.settings_open;
                if self.ui.settings_open {
                    self.wayland.unlock_pointer_constraint();
                    self.cursor_vis_dirty = true;
                }
                self.ui.dirty = true;
            }
            KeyAction::OpenCaptureHud => self.open_capture_hud(),
            KeyAction::ToggleRecording => self.toggle_recording(true, None),
            KeyAction::SaveReplay => {
                if let Some(ref rec) = self.recorder {
                    if !rec.is_direct() {
                        let name = rec.save_replay();
                        self.ui.show_toast(format!("Saved {name}"));
                    }
                } else {
                    self.toggle_recording(false, None);
                }
            }
            KeyAction::SpawnTerminal => {
                let _ = Command::new("mari-terminal").spawn();
            }
            KeyAction::ToggleFullscreen => {
                let (vp, screen_size) = (self.scene.viewport(), self.scene.screen_size);
                let mut fs_update = None;
                if let Some(f) = self.scene.focused
                    && let Some(w) = self.scene.windows.get_mut(&f)
                {
                    w.resize_preview = None;
                    w.resize_finishing = None;
                    w.fullscreen = !w.fullscreen;
                    if w.fullscreen {
                        w.saved_rect = Some((w.position, w.pres.size));
                        w.position = Vec2::ZERO;
                        w.pres.size = screen_size;
                    } else if let Some((p, s)) = w.saved_rect.take() {
                        w.position = p;
                        w.pres.size = s;
                    }
                    w.cached_bounds = w.bounds(vp);
                    let (nw, nh) = (w.pres.size.x as i32, w.pres.size.y as i32);
                    fs_update = Some((f, w.fullscreen, nw, nh));
                    self.scene.damage_all();
                    self.renderer.invalidate_all();
                    self.ui.dirty = true;
                }
                if let Some((f, is_fs, nw, nh)) = fs_update {
                    self.wayland.set_window_fullscreen(f, is_fs);
                    self.wayland.configure_window(f, nw, nh, false);
                }
                let ws = self.scene.active_workspace;
                self.sync_workspace_state(ws);
            }
            KeyAction::ToggleDamageOverlay => {
                self.cfg.display.show_damage_overlay = !self.cfg.display.show_damage_overlay;
                self.ui.show_toast(if self.cfg.display.show_damage_overlay {
                    "Damage debug: ON"
                } else {
                    "Damage debug: OFF"
                });
                self.renderer.invalidate_all();
            }
            KeyAction::CycleFocusedLayer => {
                if let Some(next) = self.scene.cycle_focused_layer() {
                    self.ui.show_toast(format!("Layer: {}", next.label()));
                }
            }
            KeyAction::SwitchWorkspace(ws) => {
                let carried = self.active_drag.map(|(dk, _)| dk);
                if let Some(dk) = carried
                    && let Some(w) = self.scene.windows.get_mut(&dk)
                {
                    w.workspace = ws;
                }
                let f = self.scene.switch_workspace(ws);
                if let Some(dk) = carried {
                    self.scene.raise_window(dk);
                    self.scene.focused = Some(dk);
                    self.wayland.set_keyboard_focus(Some(dk));
                } else {
                    self.wayland.set_keyboard_focus(f);
                }
                self.sync_workspace_state(ws);
            }
            KeyAction::MoveToWorkspace(ws) => {
                if let Some(f) = self.scene.focused
                    && let Some(w) = self.scene.windows.get_mut(&f)
                {
                    w.workspace = ws;
                }
                let eff = self.scene.switch_workspace(ws);
                self.wayland.set_keyboard_focus(eff);
                self.sync_workspace_state(ws);
            }
            KeyAction::None => self
                .wayland
                .send_key(u32::from(sc), pressed, mods, mods_changed),
        }
        if mods_changed {
            self.wayland.sync_modifiers(mods);
        }
    }

    fn run_ui_action(&mut self, act: UiAction) {
        match act {
            UiAction::ToggleTheme => {
                self.cfg.theme = self.cfg.theme.next();
                self.bg_dirty = true;
            }
            UiAction::CyclePresentMode => {
                self.cfg.display.present_mode = self.cfg.display.present_mode.next();
                if let Err(e) = self
                    .renderer
                    .reconfigure_present_mode(self.cfg.display.present_mode)
                {
                    error!("Present mode reconfigure failed: {e}");
                }
                self.bg_dirty = true;
                self.ui.show_toast(format!(
                    "Present: {}",
                    self.cfg.display.present_mode.label()
                ));
            }
            UiAction::CycleReflex => {
                self.cfg.display.reflex = self.cfg.display.reflex.next();
                self.renderer
                    .device
                    .reflex_apply_mode(&self.renderer.swapchain, self.cfg.display.reflex);
                self.ui
                    .show_toast(format!("Latency: {}", self.cfg.display.reflex.label()));
            }
            UiAction::ToggleVrr => self.cfg.display.vrr_enabled = !self.cfg.display.vrr_enabled,
            UiAction::ToggleTilt => {
                self.cfg.motion.tilt_enabled = !self.cfg.motion.tilt_enabled;
                self.scene.damage_all();
            }
            UiAction::ToggleDamageOverlay => {
                self.cfg.display.show_damage_overlay = !self.cfg.display.show_damage_overlay;
                self.renderer.invalidate_all();
            }
            UiAction::ToggleIncremental => {
                self.cfg.display.incremental_present = !self.cfg.display.incremental_present
            }
            UiAction::ToggleCursorInCapture => {
                self.cfg.capture.include_cursor = !self.cfg.capture.include_cursor
            }
            UiAction::ToggleHudInCapture => {
                self.cfg.capture.include_hud = !self.cfg.capture.include_hud
            }
            UiAction::AdjustCornerRadius(d) => {
                self.cfg.motion.corner_radius =
                    (self.cfg.motion.corner_radius + d).clamp(0.0, 36.0);
                self.scene.damage_all();
            }
            UiAction::AdjustMaxTilt(d) => {
                self.cfg.motion.max_yaw = (self.cfg.motion.max_yaw + d).clamp(0.0, 0.24);
                self.cfg.motion.max_pitch = (self.cfg.motion.max_pitch + d * 0.75).clamp(0.0, 0.20);
            }
            UiAction::AdjustCaptureFps(d) => {
                self.cfg.capture.fps = (self.cfg.capture.fps as i32 + d).clamp(30, 120) as u32
            }
            UiAction::CycleFocusedLayer => {
                if let Some(l) = self.scene.cycle_focused_layer() {
                    self.ui.show_toast(format!("Layer: {}", l.label()));
                }
            }
            UiAction::SaveConfig => match self.cfg.save_atomic(&self.cfg_path) {
                Ok(()) => self.ui.show_toast("Saved noir.toml"),
                Err(e) => self.ui.show_toast(format!("Save err: {e}")),
            },
            UiAction::CloseSettings => {
                self.ui.settings_open = !self.ui.settings_open;
                if self.ui.settings_open {
                    self.wayland.unlock_pointer_constraint();
                    self.cursor_vis_dirty = true;
                }
            }
            UiAction::CaptureSetScope(s) => self.ui.capture_scope = s,
            UiAction::CaptureSetKind(k) => self.ui.capture_kind = k,
            UiAction::CaptureExecute => self.execute_capture(),
            UiAction::CaptureClose => self.close_capture_hud(),
            UiAction::RecTogglePause => {
                if let Some(ref mut r) = self.recorder {
                    let p = r.toggle_pause();
                    self.ui.show_toast(if p {
                        "Recording paused"
                    } else {
                        "Recording resumed"
                    });
                }
            }
            UiAction::RecStop => self.toggle_recording(true, None),
            UiAction::None => {}
        }
        self.ui.dirty = true;
    }

    fn open_capture_hud(&mut self) {
        if self.ui.capture_open {
            return;
        }
        self.wayland.unlock_pointer_constraint();
        self.cursor_vel = Vec2::ZERO;
        let items = self.scene.draw_items(&self.cfg.motion, self.cfg.theme);
        let ui_slice = if self.cfg.capture.include_hud {
            self.last_ui_instances.as_slice()
        } else {
            &[]
        };
        let cursor = self
            .cfg
            .capture
            .include_cursor
            .then_some((self.cursor, self.cfg.motion.cursor_size));
        if let Ok(cap) = self.renderer.capture_offscreen(
            self.start.elapsed().as_secs_f32(),
            self.cfg.theme,
            &items,
            ui_slice,
            cursor,
        ) {
            self.frozen_capture = Some(cap);
            self.ui.capture_open = true;
            self.ui.region_drag = RegionDrag::None;
            self.ui.dirty = true;
            self.cursor_vis_dirty = true;
            let _ = self
                .capture_fsm
                .transition(CaptureUiEvent::OpenHud, &SelGuard(false));
        }
    }

    fn close_capture_hud(&mut self) {
        self.ui.capture_open = false;
        self.ui.region_drag = RegionDrag::None;
        self.frozen_capture = None;
        self.cursor_vel = Vec2::ZERO;
        self.cursor_vis_dirty = true;
        let _ = self
            .capture_fsm
            .transition(CaptureUiEvent::Cancel, &SelGuard(false));
        self.renderer.invalidate_all();
    }

    fn execute_capture(&mut self) {
        let region_f = if self.ui.capture_scope == CaptureScope::Region {
            self.ui.selection_rect()
        } else {
            None
        };
        let ext = self.renderer.extent();
        let region_u = region_f.map(|[sx0, sy0, sx1, sy1]| {
            let x = (sx0.max(0.0) as u32).min(ext.width.saturating_sub(2));
            let y = (sy0.max(0.0) as u32).min(ext.height.saturating_sub(2));
            let w = (sx1 as u32).clamp(x + 2, ext.width) - x;
            let h = (sy1 as u32).clamp(y + 2, ext.height) - y;
            [x, y, w, h]
        });
        if self.ui.capture_kind == CaptureKind::Video {
            self.close_capture_hud();
            self.toggle_recording(true, region_u);
            return;
        }
        if let Some(cap) = self.frozen_capture.take() {
            let [x0, y0, w, h] = region_u.unwrap_or([0, 0, cap.extent.width, cap.extent.height]);
            let clip = PendingClipboardPayload::new_pending();
            self.wayland
                .set_internal_clipboard("image/png", clip.clone());
            if let Ok(rgba) = self.renderer.readback_region(&cap, x0, y0, w, h) {
                let name = save_screenshot_async(
                    rgba,
                    w,
                    h,
                    clip,
                    self.cfg.capture.output_screenshots.clone(),
                );
                self.ui.show_toast(format!("Saved {name}"));
            }
        }
        self.ui.capture_open = false;
        self.ui.region_drag = RegionDrag::None;
        self.cursor_vel = Vec2::ZERO;
        self.cursor_vis_dirty = true;
        let _ = self
            .capture_fsm
            .transition(CaptureUiEvent::ExecuteCapture, &SelGuard(true));
        self.renderer.invalidate_all();
    }

    fn toggle_recording(&mut self, direct: bool, region: Option<[u32; 4]>) {
        self.renderer.clear_live_capture();
        if self.recorder.is_some() {
            if let Ok(efs) = self
                .rec_fsm
                .transition(RecordingEvent::Stop, &RecGuard(direct))
            {
                for &e in efs {
                    if e == RecordingEffect::JoinEncoder
                        && let Some(r) = self.recorder.take()
                    {
                        r.stop();
                    }
                }
            }
            self.last_rec_sec = u64::MAX;
            self.ui.show_toast("Recording saved");
            return;
        }
        let ev = if direct {
            RecordingEvent::StartDirect
        } else {
            RecordingEvent::StartReplay
        };
        if self.rec_fsm.transition(ev, &RecGuard(direct)).is_err() {
            return;
        }
        match VideoRecorder::start(&self.renderer, &self.cfg.capture, direct, region) {
            Ok(rec) => {
                self.recorder = Some(rec);
                self.last_rec_sec = u64::MAX;
                self.bg_dirty = true;
                self.renderer.invalidate_all();
                let _ = self
                    .rec_fsm
                    .transition(RecordingEvent::EncoderReady, &RecGuard(direct));
                self.ui.show_toast(if region.is_some() {
                    "Recording region"
                } else if direct {
                    "Recording screen"
                } else {
                    "Replay buffer on"
                });
            }
            Err(e) => {
                error!("Recorder start failed: {e}");
                let _ = self
                    .rec_fsm
                    .transition(RecordingEvent::EncoderFailed, &RecGuard(direct));
                self.ui.show_toast("Recording error");
            }
        }
    }

    fn flush_scene_requests(&mut self) {
        if let Some(ws) = self.scene.pending_workspace.take() {
            let f = self.scene.switch_workspace(ws);
            self.wayland.set_keyboard_focus(f);
            self.sync_workspace_state(ws);
        }
        if let Some(f) = self.scene.pending_focus.take() {
            self.wayland.set_keyboard_focus(f);
        }
        for (k, w, h) in self.scene.pending_layer_configures.drain(..) {
            self.wayland.configure_layer(k, w, h);
        }
        for k in self.scene.close_requests.drain(..) {
            self.wayland.close_window(k);
        }
        for (k, x, y) in self.scene.pos_updates.drain(..) {
            self.wayland.set_window_position(k, x, y);
        }
    }

    fn flush_commits(&mut self) {
        let events: Vec<_> = std::mem::take(&mut self.pending_commits);
        for ev in events {
            match ev {
                CompositorWaylandEvent::WindowCommitted {
                    key,
                    width,
                    height,
                    buffer_scale,
                    window_geometry,
                    viewport_source,
                    viewport_destination,
                    input_region,
                    damage,
                    buffer_id,
                    buffer_gen,
                    buffer,
                    explicit_sync: _,
                    release_point,
                } => {
                    if let Some(id) = buffer_id {
                        self.frame_has_client_commit = true;
                        self.renderer.upload_buffer(
                            BufferKey {
                                client_id: key.parts().0,
                                buffer_id: id,
                                generation: buffer_gen,
                            },
                            buffer,
                        );
                    }
                    if let Some(pt) = release_point {
                        self.wayland.defer_release_point(pt);
                    }
                    if let Some((x, y, follow)) = self.scene.apply_window_commit(
                        key,
                        width,
                        height,
                        buffer_scale,
                        window_geometry,
                        viewport_source,
                        viewport_destination,
                        input_region,
                        damage,
                        buffer_id,
                        buffer_gen,
                        self.active_drag,
                    ) {
                        self.wayland.set_window_position(key, x, y);
                        if let Some((w, h)) = follow {
                            self.wayland.configure_window(key, w, h, true);
                        }
                    }
                }
                CompositorWaylandEvent::LayerCommitted(mut c) => {
                    let buf = c.buffer.take();
                    if let Some(pt) = c.release_point.take() {
                        self.wayland.defer_release_point(pt);
                    }
                    if let Some(id) = c.buffer_id {
                        self.frame_has_client_commit = true;
                        self.renderer.upload_buffer(
                            BufferKey {
                                client_id: c.key.parts().0,
                                buffer_id: id,
                                generation: c.buffer_gen,
                            },
                            buf,
                        );
                    }
                    self.scene.apply_layer_commit(c);
                }
                CompositorWaylandEvent::PopupCommitted {
                    key,
                    width,
                    height,
                    buffer_scale,
                    window_geometry,
                    viewport_source,
                    viewport_destination,
                    buffer_id,
                    buffer_gen,
                    buffer,
                    explicit_sync: _,
                    release_point,
                    ..
                } => {
                    if let Some(id) = buffer_id {
                        self.frame_has_client_commit = true;
                        self.renderer.upload_buffer(
                            BufferKey {
                                client_id: key.parts().0,
                                buffer_id: id,
                                generation: buffer_gen,
                            },
                            buffer,
                        );
                    }
                    if let Some(pt) = release_point {
                        self.wayland.defer_release_point(pt);
                    }
                    self.scene.apply_popup_commit(
                        key,
                        width,
                        height,
                        buffer_scale,
                        window_geometry,
                        viewport_source,
                        viewport_destination,
                        buffer_id,
                        buffer_gen,
                    );
                }
                CompositorWaylandEvent::SubsurfaceCommitted {
                    key,
                    parent,
                    position,
                    width,
                    height,
                    buffer_scale,
                    viewport_source,
                    viewport_destination,
                    input_region,
                    buffer_id,
                    buffer_gen,
                    buffer,
                    explicit_sync: _,
                    release_point,
                    ..
                } => {
                    if let Some(id) = buffer_id {
                        self.frame_has_client_commit = true;
                        self.renderer.upload_buffer(
                            BufferKey {
                                client_id: key.parts().0,
                                buffer_id: id,
                                generation: buffer_gen,
                            },
                            buffer,
                        );
                    }
                    if let Some(pt) = release_point {
                        self.wayland.defer_release_point(pt);
                    }
                    self.scene.apply_subsurface_commit(
                        key,
                        parent,
                        position,
                        width,
                        height,
                        buffer_scale,
                        viewport_source,
                        viewport_destination,
                        input_region,
                        buffer_id,
                        buffer_gen,
                    );
                }
                CompositorWaylandEvent::CursorPositionHint { key, local } => {
                    if matches!(
                        self.wayland.pointer_constraint(),
                        PointerConstraintState::Locked(lk) if lk == key
                    ) && let Some(pos) = self.scene.screen_pos_for_local(key, local)
                    {
                        let clamped = pos.clamp(Vec2::ZERO, self.scene.screen_size);
                        self.damage_cursor_now();
                        self.cursor = clamped;
                        self.prev_cursor = clamped;
                        self.cursor_vel = Vec2::ZERO;
                        self.damage_cursor_now();
                    }
                }
                CompositorWaylandEvent::ToplevelMoveRequested(key) => {
                    if self.scene.windows.contains_key(&key) {
                        self.begin_move_window(key);
                    }
                }
                CompositorWaylandEvent::ToplevelResizeRequested { key, edges } => {
                    if self.scene.windows.contains_key(&key) {
                        let left = (edges & 4) != 0;
                        let top = (edges & 1) != 0;
                        self.begin_resize_window(key, left, top);
                    }
                }
                CompositorWaylandEvent::BufferDestroyed {
                    client_id,
                    buffer_id,
                    buffer_gen,
                } => self.renderer.evict_buffer(client_id, buffer_id, buffer_gen),
                CompositorWaylandEvent::ClientDisconnected(cid) => {
                    self.client_tokens.remove(&cid);
                    self.renderer.evict_client(cid);
                    let poll = &self.poll;
                    let tokens = &mut self.tokens;
                    self.syncobj_fds.retain(|&tok, (k, fd)| {
                        if k.parts().0 == cid {
                            let _ = poll.deregister(&*fd);
                            tokens.remove(tok);
                            false
                        } else {
                            true
                        }
                    });
                    self.scene
                        .on_wayland_event(CompositorWaylandEvent::ClientDisconnected(cid));
                }
                other => self.scene.on_wayland_event(other),
            }
        }
    }

    fn reload_config(&mut self) {
        let Some(next) = self.cfg_watch.as_ref().and_then(ConfigWatcher::poll_reload) else {
            return;
        };
        if next.display.present_mode != self.cfg.display.present_mode
            && let Err(e) = self
                .renderer
                .reconfigure_present_mode(next.display.present_mode)
        {
            error!("Hot-reload present mode failed: {e}");
        }
        self.renderer
            .device
            .reflex_apply_mode(&self.renderer.swapchain, next.display.reflex);
        self.wayland.update_shortcut_rules(next.shortcuts.clone());
        self.scene.apply_window_rules(&next);
        let _ = self
            .bg_timer
            .set_interval(interval_for(next.display.background_fps));
        self.cfg = next;
        self.bg_dirty = true;
        self.ui.dirty = true;
    }

    fn register_syncobj_waits(&mut self) {
        for (k, fd) in self.wayland.take_pending_syncobj_waits() {
            let tok = self.tokens.alloc(EventKind::Syncobj(k));
            if self.poll.register(&fd, tok, Interest::READABLE).is_ok() {
                self.syncobj_fds.insert(tok, (k, fd));
            } else {
                self.tokens.remove(tok);
            }
        }
    }

    fn reregister_clients(&self) {
        for cid in self.wayland.all_client_ids() {
            if let (Some(fd), Some(&tok)) =
                (self.wayland.client_fd(cid), self.client_tokens.get(&cid))
            {
                let mut int = Interest::READABLE.or(Interest::EDGE_TRIGGERED);
                if self.wayland.client_wants_write(cid) {
                    int = int.or(Interest::WRITABLE);
                }
                let _ = self.poll.reregister(fd, tok, int);
            }
        }
    }

    fn process_screencopy(&mut self) {
        let reqs = self.wayland.take_pending_screencopy();
        if reqs.is_empty() {
            return;
        }
        let items = self.scene.draw_items(&self.cfg.motion, self.cfg.theme);
        let ui_slice = if self.cfg.capture.include_hud {
            self.last_ui_instances.as_slice()
        } else {
            &[]
        };
        let cursor = self
            .cfg
            .capture
            .include_cursor
            .then_some((self.cursor, self.cfg.motion.cursor_size));
        let Ok(cap) = self.renderer.capture_offscreen(
            self.start.elapsed().as_secs_f32(),
            self.cfg.theme,
            &items,
            ui_slice,
            cursor,
        ) else {
            return;
        };
        for r in reqs {
            let [rx, ry, rw, rh] =
                r.region
                    .unwrap_or([0, 0, cap.extent.width as i32, cap.extent.height as i32]);
            let (x, y) = (
                (rx.max(0) as u32).min(cap.extent.width.saturating_sub(1)),
                (ry.max(0) as u32).min(cap.extent.height.saturating_sub(1)),
            );
            let (w, h) = (
                (rw.max(1) as u32).min(cap.extent.width - x),
                (rh.max(1) as u32).min(cap.extent.height - y),
            );
            if let Ok(rgba) = self.renderer.readback_region(&cap, x, y, w, h) {
                self.wayland.finish_screencopy(r, &rgba);
            }
        }
    }

    fn update_pace_timer(&mut self, streaming: bool, has_work: bool, min_gap: Duration) {
        let elapsed = self.last_present.elapsed();
        let desired = if self.session_fsm.state() != SessionState::Active {
            PaceArm::None
        } else if has_work && elapsed < min_gap {
            let wait = min_gap
                .saturating_sub(elapsed)
                .max(Duration::from_micros(250));
            let _ = self.pace_timer.set_oneshot(wait);
            self.armed_pace = PaceArm::Oneshot;
            return;
        } else if self.animating
            || streaming
            || self.recorder.is_some()
            || self.wayland.has_fifo_barriers()
        {
            PaceArm::Interval(Duration::from_nanos(u64::from(self.refresh_ns)))
        } else if self.renderer.queue.has_in_flight()
            || self.wayland.has_pending_commits()
            || self.wayland.has_pending_frame_callbacks()
            || self.wayland.has_pending_release_points()
        {
            PaceArm::Interval(Duration::from_millis(1))
        } else if self.renderer.device.reflex_has_nonzero_fps() {
            PaceArm::Interval(Duration::from_millis(250))
        } else {
            PaceArm::None
        };
        if desired != self.armed_pace {
            match desired {
                PaceArm::Interval(d) => {
                    let _ = self.pace_timer.set_interval(d);
                }
                PaceArm::None => {
                    let _ = self.pace_timer.disarm();
                }
                PaceArm::Oneshot => {}
            }
            self.armed_pace = desired;
        }
    }

    fn update_watchdog_timer(&mut self) {
        let want =
            self.session_fsm.state() == SessionState::Active && self.wayland.has_mapped_toplevels();
        if want != self.watchdog_armed {
            if want {
                let _ = self.watchdog_timer.set_interval(Duration::from_secs(2));
            } else {
                let _ = self.watchdog_timer.disarm();
            }
            self.watchdog_armed = want;
        }
    }

    fn apply_session_effects(&mut self, effects: &[SessionEffect]) {
        for &e in effects {
            match e {
                SessionEffect::DisarmBackgroundTimer => {
                    let _ = self.bg_timer.disarm();
                }
                SessionEffect::DisarmPaceTimer => {
                    let _ = self.pace_timer.disarm();
                    self.armed_pace = PaceArm::None;
                }
                SessionEffect::ArmBackgroundTimer => {
                    let _ = self
                        .bg_timer
                        .set_interval(interval_for(self.cfg.display.background_fps));
                }
                SessionEffect::MarkBackgroundDirty => self.bg_dirty = true,
                SessionEffect::MarkSceneDirty => self.scene.damage_all(),
                SessionEffect::StopRecording => {
                    if let Some(r) = self.recorder.take() {
                        r.stop();
                    }
                }
                SessionEffect::RequestShutdown => self.running = false,
                SessionEffect::CloseSeat => {
                    let _ = self.seat.close_seat();
                }
            }
        }
    }

    fn handle_seat(&mut self) -> io::Result<()> {
        for ev in self.seat.dispatch()? {
            let me = match ev {
                SeatEvent::Enabled => SessionEvent::SeatEnabled,
                SeatEvent::Disabled => SessionEvent::SeatDisabled,
            };
            if let Ok(efs) = self.session_fsm.transition(me) {
                self.apply_session_effects(efs);
            }
        }
        Ok(())
    }
    fn handle_hotplug(&mut self) -> io::Result<()> {
        for a in self.hotplug.poll_events()? {
            match a {
                HotplugAction::Add(p) => self.attach_input(p),
                HotplugAction::Remove(p) => {
                    if let Some((sdi, fd)) = self.input.remove_by_path(&p) {
                        let _ = self.poll.deregister(&fd);
                        let _ = self.seat.close_device(sdi);
                    }
                }
            }
        }
        Ok(())
    }
    fn scan_input_devices(&mut self) {
        let Ok(entries) = std::fs::read_dir("/dev/input") else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("event") {
                self.attach_input(format!("/dev/input/{name}"));
            }
        }
    }
    fn attach_input(&mut self, path: String) {
        if let Ok((sdi, fd)) = self.seat.open_device(&path) {
            let (id, name) = self.input.add_device(path.clone(), sdi, fd);
            if let Some(d) = self.input.devices.get(&id) {
                let tok = self.tokens.alloc(EventKind::Input(id));
                if self.poll.register(&d.fd, tok, Interest::READABLE).is_err() {
                    self.tokens.remove(tok);
                } else {
                    info!(%path, %name, "Attached input");
                }
            }
        }
    }
}

fn interval_for(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)))
}
