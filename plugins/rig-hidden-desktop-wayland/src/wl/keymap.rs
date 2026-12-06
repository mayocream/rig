//! Pure-Rust XKB keymap synthesizer and key-chord parser for `zwp_virtual_keyboard_v1`.
//!
//! Maps US QWERTY printable ASCII, named editing and function keys, and standard modifiers
//! to fixed evdev codes, plus a 65-slot dynamic pool (evdev 183..=247) for arbitrary Unicode
//! scalars via XKB numeric keysyms (`0x01000000 + codepoint`).

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::error::DesktopError;

/// Shift modifier mask bit.
pub const MOD_SHIFT: u32 = 1 << 0;
/// Control modifier mask bit.
pub const MOD_CTRL: u32 = 1 << 2;
/// Alt (`Mod1`) modifier mask bit.
pub const MOD_ALT: u32 = 1 << 3;
/// Super (`Mod4`) modifier mask bit.
pub const MOD_SUPER: u32 = 1 << 6;

const EV_ESC: u32 = 1;
const EV_BACKSPACE: u32 = 14;
const EV_TAB: u32 = 15;
const EV_ENTER: u32 = 28;
const EV_LCTRL: u32 = 29;
const EV_LSHIFT: u32 = 42;
const EV_LALT: u32 = 56;
const EV_SPACE: u32 = 57;
const EV_LSUPER: u32 = 125;

const DYNAMIC_START: u32 = 183;
const DYNAMIC_END: u32 = 247;

struct BaseKey {
    evdev: u32,
    normal_sym: &'static str,
    shift_sym: &'static str,
    normal_ch: Option<char>,
    shift_ch: Option<char>,
}

