//! Evdev input device management, modifier tracking, compositor bindings,
//! and dynamic `libxkbcommon` keymap compilation.

use core::num::NonZero;
use libloading::Library;
use rustix::fd::AsFd;
use rustix::ffi::{self, CStr};
use rustix::io;
use rustix::ioctl::{self, opcode};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void};
use std::os::fd::OwnedFd;

pub const MOD_SHIFT: u32 = 1 << 0;
pub const MOD_LOCK: u32 = 1 << 1;
pub const MOD_CTRL: u32 = 1 << 2;
pub const MOD_ALT: u32 = 1 << 3;
pub const MOD_NUM: u32 = 1 << 4;
pub const MOD_SUPER: u32 = 1 << 6;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const BTN_MOUSE_BASE: u16 = 0x110;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ModifierValues {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Other(u16),
}

impl MouseButton {
    pub const fn from_evdev(c: u16) -> Self {
        match c {
            0x110 => Self::Left,
            0x111 => Self::Right,
            0x112 => Self::Middle,
            x => Self::Other(x),
        }
    }

    pub const fn to_evdev(self) -> u16 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
            Self::Other(c) => c,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyAction {
    Exit,
    CloseWindow,
    ForceKillWindow,
    OpenSettings,
    OpenCaptureHud,
    ToggleRecording,
    SaveReplay,
    SpawnTerminal,
    ToggleFullscreen,
    ToggleDamageOverlay,
    SwitchWorkspace(u8),
    MoveToWorkspace(u8),
    CycleFocusedLayer,
    None,
}

#[derive(Clone, Default)]
pub struct ModifierState {
    pressed: HashSet<u16>,
    pub mods: ModifierValues,
}

impl ModifierState {
    #[inline]
    pub fn alt(&self) -> bool {
        (self.mods.depressed & MOD_ALT) != 0
    }

    #[inline]
    pub fn shift(&self) -> bool {
        (self.mods.depressed & MOD_SHIFT) != 0
    }

    pub fn update(&mut self, sc: u16, pressed: bool) -> (KeyAction, bool) {
        if pressed {
            self.pressed.insert(sc);
        } else {
            self.pressed.remove(&sc);
        }
        let prev = self.mods.depressed;
        let prev_l = self.mods.locked;
        match sc {
            42 | 54 => self.set_bit(
                MOD_SHIFT,
                self.pressed.contains(&42) || self.pressed.contains(&54),
            ),
            29 | 97 => self.set_bit(
                MOD_CTRL,
                self.pressed.contains(&29) || self.pressed.contains(&97),
            ),
            56 | 100 => self.set_bit(
                MOD_ALT,
                self.pressed.contains(&56) || self.pressed.contains(&100),
            ),
            125 | 126 => self.set_bit(
                MOD_SUPER,
                self.pressed.contains(&125) || self.pressed.contains(&126),
            ),
            58 if pressed => self.mods.locked ^= MOD_LOCK,
            69 if pressed => self.mods.locked ^= MOD_NUM,
            _ => {}
        }
        let changed = prev != self.mods.depressed || prev_l != self.mods.locked;
        let is_mod = matches!(sc, 42 | 54 | 29 | 97 | 56 | 100 | 125 | 126 | 58 | 69);
        if !pressed || is_mod {
            return (KeyAction::None, changed);
        }

        let action = match (self.alt(), self.shift(), sc) {
            (true, true, 1) => KeyAction::Exit,
            (true, true, 46) => KeyAction::CloseWindow,
            (true, true, 45) => KeyAction::ForceKillWindow,
            (true, false, 31) => KeyAction::OpenSettings,
            (true, true, 19) => KeyAction::ToggleRecording,
            (true, true, 31) => KeyAction::SaveReplay,
            (false, _, 99) | (true, true, 47) => KeyAction::OpenCaptureHud,
            (true, false, 28) => KeyAction::SpawnTerminal,
            (true, false, 33) => KeyAction::ToggleFullscreen,
            (true, false, 32) => KeyAction::ToggleDamageOverlay,
            (true, false, 38) => KeyAction::CycleFocusedLayer,
            (true, false, 2..=6) => KeyAction::SwitchWorkspace((sc - 1) as u8),
            (true, true, 2..=6) => KeyAction::MoveToWorkspace((sc - 1) as u8),
            _ => KeyAction::None,
        };
        (action, changed)
    }

