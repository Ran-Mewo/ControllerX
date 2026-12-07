//! Last-resort key/button releases with `SendInput`.
//!
//! Normal input is never simulated: while OFF, Windows owns the real devices.
//! This is only used when switching ON while something is still held down after
//! waiting for it to be released - Windows saw it go down, so it must also see
//! it go up, or it would stay stuck in the game.

use std::mem::size_of;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use crate::keys::{Forward, MouseButton, forward_key};

fn send(input: INPUT) {
    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
}

/// Release a HID keyboard usage.
pub fn key_up(usage: u16) {
    let (vk, scan, flags) = match forward_key(usage) {
        Some(Forward::Scan(scan, ext)) => (0, scan, KEYEVENTF_SCANCODE | if ext { KEYEVENTF_EXTENDEDKEY } else { 0 }),
        Some(Forward::Vk(vk, ext)) => (vk, 0, if ext { KEYEVENTF_EXTENDEDKEY } else { 0 }),
        None => return,
    };
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags | KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 },
        },
    });
}

/// Mouse buttons Windows currently has as held.
pub fn mouse_buttons_down() -> Vec<MouseButton> {
    [
        (VK_LBUTTON, MouseButton::Left),
        (VK_RBUTTON, MouseButton::Right),
        (VK_MBUTTON, MouseButton::Middle),
        (VK_XBUTTON1, MouseButton::X1),
        (VK_XBUTTON2, MouseButton::X2),
    ]
    .into_iter()
    .filter(|&(vk, _)| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0)
    .map(|(_, b)| b)
    .collect()
}

/// Release a mouse button.
pub fn mouse_up(b: MouseButton) {
    let (flags, data) = match b {
        MouseButton::Left => (MOUSEEVENTF_LEFTUP, 0),
        MouseButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
        MouseButton::X1 => (MOUSEEVENTF_XUP, 1),
        MouseButton::X2 => (MOUSEEVENTF_XUP, 2),
    };
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    });
}
