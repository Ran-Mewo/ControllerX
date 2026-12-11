//! Fallback for keyboards that can't be moved to WinUSB (laptop PS/2 keyboards,
//! Bluetooth, ...): a low-level keyboard hook - PadForge's "Consume Mapped
//! Inputs (Hooks)". Keys it swallows never reach Raw Input, so games don't see
//! them (verified: a WH_KEYBOARD_LL hook that eats a key also hides it from
//! WM_INPUT, unlike WH_MOUSE_LL, which can't hide mouse motion).
//!
//! While emulation is ON every physical key is swallowed and handed to the
//! controller. While OFF keys pass through untouched, except the toggle key,
//! which is always swallowed.
//!
//! The same thread also reports desktop switches (lock screen, UAC, Ctrl+Alt+Del)
//! and, only when asked, watches for held mouse buttons to be let go.

use std::collections::HashSet;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU16, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT,
    WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_XBUTTONDOWN, WM_XBUTTONUP,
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
/// The hook thread, for posting it requests.
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// While watching: the mouse hook, and the buttons still down (bit per button).
static MOUSE_HOOK: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
static MOUSE_DOWN: AtomicU8 = AtomicU8::new(0);

/// Thread message: start watching for held mouse buttons to be let go.
const WM_WATCH_MOUSE: u32 = WM_APP + 1;
/// Thread message: every button is up; stop watching.
const WM_MOUSE_ALL_UP: u32 = WM_APP + 2;

fn send(msg: Msg) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(msg);
    }
}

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

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // Injected input always passes.
        if k.flags & LLKHF_INJECTED == 0
            && let Some(u) = usage_from(k.vkCode, k.scanCode, k.flags & LLKHF_EXTENDED != 0)
        {
            let up = k.flags & LLKHF_UP != 0;
            send(Msg::NativeKey(u, !up));
            let toggle = u == TOGGLE.load(Ordering::Relaxed);
            let pass_up = up && (u as usize) < 256 && PASS_UP[u as usize].swap(false, Ordering::Relaxed);
            if toggle || (SWALLOW.load(Ordering::Relaxed) && !pass_up) {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Mouse buttons as bits: left, right, middle, X1, X2.
fn button_bit(msg: u32, mouse_data: u32) -> Option<(u8, bool)> {
    let x = if mouse_data >> 16 == 1 { 8 } else { 16 };
    Some(match msg {
        WM_LBUTTONDOWN => (1, true),
        WM_LBUTTONUP => (1, false),
        WM_RBUTTONDOWN => (2, true),
        WM_RBUTTONUP => (2, false),
        WM_MBUTTONDOWN => (4, true),
        WM_MBUTTONUP => (4, false),
        WM_XBUTTONDOWN => (x, true),
        WM_XBUTTONUP => (x, false),
        _ => return None,
    })
}

/// Only installed while waiting for held buttons to be let go. Never blocks anything.
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if let Some((bit, down)) = button_bit(wparam as u32, m.mouseData) {
            let now = if down {
                MOUSE_DOWN.fetch_or(bit, Ordering::Relaxed) | bit
            } else {
                MOUSE_DOWN.fetch_and(!bit, Ordering::Relaxed) & !bit
            };
            if now == 0 {
                // Can't unhook from inside the hook: let the thread do it.
                unsafe { PostThreadMessageW(THREAD_ID.load(Ordering::Relaxed), WM_MOUSE_ALL_UP, 0, 0) };
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn desktop_switched(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    send(Msg::DesktopSwitched);
}

/// Mouse buttons Windows currently has as held, as bits.
fn buttons_down() -> u8 {
    [(VK_LBUTTON, 1), (VK_RBUTTON, 2), (VK_MBUTTON, 4), (VK_XBUTTON1, 8), (VK_XBUTTON2, 16)]
        .into_iter()
        .filter(|&(vk, _)| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0)
        .fold(0, |bits, (_, bit)| bits | bit)
}

pub fn mouse_buttons_down() -> bool {
    buttons_down() != 0
}

/// Start watching (if not already): once no mouse button is held any more,
/// `Msg::MouseButtonsUp` is sent.
pub fn watch_mouse_buttons() {
    unsafe { PostThreadMessageW(THREAD_ID.load(Ordering::Relaxed), WM_WATCH_MOUSE, 0, 0) };
}

fn start_mouse_watch() {
    if MOUSE_HOOK.load(Ordering::Relaxed).is_null() {
        let h = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), GetModuleHandleW(std::ptr::null()), 0) };
        if h.is_null() {
            send(Msg::MouseButtonsUp); // can't watch: don't hold the mouse back forever
            return;
        }
        MOUSE_HOOK.store(h, Ordering::Relaxed);
    }
    // Read the state after hooking: a release from here on reaches the hook
    // (Windows waits for it before updating this state), so none is missed.
    MOUSE_DOWN.store(buttons_down(), Ordering::Relaxed);
    if MOUSE_DOWN.load(Ordering::Relaxed) == 0 {
        stop_mouse_watch();
    }
}

fn stop_mouse_watch() {
    let h = MOUSE_HOOK.swap(null_mut(), Ordering::Relaxed);
    if !h.is_null() {
        unsafe { UnhookWindowsHookEx(h) };
        send(Msg::MouseButtonsUp);
    }
}

/// Start the hook thread; returns once the keyboard hook is in place.
pub fn start(tx: Sender<Msg>, toggle: u16) {
    let _ = TX.set(tx);
    TOGGLE.store(toggle, Ordering::Relaxed);
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::spawn(move || unsafe {
        // Windows drops hooks that answer too slowly; keep this thread snappy.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        // Create the message queue, so requests posted to this thread arrive.
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
        THREAD_ID.store(GetCurrentThreadId(), Ordering::Relaxed);
        if SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), GetModuleHandleW(std::ptr::null()), 0).is_null() {
            crate::log("warning: keyboard hook failed - non-USB keyboards won't be hidden.".into());
        }
        let desktop = EVENT_SYSTEM_DESKTOPSWITCH;
        if SetWinEventHook(desktop, desktop, null_mut(), Some(desktop_switched), 0, 0, WINEVENT_OUTOFCONTEXT).is_null() {
            crate::log("warning: can't watch for the lock / UAC screen.".into());
        }
        let _ = ready_tx.send(());
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                WM_WATCH_MOUSE => start_mouse_watch(),
                // Unless a button went down again in the meantime.
                WM_MOUSE_ALL_UP if MOUSE_DOWN.load(Ordering::Relaxed) == 0 => stop_mouse_watch(),
                WM_MOUSE_ALL_UP => {}
                _ => {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    });
    let _ = ready_rx.recv();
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

    #[test]
    fn mouse_button_bits() {
        use super::*;
        assert_eq!(button_bit(WM_LBUTTONDOWN, 0), Some((1, true)));
        assert_eq!(button_bit(WM_RBUTTONUP, 0), Some((2, false)));
        assert_eq!(button_bit(WM_XBUTTONUP, 1 << 16), Some((8, false)));
        assert_eq!(button_bit(WM_XBUTTONDOWN, 2 << 16), Some((16, true)));
        assert_eq!(button_bit(0x200, 0), None); // mouse move
    }
}