    fn set_bit(&mut self, bit: u32, on: bool) {
        if on {
            self.mods.depressed |= bit;
        } else {
            self.mods.depressed &= !bit;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InputDeviceId(pub u64);

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Motion { dx: f32, dy: f32 },
    MotionAbs { nx: f32, ny: f32 },
    Button { code: u16, pressed: bool },
    Axis { v: f32, h: f32 },
    Key { scancode: u16, pressed: bool },
}

#[derive(Clone, Copy, Default)]
struct AbsInfo {
    _val: i32,
    min: i32,
    max: i32,
    _fuzz: i32,
    _flat: i32,
    _res: i32,
}

#[derive(Default)]
struct FrameAssembler {
    dx: i32,
    dy: i32,
    wv: i32,
    wh: i32,
    wv_hr: i32,
    wh_hr: i32,
    ax: Option<f32>,
    ay: Option<f32>,
}

impl FrameAssembler {
    fn feed(
        &mut self,
        kind: u16,
        code: u16,
        val: i32,
        rx: Option<(i32, i32)>,
        ry: Option<(i32, i32)>,
        out: &mut Vec<InputEvent>,
    ) {
        match kind {
            EV_REL => match code {
                0 => self.dx += val,
                1 => self.dy += val,
                8 => self.wv += val,
                6 => self.wh += val,
                11 => self.wv_hr += val,
                12 => self.wh_hr += val,
                _ => {}
            },
            EV_ABS => match code {
                0 => {
                    if let Some((mn, mx)) = rx {
                        self.ax = Some(((val - mn) as f32 / (mx - mn) as f32).clamp(0.0, 1.0));
                    }
                }
                1 => {
                    if let Some((mn, mx)) = ry {
                        self.ay = Some(((val - mn) as f32 / (mx - mn) as f32).clamp(0.0, 1.0));
                    }
                }
                _ => {}
            },
            EV_KEY if val != 2 => {
                let pressed = val != 0;
                if (BTN_MOUSE_BASE..BTN_MOUSE_BASE + 16).contains(&code) {
                    out.push(InputEvent::Button { code, pressed });
                } else {
                    out.push(InputEvent::Key {
                        scancode: code,
                        pressed,
                    });
                }
            }
            EV_SYN if code == 0 => {
                if self.dx != 0 || self.dy != 0 {
                    out.push(InputEvent::Motion {
                        dx: self.dx as f32,
                        dy: self.dy as f32,
                    });
                    self.dx = 0;
                    self.dy = 0;
                }
                if let (Some(nx), Some(ny)) = (self.ax.take(), self.ay.take()) {
                    out.push(InputEvent::MotionAbs { nx, ny });
                }
                let v = if self.wv_hr != 0 {
                    -(self.wv_hr as f32 / 120.0) * 15.0
                } else {
                    -(self.wv as f32) * 15.0
                };
                let h = if self.wh_hr != 0 {
                    (self.wh_hr as f32 / 120.0) * 15.0
                } else {
                    (self.wh as f32) * 15.0
                };
                if v != 0.0 || h != 0.0 {
                    out.push(InputEvent::Axis { v, h });
                }
                self.wv = 0;
                self.wh = 0;
                self.wv_hr = 0;
                self.wh_hr = 0;
            }
            _ => {}
        }
    }
}

pub struct InputDevice {
    pub path: String,
    pub seat_dev_id: i32,
    pub fd: OwnedFd,
    rx: Option<(i32, i32)>,
    ry: Option<(i32, i32)>,
    asm: FrameAssembler,
}

pub struct InputManager {
    pub devices: HashMap<InputDeviceId, InputDevice>,
    next_id: u64,
}

impl Default for InputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl InputManager {
    pub fn new() -> Self {
        Self {
            devices: HashMap::new(),
            next_id: 1,
        }
    }

    pub fn add_device(
        &mut self,
        path: String,
        seat_dev_id: i32,
        fd: OwnedFd,
    ) -> (InputDeviceId, String) {
        let name = read_dev_name(&fd);
        let rx = query_abs(&fd, 0);
        let ry = query_abs(&fd, 1);
        let id = InputDeviceId(self.next_id);
        self.next_id += 1;
        self.devices.insert(
            id,
            InputDevice {
                path,
                seat_dev_id,
                fd,
                rx,
                ry,
                asm: FrameAssembler::default(),
            },
        );
        (id, name)
    }

    pub fn remove_by_path(&mut self, path: &str) -> Option<(i32, OwnedFd)> {
        let id = self
            .devices
            .iter()
            .find_map(|(&k, d)| (d.path == path).then_some(k))?;
        let d = self.devices.remove(&id)?;
        Some((d.seat_dev_id, d.fd))
    }

    pub fn read_events(&mut self, id: InputDeviceId, out: &mut Vec<InputEvent>) -> io::Result<()> {
        let Some(dev) = self.devices.get_mut(&id) else {
            return Ok(());
        };
        let mut buf = [0u8; 24 * 16];
        loop {
            match rustix::io::read(&dev.fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let (chunks, _) = buf[..n].as_chunks::<24>();
                    for c in chunks {
                        let kind = u16::from_ne_bytes([c[16], c[17]]);
                        let code = u16::from_ne_bytes([c[18], c[19]]);
                        let val = i32::from_ne_bytes([c[20], c[21], c[22], c[23]]);
                        dev.asm.feed(kind, code, val, dev.rx, dev.ry, out);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) | Err(rustix::io::Errno::NODEV) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

struct DevNameIoctl<'a>(&'a mut [u8]);
unsafe impl ioctl::Ioctl for DevNameIoctl<'_> {
    type Output = NonZero<usize>;
    const IS_MUTATING: bool = true;
    fn opcode(&self) -> ioctl::Opcode {
        opcode::from_components(ioctl::Direction::Read, b'E', 0x06, self.0.len())
    }
    fn as_ptr(&mut self) -> *mut ffi::c_void {
        self.0.as_mut_ptr().cast()
    }
    unsafe fn output_from_ptr(
        out: ioctl::IoctlOutput,
        _: *mut ffi::c_void,
    ) -> io::Result<Self::Output> {
        usize::try_from(out)
            .ok()
            .and_then(NonZero::new)
            .ok_or(io::Errno::INVAL)
    }
}

struct AbsIoctl<'a>(u8, &'a mut AbsInfo);
unsafe impl ioctl::Ioctl for AbsIoctl<'_> {
    type Output = ();
    const IS_MUTATING: bool = true;
    fn opcode(&self) -> ioctl::Opcode {
        opcode::from_components(
            ioctl::Direction::Read,
            b'E',
            0x40 + self.0,
            size_of::<AbsInfo>(),
        )
    }
    fn as_ptr(&mut self) -> *mut ffi::c_void {
        (self.1 as *mut AbsInfo).cast()
    }
    unsafe fn output_from_ptr(_: ioctl::IoctlOutput, _: *mut ffi::c_void) -> io::Result<()> {
        Ok(())
    }
}

fn read_dev_name(fd: impl AsFd) -> String {
    let mut buf = [0u8; 256];
    unsafe { ioctl::ioctl(&fd, DevNameIoctl(&mut buf)) }
        .ok()
        .and_then(|l| buf.get(..l.get()))
        .and_then(|s| CStr::from_bytes_until_nul(s).ok())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("Input Device"))
}

fn query_abs(fd: impl AsFd, axis: u8) -> Option<(i32, i32)> {
    let mut info = AbsInfo::default();
    unsafe { ioctl::ioctl(&fd, AbsIoctl(axis, &mut info)).ok()? };
    (info.max > info.min).then_some((info.min, info.max))
}

#[repr(C)]
struct XkbRuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

/// Compiles a default `evdev/pc105/us` XKB keymap string (NUL-terminated) via `libxkbcommon.so.0`.
pub fn compile_xkb_keymap() -> Option<Vec<u8>> {
    unsafe extern "C" {
        fn free(ptr: *mut c_void);
    }
    unsafe {
        let xkb = Library::new("libxkbcommon.so.0").ok()?;
        let ctx_new: unsafe extern "C" fn(u32) -> *mut c_void =
            *xkb.get(b"xkb_context_new\0").ok()?;
        let ctx_unref: unsafe extern "C" fn(*mut c_void) = *xkb.get(b"xkb_context_unref\0").ok()?;
        let km_new: unsafe extern "C" fn(*mut c_void, *const XkbRuleNames, u32) -> *mut c_void =
            *xkb.get(b"xkb_keymap_new_from_names\0").ok()?;
        let km_str: unsafe extern "C" fn(*mut c_void, u32) -> *mut c_char =
            *xkb.get(b"xkb_keymap_get_as_string\0").ok()?;
        let km_unref: unsafe extern "C" fn(*mut c_void) = *xkb.get(b"xkb_keymap_unref\0").ok()?;
        let ctx = ctx_new(0);
        if ctx.is_null() {
            return None;
        }
        let names = XkbRuleNames {
            rules: c"evdev".as_ptr(),
            model: c"pc105".as_ptr(),
            layout: c"us".as_ptr(),
            variant: std::ptr::null(),
            options: std::ptr::null(),
        };
        let km = km_new(ctx, &names, 0);
        if km.is_null() {
            ctx_unref(ctx);
            return None;
        }
        let ptr = km_str(km, 1);
        let bytes = (!ptr.is_null()).then(|| {
            let out = std::ffi::CStr::from_ptr(ptr).to_bytes_with_nul().to_vec();
            free(ptr.cast());
            out
        });
        km_unref(km);
        ctx_unref(ctx);
        bytes
    }
}
