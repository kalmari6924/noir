//! Persistent TOML configuration with atomic save (for the in-compositor Settings UI)
//! and inotify hot-reload.

use noir_macros::CycleEnum;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use serde::{Deserialize, Serialize};
use std::ffi::CStr;
use std::path::{Path, PathBuf};
use tracing::{error, info, warn};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, CycleEnum)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Light => "Section 5",
            Self::Dark => "Noir Dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, CycleEnum)]
#[serde(rename_all = "snake_case")]
pub enum PresentModeSetting {
    FifoLatestReady,
    Fifo,
    FifoRelaxed,
    #[default]
    Mailbox,
    Immediate,
}

impl PresentModeSetting {
    pub const fn label(self) -> &'static str {
        match self {
            Self::FifoLatestReady => "FIFO Lat",
            Self::Fifo => "FIFO",
            Self::FifoRelaxed => "FIFO Rel",
            Self::Mailbox => "Mailbox",
            Self::Immediate => "Immediate",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, CycleEnum)]
#[serde(rename_all = "lowercase")]
pub enum ReflexMode {
    #[default]
    Off,
    On,
    Boost,
}

impl ReflexMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::On => "On",
            Self::Boost => "Boost",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, CycleEnum)]
#[serde(rename_all = "lowercase")]
pub enum LayerOverride {
    #[default]
    Normal,
    Background,
    Bottom,
    Top,
    Overlay,
}

impl LayerOverride {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Background => "Background",
            Self::Bottom => "Bottom",
            Self::Top => "Top",
            Self::Overlay => "Overlay",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NoirConfig {
    pub theme: ThemeMode,
    pub display: DisplayConfig,
    pub motion: MotionConfig,
    pub capture: CaptureConfig,
    pub xwayland: XwaylandConfig,
    pub window_rules: Vec<WindowRule>,
    pub shortcuts: Vec<GlobalShortcutRule>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayConfig {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub refresh_hz: Option<u32>,
    pub present_mode: PresentModeSetting,
    pub reflex: ReflexMode,
    pub vrr_enabled: bool,
    pub show_telemetry: bool,
    pub show_damage_overlay: bool,
    pub incremental_present: bool,
    pub background_fps: u32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            refresh_hz: None,
            present_mode: PresentModeSetting::Mailbox,
            reflex: ReflexMode::Off,
            vrr_enabled: true,
            show_telemetry: true,
            show_damage_overlay: false,
            incremental_present: true,
            background_fps: 30,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionConfig {
    pub tilt_enabled: bool,
    pub max_pitch: f32,
    pub max_yaw: f32,
    pub spring_stiffness: f32,
    pub drag_tilt_scale: f32,
    pub unfocused_tilt_scale: f32,
    pub corner_radius: f32,
    pub border_thickness: f32,
    pub default_window_width: f32,
    pub default_window_height: f32,
    pub cursor_size: f32,
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self {
            tilt_enabled: true,
            max_pitch: 0.06,
            max_yaw: 0.08,
            spring_stiffness: 200.0,
            drag_tilt_scale: 0.00018,
            unfocused_tilt_scale: 0.0,
            corner_radius: 22.0,
            border_thickness: 2.0,
            default_window_width: 1120.0,
            default_window_height: 720.0,
            cursor_size: 16.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub replay_seconds: u32,
    pub prefer_nvenc: bool,
    pub include_cursor: bool,
    pub include_hud: bool,
    pub output_screenshots: Option<String>,
    pub output_videos: Option<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            bitrate_mbps: 24,
            replay_seconds: 30,
            prefer_nvenc: true,
            include_cursor: false,
            include_hud: false,
            output_screenshots: None,
            output_videos: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct XwaylandConfig {
    pub enabled: bool,
    pub binary: String,
}

impl Default for XwaylandConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: String::from("xwayland-satellite"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowRule {
    pub match_app_id: Option<String>,
    pub match_title: Option<String>,
    pub layer: LayerOverride,
    pub region: Option<[i32; 4]>,
    pub input_passthrough: bool,
}

impl WindowRule {
    pub fn matches(&self, app_id: &str, title: &str) -> bool {
        let app_ok = self.match_app_id.as_deref().is_none_or(|needle| {
            needle.is_empty()
                || app_id
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
        });
        let title_ok = self.match_title.as_deref().is_none_or(|needle| {
            needle.is_empty()
                || title
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
        });
        (self.match_app_id.is_some() || self.match_title.is_some()) && app_ok && title_ok
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalShortcutRule {
    pub app_id: String,
    pub id: String,
    pub keys: String,
}

impl NoirConfig {
    pub fn config_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                home.join(".config")
            });
        base.join("noir/noir.toml")
    }

    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    error!(path = %path.display(), "Invalid TOML in noir.toml: {err}");
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                warn!(path = %path.display(), "Failed reading noir.toml: {err}");
                Self::default()
            }
        }
    }

    pub fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized =
            toml::to_string_pretty(self).map_err(|err| std::io::Error::other(err.to_string()))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized)?;
        std::fs::rename(&tmp, path)?;
        info!(path = %path.display(), "Saved noir.toml");
        Ok(())
    }

    pub fn matching_rule(&self, app_id: &str, title: &str) -> Option<&WindowRule> {
        self.window_rules.iter().find(|r| r.matches(app_id, title))
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInotifyHeader {
    watch_descriptor: i32,
    mask: u32,
    cookie: u32,
    name_length: u32,
}

pub struct ConfigWatcher {
    fd: OwnedFd,
    path: PathBuf,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf) -> std::io::Result<Self> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let _ = std::fs::create_dir_all(parent);
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &fd,
            parent,
            WatchFlags::CLOSE_WRITE | WatchFlags::MOVED_TO | WatchFlags::CREATE,
        )?;
        Ok(Self { fd, path })
    }

    pub fn poll_reload(&self) -> Option<NoirConfig> {
        let mut buffer = [0u8; 4096];
        let mut triggered = false;
        let target = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("noir.toml");
        let hdr_sz = size_of::<RawInotifyHeader>();

        loop {
            match rustix::io::read(&self.fd, &mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let mut off = 0;
                    while off + hdr_sz <= read {
                        let hdr: RawInotifyHeader =
                            unsafe { std::ptr::read_unaligned(buffer[off..].as_ptr().cast()) };
                        let end = (off + hdr_sz + hdr.name_length as usize).min(read);
                        if hdr.name_length > 0
                            && let Ok(name) = CStr::from_bytes_until_nul(&buffer[off + hdr_sz..end])
                            && name.to_str().ok() == Some(target)
                        {
                            triggered = true;
                        }
                        off += hdr_sz + hdr.name_length as usize;
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
        }

        if triggered {
            let text = std::fs::read_to_string(&self.path).ok()?;
            match toml::from_str::<NoirConfig>(&text) {
                Ok(cfg) => {
                    info!(path = %self.path.display(), "Hot-reloaded noir.toml");
                    return Some(cfg);
                }
                Err(err) => error!("Hot-reload ignored invalid noir.toml: {err}"),
            }
        }
        None
    }
}

impl AsFd for ConfigWatcher {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
