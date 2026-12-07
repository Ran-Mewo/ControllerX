//! Everything that guarantees the keyboard and mouse always find their way back
//! to Windows, whatever happens to the main process.
//!
//! * Watchdog: a detached copy of this exe (`--watchdog <pid>`) waits for the main
//!   process to exit - cleanly, crashed or killed - and then gives every taken
//!   device back. The main process also sends it a heartbeat; if that stops for
//!   30 s (hung), the watchdog kills the main process and gives devices back.
//! * Boot task: a scheduled task runs `--restore` at system start, covering a
//!   power cut or blue screen while devices were taken. Removed on clean exit.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateMutexW, DETACHED_PROCESS, GetCurrentProcess, OpenProcess,
    OpenProcessToken, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

use crate::usbtake;

const TASK_NAME: &str = "ControllerX - give keyboard and mouse back";
const HANG_TIMEOUT_MS: u64 = 30_000;

pub struct Watchdog {
    _child: Child,
    stdin: ChildStdin,
}

impl Watchdog {
    pub fn spawn() -> Result<Watchdog, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .arg("--watchdog")
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Not attached to our console, so closing the window doesn't kill it too.
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start the watchdog: {e}"))?;
        let stdin = child.stdin.take().ok_or("watchdog has no stdin")?;
        Ok(Watchdog { _child: child, stdin })
    }

    pub fn beat(&mut self) {
        let _ = self.stdin.write_all(b".");
        let _ = self.stdin.flush();
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Body of the `--watchdog <pid>` process.
pub fn run_watchdog(pid: u32) {
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
    if !parent.is_null() {
        let last = Arc::new(AtomicU64::new(now_ms()));
        {
            let last = last.clone();
            thread::spawn(move || {
                let mut stdin = std::io::stdin();
                let mut b = [0u8; 64];
                while let Ok(n) = stdin.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    last.store(now_ms(), Ordering::Relaxed);
                }
            });
        }
        loop {
            if unsafe { WaitForSingleObject(parent, 1000) } == WAIT_OBJECT_0 {
                break;
            }
            if now_ms().saturating_sub(last.load(Ordering::Relaxed)) > HANG_TIMEOUT_MS {
                unsafe {
                    TerminateProcess(parent, 1);
                    WaitForSingleObject(parent, 5000);
                }
                break;
            }
        }
        unsafe { CloseHandle(parent) };
    }
    // Let Windows finish whatever the main process was in the middle of, then give
    // everything back. Failures stay recorded, so keep retrying for a while.
    for _ in 0..10 {
        usbtake::wait_installs(10_000);
        if usbtake::give_back_all().iter().all(|(_, r)| r.is_ok()) {
            break;
        }
        thread::sleep(Duration::from_secs(3));
    }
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

pub fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

/// When this process has its own console window (e.g. started by the UAC
/// prompt), keep it open so the output can be read.
pub fn pause_if_own_console() {
    let mut ids = [0u32; 4];
    if unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) } == 1 {
        println!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}
