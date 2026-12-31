//! Canonical Linux `evdev` physical keycodes <-> macOS CGKeyCode / Windows scancodes / Linux X11.
//! Inspired by `feschber/lan-mouse` keycode normalization.
#![allow(dead_code)]

pub const EVDEV_ESC: u16 = 1;
pub const EVDEV_LCTRL: u16 = 29;
pub const EVDEV_LSHIFT: u16 = 42;
pub const EVDEV_RSHIFT: u16 = 54;
pub const EVDEV_LALT: u16 = 56;
pub const EVDEV_CAPSLOCK: u16 = 58;
pub const EVDEV_RCTRL: u16 = 97;
pub const EVDEV_RALT: u16 = 100;
pub const EVDEV_LMETA: u16 = 125;
pub const EVDEV_RMETA: u16 = 126;

/// Optionally swap Meta (Cmd/Win) and Ctrl for comfortable macOS <-> Windows/Linux sharing.
pub fn maybe_swap_cmd_ctrl(evdev: u16, swap: bool) -> u16 {
    if !swap {
        return evdev;
    }
    match evdev {
        EVDEV_LCTRL => EVDEV_LMETA,
        EVDEV_LMETA => EVDEV_LCTRL,
        EVDEV_RCTRL => EVDEV_RMETA,
        EVDEV_RMETA => EVDEV_RCTRL,
        other => other,
    }
}

/// `(evdev, macos_cg_keycode, win_scancode, win_extended)`
const KEY_TABLE: &[(u16, u16, u16, bool)] = &[
    // Row 0: Esc + Function keys
    (1, 0x35, 0x01, false),  // Esc
    (59, 0x7A, 0x3B, false), // F1
    (60, 0x78, 0x3C, false), // F2
    (61, 0x63, 0x3D, false), // F3
    (62, 0x76, 0x3E, false), // F4
    (63, 0x60, 0x3F, false), // F5
    (64, 0x61, 0x40, false), // F6
    (65, 0x62, 0x41, false), // F7
    (66, 0x64, 0x42, false), // F8
    (67, 0x65, 0x43, false), // F9
    (68, 0x6D, 0x44, false), // F10
    (87, 0x67, 0x57, false), // F11
    (88, 0x6F, 0x58, false), // F12
    // Row 1: Numbers
    (41, 0x32, 0x29, false), // Grave (`)
    (2, 0x12, 0x02, false),  // 1
    (3, 0x13, 0x03, false),  // 2
    (4, 0x14, 0x04, false),  // 3
    (5, 0x15, 0x05, false),  // 4
    (6, 0x17, 0x06, false),  // 5
    (7, 0x16, 0x07, false),  // 6
    (8, 0x1A, 0x08, false),  // 7
    (9, 0x1C, 0x09, false),  // 8
    (10, 0x19, 0x0A, false), // 9
    (11, 0x1D, 0x0B, false), // 0
    (12, 0x1B, 0x0C, false), // Minus
    (13, 0x18, 0x0D, false), // Equal
    (14, 0x33, 0x0E, false), // Backspace
    // Row 2: QWERTY
    (15, 0x30, 0x0F, false), // Tab
    (16, 0x0C, 0x10, false), // Q
    (17, 0x0D, 0x11, false), // W
    (18, 0x0E, 0x12, false), // E
    (19, 0x0F, 0x13, false), // R
    (20, 0x11, 0x14, false), // T
    (21, 0x10, 0x15, false), // Y
    (22, 0x20, 0x16, false), // U
    (23, 0x22, 0x17, false), // I
    (24, 0x1F, 0x18, false), // O
    (25, 0x23, 0x19, false), // P
    (26, 0x21, 0x1A, false), // LeftBrace
    (27, 0x1E, 0x1B, false), // RightBrace
    (43, 0x2A, 0x2B, false), // Backslash
    // Row 3: ASDF
    (58, 0x39, 0x3A, false), // CapsLock
    (30, 0x00, 0x1E, false), // A
    (31, 0x01, 0x1F, false), // S
    (32, 0x02, 0x20, false), // D
    (33, 0x03, 0x21, false), // F
    (34, 0x05, 0x22, false), // G
    (35, 0x04, 0x23, false), // H
    (36, 0x26, 0x24, false), // J
    (37, 0x28, 0x25, false), // K
    (38, 0x25, 0x26, false), // L
    (39, 0x29, 0x27, false), // Semicolon
    (40, 0x27, 0x28, false), // Apostrophe
    (28, 0x24, 0x1C, false), // Enter
    // Row 4: ZXCV
    (42, 0x38, 0x2A, false), // LShift
    (44, 0x06, 0x2C, false), // Z
    (45, 0x07, 0x2D, false), // X
    (46, 0x08, 0x2E, false), // C
    (47, 0x09, 0x2F, false), // V
    (48, 0x0B, 0x30, false), // B
    (49, 0x2D, 0x31, false), // N
    (50, 0x2E, 0x32, false), // M
    (51, 0x2B, 0x33, false), // Comma
    (52, 0x2F, 0x34, false), // Dot
    (53, 0x2C, 0x35, false), // Slash
    (54, 0x3C, 0x36, false), // RShift
    // Row 5: Modifiers + Space
    (29, 0x3B, 0x1D, false), // LCtrl
    (125, 0x37, 0x5B, true), // LMeta / Cmd / Win
    (56, 0x3A, 0x38, false), // LAlt / Option
    (57, 0x31, 0x39, false), // Space
    (100, 0x3D, 0x38, true), // RAlt / ROption
    (126, 0x36, 0x5C, true), // RMeta / RCmd / RWin
    (97, 0x3E, 0x1D, true),  // RCtrl
    // Navigation
    (110, 0x72, 0x52, true), // Insert / Help
    (111, 0x75, 0x53, true), // Delete
    (102, 0x73, 0x47, true), // Home
    (107, 0x77, 0x4F, true), // End
    (104, 0x74, 0x49, true), // PageUp
    (109, 0x79, 0x51, true), // PageDown
    (103, 0x7E, 0x48, true), // Up
    (108, 0x7D, 0x50, true), // Down
    (105, 0x7B, 0x4B, true), // Left
    (106, 0x7C, 0x4D, true), // Right
    // Numpad
    (82, 0x52, 0x52, false), // KP0
    (79, 0x53, 0x4F, false), // KP1
    (80, 0x54, 0x50, false), // KP2
    (81, 0x55, 0x51, false), // KP3
    (75, 0x56, 0x4B, false), // KP4
    (76, 0x57, 0x4C, false), // KP5
    (77, 0x58, 0x4D, false), // KP6
    (71, 0x59, 0x47, false), // KP7
    (72, 0x5B, 0x48, false), // KP8
    (73, 0x5C, 0x49, false), // KP9
    (83, 0x41, 0x53, false), // KPDot
    (96, 0x4C, 0x1C, true),  // KPEnter
    (78, 0x45, 0x4E, false), // KPPlus
    (74, 0x4E, 0x4A, false), // KPMinus
    (55, 0x43, 0x37, false), // KPAsterisk
    (98, 0x4B, 0x35, true),  // KPSlash
    (86, 0x0A, 0x56, false), // ISO 102nd key (<>)
];

