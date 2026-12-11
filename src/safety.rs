//! Everything that guarantees the keyboard and mouse always find their way back
//! to Windows, whatever happens to the main process.
//!
//! * Watchdog: a detached copy of this exe (`--watchdog <pid>`) sleeps until the
//!   main process exits - cleanly, crashed or killed - and then gives every
//!   taken device back.
//! * Boot task: a scheduled task runs `--restore` at system start, covering a
//!   power cut or blue screen while devices were taken. Removed on clean exit.

use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenSessionId};
use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateMutexW, DETACHED_PROCESS, GetCurrentProcess, INFINITE,
    OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use crate::usbtake;

const TASK_NAME: &str = "ControllerX - give keyboard and mouse back";

pub struct Watchdog {
    _child: Child,
}

impl Watchdog {
    pub fn spawn() -> Result<Watchdog, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let child = Command::new(exe)
            .arg("--watchdog")
            .arg(std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Not attached to our console, so closing the window doesn't kill it too.
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start the watchdog: {e}"))?;
        Ok(Watchdog { _child: child })
    }
}

/// Body of the `--watchdog <pid>` process.
pub fn run_watchdog(pid: u32) {
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if !parent.is_null() {
        unsafe {
            WaitForSingleObject(parent, INFINITE);
            CloseHandle(parent);
        }
    }
    // Let Windows finish whatever the main process was in the middle of, then
    // give everything back. Anything that still fails stays in the journal, and
    // the boot task (left in place, as the main process didn't exit cleanly)
    // tries again at the next start.
    usbtake::wait_installs();
    let _ = usbtake::give_back_all();
}

pub fn install_boot_task() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let out = Command::new("schtasks")
        .args(["/Create", "/F", "/TN", TASK_NAME, "/SC", "ONSTART", "/RU", "SYSTEM", "/RL", "HIGHEST", "/TR"])
        .arg(format!("\"{}\" --restore", exe.display()))
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub fn remove_boot_task() {
    let _ = Command::new("schtasks")
        .args(["/Delete", "/F", "/TN", TASK_NAME])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// Re-launch this exe elevated (UAC prompt) with the same arguments.
pub fn relaunch_elevated() -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params: Vec<String> = std::env::args().skip(1).map(|a| format!("\"{a}\"")).collect();
    let w = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
    let (verb, file, params) = (w("runas"), w(&exe.to_string_lossy()), w(&params.join(" ")));
    let r = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), SW_SHOWNORMAL)
    };
    if r as isize > 32 { Ok(()) } else { Err("administrator rights were not granted".into()) }
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

/// False if another ControllerX is already running.
pub fn single_instance() -> bool {
    let name: Vec<u16> = "Global\\ControllerX-running".encode_utf16().chain([0]).collect();
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    // Intentionally leaked: held for the life of the process.
    !h.is_null() && unsafe { GetLastError() } != ERROR_ALREADY_EXISTS
}

/// Is the normal desktop active? (False on the lock screen, UAC prompts and the
/// Ctrl+Alt+Del screen, where our keyboard hook doesn't run.)
pub fn on_default_desktop() -> bool {
    unsafe {
        let h = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(h, UOI_NAME, name.as_mut_ptr().cast(), (name.len() * 2) as u32, &mut need);
        CloseDesktop(h);
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        ok != 0 && String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
    }
}

/// The Windows session this process runs in. Session 0 is the services session,
/// where the boot task runs and nobody can see a window.
fn session_id() -> Option<u32> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let (mut id, mut len) = (0u32, 0u32);
        let ok = GetTokenInformation(token, TokenSessionId, (&mut id as *mut u32).cast(), 4, &mut len);
        CloseHandle(token);
        (ok != 0).then_some(id)
    }
}

/// When this process has its own console window (e.g. started by the UAC
/// prompt), keep it open until Enter so the output can be read.
///
/// Not in session 0: that's where the boot task runs `--restore`, as SYSTEM.
/// It gets a console of its own there too, but nobody can see it or press
/// Enter, so waiting would leave the process behind forever.
pub fn pause_if_own_console() {
    if session_id().is_none_or(|s| s == 0) {
        return;
    }
    let mut ids = [0u32; 4];
    if unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) } == 1 {
        println!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}
