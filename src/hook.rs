//! Fallback for keyboards that can't be moved to WinUSB (laptop PS/2 keyboards,
//! Bluetooth, ...): a low-level keyboard hook - PadForge's "Consume Mapped
//! Inputs (Hooks)". Keys it swallows never reach Raw Input, so games don't see
//! them (verified: a WH_KEYBOARD_LL hook that eats a key also hides it from
//! WM_INPUT, unlike WH_MOUSE_LL, which can't hide mouse motion).
//!
//! While emulation is ON every physical key is swallowed and handed to the
//! controller. While OFF keys pass through untouched, except the toggle key,
//! which is always swallowed.

use std::collections::HashSet;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP,
    MSG, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL,
};

use crate::Msg;
use crate::keys::{Forward, forward_key};

static TX: OnceLock<Sender<Msg>> = OnceLock::new();
static SWALLOW: AtomicBool = AtomicBool::new(false);
/// Keys Windows saw go down before swallowing started: their release still goes to Windows.
static PASS_UP: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
static TOGGLE: AtomicU16 = AtomicU16::new(0);
/// (scancode | 0x100 if extended) -> HID usage.
static SCAN_TO_USAGE: OnceLock<Vec<u16>> = OnceLock::new();

fn usage_from(vk: u32, scan: u32, extended: bool) -> Option<u16> {
    match vk {
        0x13 => return Some(0x48), // Pause
        0x90 => return Some(0x53), // NumLock
        _ => {}
    }
    let table = SCAN_TO_USAGE.get_or_init(|| {
        let mut t = vec![0u16; 0x200];
        for u in 0x04..=0xE7u16 {
            if let Some(Forward::Scan(s, ext)) = forward_key(u) {
                let i = (s as usize & 0xFF) | if ext { 0x100 } else { 0 };
                if t[i] == 0 {
                    t[i] = u;
                }
            }
        }
        t
    });
    let i = (scan as usize & 0xFF) | if extended { 0x100 } else { 0 };
    Some(table[i]).filter(|&u| u != 0)
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // Injected input always passes.
        if k.flags & LLKHF_INJECTED == 0
            && let Some(u) = usage_from(k.vkCode, k.scanCode, k.flags & LLKHF_EXTENDED != 0)
        {
            let up = k.flags & LLKHF_UP != 0;
            if let Some(tx) = TX.get() {
                let _ = tx.send(Msg::NativeKey(u, !up));
            }
            let toggle = u == TOGGLE.load(Ordering::Relaxed);
            let pass_up = up && (u as usize) < 256 && PASS_UP[u as usize].swap(false, Ordering::Relaxed);
            if toggle || (SWALLOW.load(Ordering::Relaxed) && !pass_up) {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

pub fn start(tx: Sender<Msg>, toggle: u16) {
    let _ = TX.set(tx);
    TOGGLE.store(toggle, Ordering::Relaxed);
    thread::spawn(|| unsafe {
        // Windows drops hooks that answer too slowly; keep this thread snappy.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        if SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), GetModuleHandleW(std::ptr::null()), 0).is_null() {
            crate::log("warning: keyboard hook failed - non-USB keyboards won't be hidden.".into());
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

/// Start or stop swallowing physical keys. `held` are keys Windows already saw go
/// down; their key-up is let through so nothing stays stuck.
pub fn set_swallow(on: bool, held: &HashSet<u16>) {
    for (u, p) in PASS_UP.iter().enumerate() {
        p.store(on && held.contains(&(u as u16)), Ordering::Relaxed);
    }
    SWALLOW.store(on, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    #[test]
    fn reverse_scancodes() {
        assert_eq!(super::usage_from(0, 0x11, false), Some(0x1A)); // W
        assert_eq!(super::usage_from(0, 0x48, true), Some(0x52)); // Up
        assert_eq!(super::usage_from(0, 0x48, false), Some(0x60)); // Numpad 8
        assert_eq!(super::usage_from(0, 0x29, false), Some(0x35)); // Grave
        assert_eq!(super::usage_from(0, 0x1D, true), Some(0xE4)); // Right Ctrl
        assert_eq!(super::usage_from(0x90, 0x45, true), Some(0x53)); // NumLock
        assert_eq!(super::usage_from(0, 0x2A, true), None); // fake shift from NumLock arrows
    }
}
