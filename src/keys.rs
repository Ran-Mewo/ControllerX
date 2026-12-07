//! Key / mouse-button names used in the config file, and HID usage <-> scancode
//! translation.
//!
//! Keys are identified by their USB HID usage (Keyboard/Keypad page 0x07), which
//! is exactly what the keyboard sends over USB.

use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl MouseButton {
    /// HID button number (1-based) -> button.
    pub fn from_hid(n: u16) -> Option<MouseButton> {
        Some(match n {
            1 => MouseButton::Left,
            2 => MouseButton::Right,
            3 => MouseButton::Middle,
            4 => MouseButton::X1,
            5 => MouseButton::X2,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Wheel {
    Up,
    Down,
    Left,
    Right,
}

impl Wheel {
    pub const ALL: [Wheel; 4] = [Wheel::Up, Wheel::Down, Wheel::Left, Wheel::Right];
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Anything a user can press.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Input {
    /// HID keyboard usage (page 0x07).
    Key(u16),
    Mouse(MouseButton),
    Wheel(Wheel),
}

pub mod usage {
    pub const DELETE: u16 = 0x4C;
    pub const KP_DECIMAL: u16 = 0x63;
    pub const LCTRL: u16 = 0xE0;
    pub const LALT: u16 = 0xE2;
    pub const RCTRL: u16 = 0xE4;
    pub const RALT: u16 = 0xE6;
}

const fn k(u: u16) -> Input {
    Input::Key(u)
}

/// (name, input). Matching is case-insensitive; the first name for an input is canonical.
const NAMES: &[(&str, Input)] = &[
    ("A", k(0x04)), ("B", k(0x05)), ("C", k(0x06)), ("D", k(0x07)), ("E", k(0x08)), ("F", k(0x09)),
    ("G", k(0x0A)), ("H", k(0x0B)), ("I", k(0x0C)), ("J", k(0x0D)), ("K", k(0x0E)), ("L", k(0x0F)),
    ("M", k(0x10)), ("N", k(0x11)), ("O", k(0x12)), ("P", k(0x13)), ("Q", k(0x14)), ("R", k(0x15)),
    ("S", k(0x16)), ("T", k(0x17)), ("U", k(0x18)), ("V", k(0x19)), ("W", k(0x1A)), ("X", k(0x1B)),
    ("Y", k(0x1C)), ("Z", k(0x1D)),
    ("1", k(0x1E)), ("2", k(0x1F)), ("3", k(0x20)), ("4", k(0x21)), ("5", k(0x22)),
    ("6", k(0x23)), ("7", k(0x24)), ("8", k(0x25)), ("9", k(0x26)), ("0", k(0x27)),
    ("Enter", k(0x28)), ("Escape", k(0x29)), ("Esc", k(0x29)), ("Backspace", k(0x2A)), ("Tab", k(0x2B)),
    ("Space", k(0x2C)), ("Minus", k(0x2D)), ("Equals", k(0x2E)), ("LeftBracket", k(0x2F)),
    ("RightBracket", k(0x30)), ("Backslash", k(0x31)), ("Semicolon", k(0x33)), ("Apostrophe", k(0x34)),
    ("Grave", k(0x35)), ("Backtick", k(0x35)), ("Tilde", k(0x35)),
    ("Comma", k(0x36)), ("Period", k(0x37)), ("Slash", k(0x38)), ("CapsLock", k(0x39)),
    ("F1", k(0x3A)), ("F2", k(0x3B)), ("F3", k(0x3C)), ("F4", k(0x3D)), ("F5", k(0x3E)), ("F6", k(0x3F)),
    ("F7", k(0x40)), ("F8", k(0x41)), ("F9", k(0x42)), ("F10", k(0x43)), ("F11", k(0x44)), ("F12", k(0x45)),
    ("PrintScreen", k(0x46)), ("ScrollLock", k(0x47)), ("Pause", k(0x48)), ("Insert", k(0x49)),
    ("Home", k(0x4A)), ("PageUp", k(0x4B)), ("Delete", k(0x4C)), ("End", k(0x4D)), ("PageDown", k(0x4E)),
    ("Right", k(0x4F)), ("Left", k(0x50)), ("Down", k(0x51)), ("Up", k(0x52)),
    ("NumLock", k(0x53)), ("NumpadDivide", k(0x54)), ("NumpadMultiply", k(0x55)), ("NumpadMinus", k(0x56)),
    ("NumpadPlus", k(0x57)), ("NumpadEnter", k(0x58)),
    ("Numpad1", k(0x59)), ("Numpad2", k(0x5A)), ("Numpad3", k(0x5B)), ("Numpad4", k(0x5C)), ("Numpad5", k(0x5D)),
    ("Numpad6", k(0x5E)), ("Numpad7", k(0x5F)), ("Numpad8", k(0x60)), ("Numpad9", k(0x61)), ("Numpad0", k(0x62)),
    ("NumpadDecimal", k(0x63)), ("NonUSBackslash", k(0x64)), ("Menu", k(0x65)),
    ("F13", k(0x68)), ("F14", k(0x69)), ("F15", k(0x6A)), ("F16", k(0x6B)), ("F17", k(0x6C)), ("F18", k(0x6D)),
    ("F19", k(0x6E)), ("F20", k(0x6F)), ("F21", k(0x70)), ("F22", k(0x71)), ("F23", k(0x72)), ("F24", k(0x73)),
    ("LeftCtrl", k(0xE0)), ("Ctrl", k(0xE0)), ("LeftShift", k(0xE1)), ("Shift", k(0xE1)),
    ("LeftAlt", k(0xE2)), ("Alt", k(0xE2)), ("LeftWin", k(0xE3)),
    ("RightCtrl", k(0xE4)), ("RightShift", k(0xE5)), ("RightAlt", k(0xE6)), ("RightWin", k(0xE7)),
    ("MouseLeft", Input::Mouse(MouseButton::Left)), ("LMB", Input::Mouse(MouseButton::Left)),
    ("MouseRight", Input::Mouse(MouseButton::Right)), ("RMB", Input::Mouse(MouseButton::Right)),
    ("MouseMiddle", Input::Mouse(MouseButton::Middle)), ("MMB", Input::Mouse(MouseButton::Middle)),
    ("Mouse4", Input::Mouse(MouseButton::X1)), ("Mouse5", Input::Mouse(MouseButton::X2)),
    ("WheelUp", Input::Wheel(Wheel::Up)), ("WheelDown", Input::Wheel(Wheel::Down)),
    ("WheelLeft", Input::Wheel(Wheel::Left)), ("WheelRight", Input::Wheel(Wheel::Right)),
];

pub fn parse(name: &str) -> Option<Input> {
    let name = name.trim();
    NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|&(_, i)| i)
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match NAMES.iter().find(|(_, i)| i == self) {
            Some((n, _)) => f.write_str(n),
            None => match self {
                Input::Key(u) => write!(f, "Key({u:#04x})"),
                other => write!(f, "{other:?}"),
            },
        }
    }
}

/// How to give a key back to Windows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Forward {
    /// Set-1 scancode, plus whether it has the E0 (extended) prefix.
    Scan(u16, bool),
    /// Virtual-key code, plus whether it's an extended key.
    Vk(u16, bool),
}

/// HID keyboard usage -> what to inject so Windows sees the same key.
pub fn forward_key(u: u16) -> Option<Forward> {
    use Forward::{Scan, Vk};
    // Letters, in HID order a..z.
    const LETTERS: [u16; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19,
        0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    const F13_24: [u16; 12] = [0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76];
    Some(match u {
        0x04..=0x1D => Scan(LETTERS[(u - 0x04) as usize], false),
        0x1E..=0x27 => Scan(0x02 + (u - 0x1E), false), // 1..9, 0
        0x28 => Scan(0x1C, false),
        0x29 => Scan(0x01, false),
        0x2A => Scan(0x0E, false),
        0x2B => Scan(0x0F, false),
        0x2C => Scan(0x39, false),
        0x2D => Scan(0x0C, false),
        0x2E => Scan(0x0D, false),
        0x2F => Scan(0x1A, false),
        0x30 => Scan(0x1B, false),
        0x31 | 0x32 => Scan(0x2B, false),
        0x33 => Scan(0x27, false),
        0x34 => Scan(0x28, false),
        0x35 => Scan(0x29, false),
        0x36 => Scan(0x33, false),
        0x37 => Scan(0x34, false),
        0x38 => Scan(0x35, false),
        0x39 => Scan(0x3A, false),
        0x3A..=0x43 => Scan(0x3B + (u - 0x3A), false), // F1..F10
        0x44 => Scan(0x57, false),
        0x45 => Scan(0x58, false),
        0x46 => Scan(0x37, true),
        0x47 => Scan(0x46, false),
        0x48 => Vk(0x13, false), // VK_PAUSE (its scancode is a special E1 sequence)
        0x49 => Scan(0x52, true),
        0x4A => Scan(0x47, true),
        0x4B => Scan(0x49, true),
        0x4C => Scan(0x53, true),
        0x4D => Scan(0x4F, true),
        0x4E => Scan(0x51, true),
        0x4F => Scan(0x4D, true),
        0x50 => Scan(0x4B, true),
        0x51 => Scan(0x50, true),
        0x52 => Scan(0x48, true),
        0x53 => Vk(0x90, true), // VK_NUMLOCK
        0x54 => Scan(0x35, true),
        0x55 => Scan(0x37, false),
        0x56 => Scan(0x4A, false),
        0x57 => Scan(0x4E, false),
        0x58 => Scan(0x1C, true),
        0x59 => Scan(0x4F, false),
        0x5A => Scan(0x50, false),
        0x5B => Scan(0x51, false),
        0x5C => Scan(0x4B, false),
        0x5D => Scan(0x4C, false),
        0x5E => Scan(0x4D, false),
        0x5F => Scan(0x47, false),
        0x60 => Scan(0x48, false),
        0x61 => Scan(0x49, false),
        0x62 => Scan(0x52, false),
        0x63 => Scan(0x53, false),
        0x64 => Scan(0x56, false),
        0x65 => Scan(0x5D, true),
        0x67 => Scan(0x59, false),
        0x68..=0x73 => Scan(F13_24[(u - 0x68) as usize], false),
        0x7F => Vk(0xAD, true), // mute
        0x80 => Vk(0xAF, true), // volume up
        0x81 => Vk(0xAE, true), // volume down
        0x85 => Scan(0x7E, false),
        0x87 => Scan(0x73, false),
        0x88 => Scan(0x70, false),
        0x89 => Scan(0x7D, false),
        0x8A => Scan(0x79, false),
        0x8B => Scan(0x7B, false),
        0xE0 => Scan(0x1D, false),
        0xE1 => Scan(0x2A, false),
        0xE2 => Scan(0x38, false),
        0xE3 => Scan(0x5B, true),
        0xE4 => Scan(0x1D, true),
        0xE5 => Scan(0x36, false),
        0xE6 => Scan(0x38, true),
        0xE7 => Scan(0x5C, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        assert_eq!(parse("grave"), Some(Input::Key(0x35)));
        assert_eq!(Input::Key(0x35).to_string(), "Grave");
        assert_eq!(parse("WheelUp"), Some(Input::Wheel(Wheel::Up)));
        assert_eq!(parse("nope"), None);
    }

    #[test]
    fn every_named_key_can_be_forwarded() {
        for (name, input) in NAMES {
            if let Input::Key(u) = input {
                assert!(forward_key(*u).is_some(), "{name} has no scancode");
            }
        }
    }

    #[test]
    fn scancodes_spot_check() {
        assert_eq!(forward_key(0x1A), Some(Forward::Scan(0x11, false))); // W
        assert_eq!(forward_key(0x27), Some(Forward::Scan(0x0B, false))); // 0
        assert_eq!(forward_key(0x52), Some(Forward::Scan(0x48, true))); // Up
        assert_eq!(forward_key(0x45), Some(Forward::Scan(0x58, false))); // F12
    }
}
