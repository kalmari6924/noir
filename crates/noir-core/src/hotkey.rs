//! Global hotkey parser & registry backing `hyprland_global_shortcuts_v1`
//! (supports `"Ctrl+Shift+M"`, `"SHIFT + `"`, `"<Shift>grave"`, `"KEY_GRAVE"`, etc.).

use crate::config::GlobalShortcutRule;
use std::collections::HashMap;

pub const MOD_SHIFT: u32 = 1 << 0;
pub const MOD_CTRL: u32 = 1 << 2;
pub const MOD_ALT: u32 = 1 << 3;
pub const MOD_SUPER: u32 = 1 << 6;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct KeyChord {
    pub mods: u32,
    pub scancode: u16,
}

impl KeyChord {
    /// Parses chords like `"Ctrl+Shift+M"`, `"SHIFT + `"`, `"<Shift>grave"`, `"Alt+F9"`, `"Super+Space"`.
    pub fn parse(spec: &str) -> Option<Self> {
        let normalized = spec.replace('<', "").replace('>', "+");
        let mut mods = 0u32;
        let mut scancode = None;
        for raw in normalized.split('+').map(str::trim) {
            if raw.is_empty() {
                continue;
            }
            let lower = raw.to_ascii_lowercase();
            match lower.as_str() {
                "shift" | "shift_l" | "shift_r" => mods |= MOD_SHIFT,
                "ctrl" | "control" | "control_l" | "control_r" => mods |= MOD_CTRL,
                "alt" | "mod1" | "alt_l" | "alt_r" => mods |= MOD_ALT,
                "super" | "meta" | "mod4" | "logo" | "super_l" | "super_r" => mods |= MOD_SUPER,
                key => {
                    let trimmed = key.strip_prefix("key_").unwrap_or(key);
                    scancode = key_name_to_scancode(trimmed);
                }
            }
        }
        Some(Self {
            mods,
            scancode: scancode?,
        })
    }

    pub fn format(&self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.mods & MOD_SUPER != 0 {
            parts.push("Super");
        }
        if self.mods & MOD_CTRL != 0 {
            parts.push("Ctrl");
        }
        if self.mods & MOD_ALT != 0 {
            parts.push("Alt");
        }
        if self.mods & MOD_SHIFT != 0 {
            parts.push("Shift");
        }
        parts.push(scancode_to_name(self.scancode));
        parts.join("+")
    }
}

#[derive(Clone, Debug)]
pub struct RegisteredShortcut {
    pub client_id: u32,
    pub object_id: u32,
    pub app_id: String,
    pub id: String,
    pub description: String,
    pub trigger_description: String,
    pub chord: Option<KeyChord>,
    pub active: bool,
}

#[derive(Default)]
pub struct GlobalShortcutRegistry {
    entries: HashMap<(u32, u32), RegisteredShortcut>,
}

impl GlobalShortcutRegistry {
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        client_id: u32,
        object_id: u32,
        app_id: String,
        id: String,
        description: String,
        trigger_description: String,
        config_rules: &[GlobalShortcutRule],
    ) -> Result<Option<KeyChord>, &'static str> {
        let dup = self
            .entries
            .values()
            .any(|e| e.app_id == app_id && e.id == id);
        if dup {
            return Err("already_taken");
        }
        let configured = config_rules
            .iter()
            .find(|r| r.app_id == app_id && r.id == id)
            .and_then(|r| KeyChord::parse(&r.keys));
        let chord = configured.or_else(|| KeyChord::parse(&trigger_description));

        self.entries.insert(
            (client_id, object_id),
            RegisteredShortcut {
                client_id,
                object_id,
                app_id,
                id,
                description,
                trigger_description,
                chord,
                active: false,
            },
        );
        Ok(chord)
    }

    pub fn unregister(&mut self, client_id: u32, object_id: u32) {
        self.entries.remove(&(client_id, object_id));
    }

    pub fn remove_client(&mut self, client_id: u32) {
        self.entries.retain(|&(cid, _), _| cid != client_id);
    }

    pub fn reload_bindings(&mut self, config_rules: &[GlobalShortcutRule]) {
        for entry in self.entries.values_mut() {
            if let Some(rule) = config_rules
                .iter()
                .find(|r| r.app_id == entry.app_id && r.id == entry.id)
                && let Some(chord) = KeyChord::parse(&rule.keys)
            {
                entry.chord = Some(chord);
            }
        }
    }

    pub fn match_key(
        &mut self,
        mods: u32,
        scancode: u16,
        pressed: bool,
    ) -> Vec<(u32, u32, String)> {
        let relevant = mods & (MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER);
        let mut fired = Vec::new();
        for entry in self.entries.values_mut() {
            if pressed {
                if let Some(chord) = entry.chord
                    && chord.scancode == scancode
                    && chord.mods == relevant
                {
                    entry.active = true;
                    fired.push((
                        entry.client_id,
                        entry.object_id,
                        format!("{}: {}", entry.app_id, entry.description),
                    ));
                }
            } else if entry.active && entry.chord.is_some_and(|c| c.scancode == scancode) {
                entry.active = false;
                fired.push((
                    entry.client_id,
                    entry.object_id,
                    format!("{}: {}", entry.app_id, entry.description),
                ));
            }
        }
        fired
    }

    pub fn list(&self) -> Vec<&RegisteredShortcut> {
        let mut out: Vec<_> = self.entries.values().collect();
        out.sort_by(|a, b| a.app_id.cmp(&b.app_id).then_with(|| a.id.cmp(&b.id)));
        out
    }
}