const BASE_KEYS: &[BaseKey] = &[
    BaseKey {
        evdev: 41,
        normal_sym: "grave",
        shift_sym: "asciitilde",
        normal_ch: Some('`'),
        shift_ch: Some('~'),
    },
    BaseKey {
        evdev: 2,
        normal_sym: "1",
        shift_sym: "exclam",
        normal_ch: Some('1'),
        shift_ch: Some('!'),
    },
    BaseKey {
        evdev: 3,
        normal_sym: "2",
        shift_sym: "at",
        normal_ch: Some('2'),
        shift_ch: Some('@'),
    },
    BaseKey {
        evdev: 4,
        normal_sym: "3",
        shift_sym: "numbersign",
        normal_ch: Some('3'),
        shift_ch: Some('#'),
    },
    BaseKey {
        evdev: 5,
        normal_sym: "4",
        shift_sym: "dollar",
        normal_ch: Some('4'),
        shift_ch: Some('$'),
    },
    BaseKey {
        evdev: 6,
        normal_sym: "5",
        shift_sym: "percent",
        normal_ch: Some('5'),
        shift_ch: Some('%'),
    },
    BaseKey {
        evdev: 7,
        normal_sym: "6",
        shift_sym: "asciicircum",
        normal_ch: Some('6'),
        shift_ch: Some('^'),
    },
    BaseKey {
        evdev: 8,
        normal_sym: "7",
        shift_sym: "ampersand",
        normal_ch: Some('7'),
        shift_ch: Some('&'),
    },
    BaseKey {
        evdev: 9,
        normal_sym: "8",
        shift_sym: "asterisk",
        normal_ch: Some('8'),
        shift_ch: Some('*'),
    },
    BaseKey {
        evdev: 10,
        normal_sym: "9",
        shift_sym: "parenleft",
        normal_ch: Some('9'),
        shift_ch: Some('('),
    },
    BaseKey {
        evdev: 11,
        normal_sym: "0",
        shift_sym: "parenright",
        normal_ch: Some('0'),
        shift_ch: Some(')'),
    },
    BaseKey {
        evdev: 12,
        normal_sym: "minus",
        shift_sym: "underscore",
        normal_ch: Some('-'),
        shift_ch: Some('_'),
    },
    BaseKey {
        evdev: 13,
        normal_sym: "equal",
        shift_sym: "plus",
        normal_ch: Some('='),
        shift_ch: Some('+'),
    },
    BaseKey {
        evdev: 16,
        normal_sym: "q",
        shift_sym: "Q",
        normal_ch: Some('q'),
        shift_ch: Some('Q'),
    },
    BaseKey {
        evdev: 17,
        normal_sym: "w",
        shift_sym: "W",
        normal_ch: Some('w'),
        shift_ch: Some('W'),
    },
    BaseKey {
        evdev: 18,
        normal_sym: "e",
        shift_sym: "E",
        normal_ch: Some('e'),
        shift_ch: Some('E'),
    },
    BaseKey {
        evdev: 19,
        normal_sym: "r",
        shift_sym: "R",
        normal_ch: Some('r'),
        shift_ch: Some('R'),
    },
    BaseKey {
        evdev: 20,
        normal_sym: "t",
        shift_sym: "T",
        normal_ch: Some('t'),
        shift_ch: Some('T'),
    },
    BaseKey {
        evdev: 21,
        normal_sym: "y",
        shift_sym: "Y",
        normal_ch: Some('y'),
        shift_ch: Some('Y'),
    },
    BaseKey {
        evdev: 22,
        normal_sym: "u",
        shift_sym: "U",
        normal_ch: Some('u'),
        shift_ch: Some('U'),
    },
    BaseKey {
        evdev: 23,
        normal_sym: "i",
        shift_sym: "I",
        normal_ch: Some('i'),
        shift_ch: Some('I'),
    },
    BaseKey {
        evdev: 24,
        normal_sym: "o",
        shift_sym: "O",
        normal_ch: Some('o'),
        shift_ch: Some('O'),
    },
    BaseKey {
        evdev: 25,
        normal_sym: "p",
        shift_sym: "P",
        normal_ch: Some('p'),
        shift_ch: Some('P'),
    },
    BaseKey {
        evdev: 26,
        normal_sym: "bracketleft",
        shift_sym: "braceleft",
        normal_ch: Some('['),
        shift_ch: Some('{'),
    },
    BaseKey {
        evdev: 27,
        normal_sym: "bracketright",
        shift_sym: "braceright",
        normal_ch: Some(']'),
        shift_ch: Some('}'),
    },
    BaseKey {
        evdev: 43,
        normal_sym: "backslash",
        shift_sym: "bar",
        normal_ch: Some('\\'),
        shift_ch: Some('|'),
    },
    BaseKey {
        evdev: 30,
        normal_sym: "a",
        shift_sym: "A",
        normal_ch: Some('a'),
        shift_ch: Some('A'),
    },
    BaseKey {
        evdev: 31,
        normal_sym: "s",
        shift_sym: "S",
        normal_ch: Some('s'),
        shift_ch: Some('S'),
    },
    BaseKey {
        evdev: 32,
        normal_sym: "d",
        shift_sym: "D",
        normal_ch: Some('d'),
        shift_ch: Some('D'),
    },
    BaseKey {
        evdev: 33,
        normal_sym: "f",
        shift_sym: "F",
        normal_ch: Some('f'),
        shift_ch: Some('F'),
    },
    BaseKey {
        evdev: 34,
        normal_sym: "g",
        shift_sym: "G",
        normal_ch: Some('g'),
        shift_ch: Some('G'),
    },
    BaseKey {
        evdev: 35,
        normal_sym: "h",
        shift_sym: "H",
        normal_ch: Some('h'),
        shift_ch: Some('H'),
    },
    BaseKey {
        evdev: 36,
        normal_sym: "j",
        shift_sym: "J",
        normal_ch: Some('j'),
        shift_ch: Some('J'),
    },
    BaseKey {
        evdev: 37,
        normal_sym: "k",
        shift_sym: "K",
        normal_ch: Some('k'),
        shift_ch: Some('K'),
    },
    BaseKey {
        evdev: 38,
        normal_sym: "l",
        shift_sym: "L",
        normal_ch: Some('l'),
        shift_ch: Some('L'),
    },
    BaseKey {
        evdev: 39,
        normal_sym: "semicolon",
        shift_sym: "colon",
        normal_ch: Some(';'),
        shift_ch: Some(':'),
    },
    BaseKey {
        evdev: 40,
        normal_sym: "apostrophe",
        shift_sym: "quotedbl",
        normal_ch: Some('\''),
        shift_ch: Some('"'),
    },
    BaseKey {
        evdev: 44,
        normal_sym: "z",
        shift_sym: "Z",
        normal_ch: Some('z'),
        shift_ch: Some('Z'),
    },
    BaseKey {
        evdev: 45,
        normal_sym: "x",
        shift_sym: "X",
        normal_ch: Some('x'),
        shift_ch: Some('X'),
    },
    BaseKey {
        evdev: 46,
        normal_sym: "c",
        shift_sym: "C",
        normal_ch: Some('c'),
        shift_ch: Some('C'),
    },
    BaseKey {
        evdev: 47,
        normal_sym: "v",
        shift_sym: "V",
        normal_ch: Some('v'),
        shift_ch: Some('V'),
    },
    BaseKey {
        evdev: 48,
        normal_sym: "b",
        shift_sym: "B",
        normal_ch: Some('b'),
        shift_ch: Some('B'),
    },
    BaseKey {
        evdev: 49,
        normal_sym: "n",
        shift_sym: "N",
        normal_ch: Some('n'),
        shift_ch: Some('N'),
    },
    BaseKey {
        evdev: 50,
        normal_sym: "m",
        shift_sym: "M",
        normal_ch: Some('m'),
        shift_ch: Some('M'),
    },
    BaseKey {
        evdev: 51,
        normal_sym: "comma",
        shift_sym: "less",
        normal_ch: Some(','),
        shift_ch: Some('<'),
    },
    BaseKey {
        evdev: 52,
        normal_sym: "period",
        shift_sym: "greater",
        normal_ch: Some('.'),
        shift_ch: Some('>'),
    },
    BaseKey {
        evdev: 53,
        normal_sym: "slash",
        shift_sym: "question",
        normal_ch: Some('/'),
        shift_ch: Some('?'),
    },
    BaseKey {
        evdev: EV_SPACE,
        normal_sym: "space",
        shift_sym: "space",
        normal_ch: Some(' '),
        shift_ch: None,
    },
    BaseKey {
        evdev: EV_ENTER,
        normal_sym: "Return",
        shift_sym: "Return",
        normal_ch: Some('\n'),
        shift_ch: None,
    },
    BaseKey {
        evdev: EV_TAB,
        normal_sym: "Tab",
        shift_sym: "ISO_Left_Tab",
        normal_ch: Some('\t'),
        shift_ch: None,
    },
    BaseKey {
        evdev: EV_BACKSPACE,
        normal_sym: "BackSpace",
        shift_sym: "BackSpace",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: EV_ESC,
        normal_sym: "Escape",
        shift_sym: "Escape",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 102,
        normal_sym: "Home",
        shift_sym: "Home",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 103,
        normal_sym: "Up",
        shift_sym: "Up",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 104,
        normal_sym: "Prior",
        shift_sym: "Prior",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 105,
        normal_sym: "Left",
        shift_sym: "Left",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 106,
        normal_sym: "Right",
        shift_sym: "Right",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 107,
        normal_sym: "End",
        shift_sym: "End",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 108,
        normal_sym: "Down",
        shift_sym: "Down",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 109,
        normal_sym: "Next",
        shift_sym: "Next",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 110,
        normal_sym: "Insert",
        shift_sym: "Insert",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 111,
        normal_sym: "Delete",
        shift_sym: "Delete",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 59,
        normal_sym: "F1",
        shift_sym: "F1",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 60,
        normal_sym: "F2",
        shift_sym: "F2",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 61,
        normal_sym: "F3",
        shift_sym: "F3",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 62,
        normal_sym: "F4",
        shift_sym: "F4",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 63,
        normal_sym: "F5",
        shift_sym: "F5",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 64,
        normal_sym: "F6",
        shift_sym: "F6",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 65,
        normal_sym: "F7",
        shift_sym: "F7",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 66,
        normal_sym: "F8",
        shift_sym: "F8",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 67,
        normal_sym: "F9",
        shift_sym: "F9",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 68,
        normal_sym: "F10",
        shift_sym: "F10",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 87,
        normal_sym: "F11",
        shift_sym: "F11",
        normal_ch: None,
        shift_ch: None,
    },
    BaseKey {
        evdev: 88,
        normal_sym: "F12",
        shift_sym: "F12",
        normal_ch: None,
        shift_ch: None,
    },
];