pub fn macos_to_evdev(cg_key: u16) -> Option<u16> {
    KEY_TABLE
        .iter()
        .find(|&&(_, mac, _, _)| mac == cg_key)
        .map(|&(ev, _, _, _)| ev)
}

pub fn evdev_to_macos(evdev: u16) -> Option<u16> {
    KEY_TABLE
        .iter()
        .find(|&&(ev, _, _, _)| ev == evdev)
        .map(|&(_, mac, _, _)| mac)
}

pub fn windows_scancode_to_evdev(scancode: u16, extended: bool) -> Option<u16> {
    KEY_TABLE
        .iter()
        .find(|&&(_, _, sc, ext)| sc == scancode && ext == extended)
        .map(|&(ev, _, _, _)| ev)
}

pub fn evdev_to_windows_scancode(evdev: u16) -> Option<(u16, bool)> {
    KEY_TABLE
        .iter()
        .find(|&&(ev, _, _, _)| ev == evdev)
        .map(|&(_, _, sc, ext)| (sc, ext))
}

pub fn x11_to_evdev(x11_keycode: u8) -> Option<u16> {
    (x11_keycode >= 8).then_some(u16::from(x11_keycode - 8))
}

pub fn evdev_to_x11(evdev: u16) -> Option<u8> {
    u8::try_from(evdev.checked_add(8)?).ok()
}

/// Parsed global hotkey chord (`Ctrl+Alt+Escape`, `Cmd+Shift+P`, etc.) matched inside OS capture hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub evdev: u16,
}