fn key_name_to_scancode(name: &str) -> Option<u16> {
    match name {
        "esc" | "escape" => Some(1),
        "1" => Some(2),
        "2" => Some(3),
        "3" => Some(4),
        "4" => Some(5),
        "5" => Some(6),
        "6" => Some(7),
        "7" => Some(8),
        "8" => Some(9),
        "9" => Some(10),
        "0" => Some(11),
        "minus" | "-" | "_" | "underscore" => Some(12),
        "equal" | "=" | "plus" => Some(13),
        "backspace" => Some(14),
        "tab" => Some(15),
        "q" => Some(16),
        "w" => Some(17),
        "e" => Some(18),
        "r" => Some(19),
        "t" => Some(20),
        "y" => Some(21),
        "u" => Some(22),
        "i" => Some(23),
        "o" => Some(24),
        "p" => Some(25),
        "bracketleft" | "[" | "{" | "braceleft" => Some(26),
        "bracketright" | "]" | "}" | "braceright" => Some(27),
        "enter" | "return" => Some(28),
        "a" => Some(30),
        "s" => Some(31),
        "d" => Some(32),
        "f" => Some(33),
        "g" => Some(34),
        "h" => Some(35),
        "j" => Some(36),
        "k" => Some(37),
        "l" => Some(38),
        "semicolon" | ";" | ":" | "colon" => Some(39),
        "apostrophe" | "'" | "\"" | "quotedbl" | "quote" => Some(40),
        "grave" | "`" | "backtick" | "backquote" | "asciitilde" | "~" | "tilde" => Some(41),
        "backslash" | "\\" | "|" | "bar" => Some(43),
        "z" => Some(44),
        "x" => Some(45),
        "c" => Some(46),
        "v" => Some(47),
        "b" => Some(48),
        "n" => Some(49),
        "m" => Some(50),
        "comma" | "," | "<" | "less" => Some(51),
        "period" | "." | ">" | "greater" => Some(52),
        "slash" | "/" | "?" | "question" => Some(53),
        "space" | " " => Some(57),
        "capslock" | "caps_lock" => Some(58),
        "f1" => Some(59),
        "f2" => Some(60),
        "f3" => Some(61),
        "f4" => Some(62),
        "f5" => Some(63),
        "f6" => Some(64),
        "f7" => Some(65),
        "f8" => Some(66),
        "f9" => Some(67),
        "f10" => Some(68),
        "numlock" | "num_lock" => Some(69),
        "scrolllock" | "scroll_lock" => Some(70),
        "f11" => Some(87),
        "f12" => Some(88),
        "print" | "printscreen" | "sysrq" => Some(99),
        "home" => Some(102),
        "up" => Some(103),
        "pageup" | "prior" | "page_up" => Some(104),
        "left" => Some(105),
        "right" => Some(106),
        "end" => Some(107),
        "down" => Some(108),
        "pagedown" | "next" | "page_down" => Some(109),
        "insert" => Some(110),
        "delete" => Some(111),
        "pause" => Some(119),
        "f13" => Some(183),
        "f14" => Some(184),
        "f15" => Some(185),
        "f16" => Some(186),
        "f17" => Some(187),
        "f18" => Some(188),
        "f19" => Some(189),
        "f20" => Some(190),
        "f21" => Some(191),
        "f22" => Some(192),
        "f23" => Some(193),
        "f24" => Some(194),
        _ => None,
    }
}

fn scancode_to_name(scancode: u16) -> &'static str {
    match scancode {
        1 => "Esc",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 => "=",
        14 => "Backspace",
        15 => "Tab",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        26 => "[",
        27 => "]",
        28 => "Enter",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        39 => ";",
        40 => "'",
        41 => "`",
        43 => "\\",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        51 => ",",
        52 => ".",
        53 => "/",
        57 => "Space",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        87 => "F11",
        88 => "F12",
        99 => "Print",
        102 => "Home",
        103 => "Up",
        104 => "PageUp",
        105 => "Left",
        106 => "Right",
        107 => "End",
        108 => "Down",
        109 => "PageDown",
        110 => "Insert",
        111 => "Delete",
        _ => "Key",
    }
}