/// One physical keystroke: evdev code plus depressed modifier bitmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    /// Linux evdev keycode (Wayland adds 8 for XKB).
    pub evdev: u32,
    /// Depressed modifier mask (`MOD_SHIFT`, `MOD_CTRL`, `MOD_ALT`, `MOD_SUPER`).
    pub mods: u32,
}

/// Manages the active XKB keymap and its dynamic Unicode slot pool.
pub struct KeymapState {
    slots: Vec<(u32, char)>,
    char_to_slot: HashMap<char, u32>,
    next_evdev: u32,
    ring_cursor: usize,
    dirty: bool,
}

impl KeymapState {
    /// Creates an initial keymap state marked dirty for its first upload.
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            char_to_slot: HashMap::new(),
            next_evdev: DYNAMIC_START,
            ring_cursor: 0,
            dirty: true,
        }
    }

    /// Formats a Unicode scalar as an XKB keysym literal.
    pub fn unicode_keysym(ch: char) -> String {
        let cp = u32::from(ch);
        if (0x20..=0x7E).contains(&cp) || (0xA0..=0xFF).contains(&cp) {
            format!("0x{cp:04x}")
        } else {
            format!("0x{:08x}", 0x0100_0000 + cp)
        }
    }

    fn lookup_base(ch: char) -> Option<KeyStroke> {
        for key in BASE_KEYS {
            if key.normal_ch == Some(ch) {
                return Some(KeyStroke {
                    evdev: key.evdev,
                    mods: 0,
                });
            }
            if key.shift_ch == Some(ch) {
                return Some(KeyStroke {
                    evdev: key.evdev,
                    mods: MOD_SHIFT,
                });
            }
        }
        None
    }

    /// Validates and normalizes `text` (converting CRLF to `\n` and refusing unsupported
    /// ASCII control characters) before any keystroke is sent.
    pub fn validate_text(text: &str) -> Result<Vec<char>, DesktopError> {
        let mut out = Vec::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let ch = if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                '\n'
            } else {
                ch
            };
            if ch.is_control() && ch != '\n' && ch != '\t' {
                return Err(DesktopError::InvalidArgs(format!(
                    "unsupported control character U+{:04X} in text; use `key` for control chords",
                    u32::from(ch)
                )));
            }
            out.push(ch);
        }
        Ok(out)
    }

    /// Plans a single validated character, allocating a dynamic Unicode slot if needed.
    /// Callers upload the keymap whenever `needs_upload()` becomes `true` before sending
    /// strokes, so strings with more than 65 distinct non-ASCII scalars stay accurate.
    pub fn plan_char(&mut self, ch: char) -> KeyStroke {
        if let Some(stroke) = Self::lookup_base(ch) {
            stroke
        } else {
            let evdev = self.alloc_unicode_slot(ch);
            KeyStroke { evdev, mods: 0 }
        }
    }

    fn alloc_unicode_slot(&mut self, ch: char) -> u32 {
        if let Some(&evdev) = self.char_to_slot.get(&ch) {
            return evdev;
        }
        let evdev = if self.next_evdev <= DYNAMIC_END {
            let code = self.next_evdev;
            self.next_evdev += 1;
            self.slots.push((code, ch));
            code
        } else if !self.slots.is_empty() {
            let idx = self.ring_cursor % self.slots.len();
            self.ring_cursor = (idx + 1) % self.slots.len();
            if let Some(slot) = self.slots.get_mut(idx) {
                let (code, old_ch) = *slot;
                self.char_to_slot.remove(&old_ch);
                *slot = (code, ch);
                code
            } else {
                DYNAMIC_START
            }
        } else {
            DYNAMIC_START
        };
        self.char_to_slot.insert(ch, evdev);
        self.dirty = true;
        evdev
    }

    /// Returns `true` when the keymap has changed since the last upload.
    pub fn needs_upload(&self) -> bool {
        self.dirty
    }

    /// Clears the dirty flag after uploading the keymap to the compositor.
    pub fn mark_uploaded(&mut self) {
        self.dirty = false;
    }

    /// Renders a complete NUL-terminated XKB keymap string.
    pub fn render_xkb_keymap(&self) -> String {
        let mut s = String::with_capacity(4096);
        s.push_str("xkb_keymap {\n");

        s.push_str("xkb_keycodes \"hd\" {\n");
        s.push_str("  minimum = 8;\n  maximum = 255;\n");
        for ev in [EV_LSHIFT, EV_LCTRL, EV_LALT, EV_LSUPER] {
            let _ = writeln!(s, "  <K{ev}> = {};", ev + 8);
        }
        for key in BASE_KEYS {
            let _ = writeln!(s, "  <K{}> = {};", key.evdev, key.evdev + 8);
        }
        for &(ev, _) in &self.slots {
            let _ = writeln!(s, "  <K{ev}> = {};", ev + 8);
        }
        s.push_str("};\n");

        s.push_str(
            "xkb_types \"hd\" {\n\
             \x20 virtual_modifiers NumLock;\n\
             \x20 type \"ONE_LEVEL\" {\n\
             \x20   modifiers = none;\n\
             \x20   level_name[Level1] = \"Any\";\n\
             \x20 };\n\
             \x20 type \"TWO_LEVEL\" {\n\
             \x20   modifiers = Shift;\n\
             \x20   map[Shift] = Level2;\n\
             \x20   level_name[Level1] = \"Base\";\n\
             \x20   level_name[Level2] = \"Shift\";\n\
             \x20 };\n\
             };\n",
        );

        s.push_str(
            "xkb_compatibility \"hd\" {\n\
             \x20 interpret Any+AnyOf(all) {\n\
             \x20   action = SetMods(modifiers=modMapMods);\n\
             \x20 };\n\
             };\n",
        );

        s.push_str("xkb_symbols \"hd\" {\n");
        let _ = writeln!(s, "  key <K{EV_LSHIFT}> {{ [ Shift_L ] }};");
        let _ = writeln!(s, "  key <K{EV_LCTRL}> {{ [ Control_L ] }};");
        let _ = writeln!(s, "  key <K{EV_LALT}> {{ [ Alt_L ] }};");
        let _ = writeln!(s, "  key <K{EV_LSUPER}> {{ [ Super_L ] }};");
        for key in BASE_KEYS {
            if key.normal_sym == key.shift_sym {
                let _ = writeln!(s, "  key <K{}> {{ [ {} ] }};", key.evdev, key.normal_sym);
            } else {
                let _ = writeln!(
                    s,
                    "  key <K{}> {{ type=\"TWO_LEVEL\", [ {}, {} ] }};",
                    key.evdev, key.normal_sym, key.shift_sym
                );
            }
        }
        for &(ev, ch) in &self.slots {
            let sym = Self::unicode_keysym(ch);
            let _ = writeln!(s, "  key <K{ev}> {{ [ {sym} ] }};");
        }
        let _ = writeln!(s, "  modifier_map Shift {{ <K{EV_LSHIFT}> }};");
        let _ = writeln!(s, "  modifier_map Control {{ <K{EV_LCTRL}> }};");
        let _ = writeln!(s, "  modifier_map Mod1 {{ <K{EV_LALT}> }};");
        let _ = writeln!(s, "  modifier_map Mod4 {{ <K{EV_LSUPER}> }};");
        s.push_str("};\n};\n\0");
        s
    }
}