impl HotkeyChord {
    pub fn parse(raw: &str) -> Option<Self> {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut key: Option<u16> = None;

        for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "opt" | "option" => alt = true,
                "shift" => shift = true,
                "cmd" | "command" | "meta" | "super" | "win" => meta = true,
                token => key = token_to_evdev(token),
            }
        }
        Some(Self {
            ctrl,
            alt,
            shift,
            meta,
            evdev: key?,
        })
    }

    pub fn matches(self, evdev: u16, ctrl: bool, alt: bool, shift: bool, meta: bool) -> bool {
        self.evdev == evdev
            && self.ctrl == ctrl
            && self.alt == alt
            && self.shift == shift
            && self.meta == meta
    }
}

fn token_to_evdev(token: &str) -> Option<u16> {
    Some(match token {
        "esc" | "escape" => EVDEV_ESC,
        "space" => 57,
        "tab" => 15,
        "enter" | "return" => 28,
        "backspace" => 14,
        "delete" | "del" => 111,
        "insert" | "ins" => 110,
        "home" => 102,
        "end" => 107,
        "pageup" | "pgup" => 104,
        "pagedown" | "pgdn" => 109,
        "up" | "arrowup" => 103,
        "down" | "arrowdown" => 108,
        "left" | "arrowleft" => 105,
        "right" | "arrowright" => 106,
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
        "0" | "digit0" => 11,
        "1" | "digit1" => 2,
        "2" | "digit2" => 3,
        "3" | "digit3" => 4,
        "4" | "digit4" => 5,
        "5" | "digit5" => 6,
        "6" | "digit6" => 7,
        "7" | "digit7" => 8,
        "8" | "digit8" => 9,
        "9" | "digit9" => 10,
        "a" | "keya" => 30,
        "b" | "keyb" => 48,
        "c" | "keyc" => 46,
        "d" | "keyd" => 32,
        "e" | "keye" => 18,
        "f" | "keyf" => 33,
        "g" | "keyg" => 34,
        "h" | "keyh" => 35,
        "i" | "keyi" => 23,
        "j" | "keyj" => 36,
        "k" | "keyk" => 37,
        "l" | "keyl" => 38,
        "m" | "keym" => 50,
        "n" | "keyn" => 49,
        "o" | "keyo" => 24,
        "p" | "keyp" => 25,
        "q" | "keyq" => 16,
        "r" | "keyr" => 19,
        "s" | "keys" => 31,
        "t" | "keyt" => 20,
        "u" | "keyu" => 22,
        "v" | "keyv" => 47,
        "w" | "keyw" => 17,
        "x" | "keyx" => 45,
        "y" | "keyy" => 21,
        "z" | "keyz" => 44,
        "-" | "minus" => 12,
        "=" | "equal" => 13,
        "[" | "bracketleft" => 26,
        "]" | "bracketright" => 27,
        "\\" | "backslash" => 43,
        ";" | "semicolon" => 39,
        "'" | "quote" => 40,
        "`" | "backquote" => 41,
        "," | "comma" => 51,
        "." | "period" => 52,
        "/" | "slash" => 53,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_chord_parses_and_matches() {
        let c = HotkeyChord::parse("Ctrl+Alt+Escape").unwrap();
        assert!(c.matches(EVDEV_ESC, true, true, false, false));
        assert!(!c.matches(EVDEV_ESC, true, false, false, false));
        let p = HotkeyChord::parse("Cmd+Shift+P").unwrap();
        assert!(p.matches(25, false, false, true, true));
    }

    #[test]
    fn roundtrip_common_keys_across_all_platforms() {
        for &(ev, mac, sc, ext) in KEY_TABLE {
            assert_eq!(macos_to_evdev(mac), Some(ev));
            assert_eq!(evdev_to_macos(ev), Some(mac));
            assert_eq!(windows_scancode_to_evdev(sc, ext), Some(ev));
            assert_eq!(evdev_to_windows_scancode(ev), Some((sc, ext)));
            let x11 = evdev_to_x11(ev).unwrap();
            assert_eq!(x11_to_evdev(x11), Some(ev));
        }
    }

    #[test]
    fn swap_cmd_ctrl_works() {
        assert_eq!(maybe_swap_cmd_ctrl(EVDEV_LCTRL, true), EVDEV_LMETA);
        assert_eq!(maybe_swap_cmd_ctrl(EVDEV_LMETA, true), EVDEV_LCTRL);
        assert_eq!(maybe_swap_cmd_ctrl(EVDEV_LCTRL, false), EVDEV_LCTRL);
    }
}