impl Default for KeymapState {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses a key chord such as `"Return"`, `"ctrl+l"`, `"ctrl+shift+t"`, or `"shift+Tab"`.
pub fn parse_chord(chord: &str) -> Result<KeyStroke, DesktopError> {
    let trimmed = chord.trim();
    if trimmed.is_empty() {
        return Err(DesktopError::InvalidArgs("empty key chord".to_owned()));
    }
    let parts: Vec<&str> = trimmed.split('+').collect();
    let Some((key_part, mod_parts)) = parts.split_last() else {
        return Err(DesktopError::InvalidArgs("empty key chord".to_owned()));
    };
    let mut mods = 0u32;
    for m in mod_parts {
        match m.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CTRL,
            "shift" => mods |= MOD_SHIFT,
            "alt" | "mod1" => mods |= MOD_ALT,
            "super" | "meta" | "mod4" | "win" => mods |= MOD_SUPER,
            other => {
                return Err(DesktopError::InvalidArgs(format!(
                    "unknown modifier `{other}` in chord `{chord}`"
                )));
            }
        }
    }
    let stroke = lookup_key_name(key_part.trim()).ok_or_else(|| {
        DesktopError::InvalidArgs(format!(
            "unknown key `{}` in chord `{chord}`",
            key_part.trim()
        ))
    })?;
    Ok(KeyStroke {
        evdev: stroke.evdev,
        mods: mods | stroke.mods,
    })
}

fn lookup_key_name(name: &str) -> Option<KeyStroke> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && let Some(stroke) = KeymapState::lookup_base(ch)
    {
        return Some(stroke);
    }
    let evdev = match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => EV_ENTER,
        "tab" => EV_TAB,
        "backspace" | "bs" => EV_BACKSPACE,
        "escape" | "esc" => EV_ESC,
        "space" => EV_SPACE,
        "delete" | "del" => 111,
        "insert" | "ins" => 110,
        "home" => 102,
        "end" => 107,
        "page_up" | "pageup" | "prior" => 104,
        "page_down" | "pagedown" | "next" => 109,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "plus" => {
            return Some(KeyStroke {
                evdev: 13,
                mods: MOD_SHIFT,
            });
        }
        "minus" => return Some(KeyStroke { evdev: 12, mods: 0 }),
        _ => return None,
    };
    Some(KeyStroke { evdev, mods: 0 })
}
