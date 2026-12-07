//! ControllerX: keyboard + mouse -> virtual Xbox 360 controller.
//!
//! * The toggle key (grave by default) switches emulation ON and OFF.
//! * ON: your USB keyboard and mouse are moved onto Windows' WinUSB driver (same
//!   trick as PadForge's "Use Only in PadForge"), so Windows - and therefore every
//!   game and app - can't see them at all. We read them directly and drive a
//!   virtual Xbox 360 controller (ViGEmBus). Keyboards that can't be moved (laptop
//!   PS/2, Bluetooth) are blocked with a low-level keyboard hook instead.
//! * OFF: the devices go back to Windows' own drivers. Windows gets your real
//!   hardware again - nothing is simulated.
//! * On exit (or crash, via the watchdog / boot task) the devices go back too.

// The exe is named ControllerX.
#![allow(non_snake_case)]

mod config;
mod hid;
mod hook;
mod inject;
mod keys;
mod pad;
mod safety;
mod usbtake;
mod winusb;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hid::{Decoder, Event};
use keys::{Input, usage};
use pad::Shared;
use safety::Watchdog;
use windows_sys::Win32::Foundation::BOOL;
use windows_sys::Win32::System::Console::{CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Diagnostics::Debug::Beep;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
use winusb::UsbHid;

const VIGEM_HELP: &str = "The ViGEmBus driver is required.
  Install ViGEmBus_1.22.0_x64_x86_arm64.exe from https://github.com/nefarius/ViGEmBus/releases";

/// The first time emulation is switched ON, a key has to arrive within this time
/// (proving we can still hear the toggle key), or everything goes back to Windows.
const VERIFY_SECONDS: u64 = 20;
/// How long switching ON waits for keys and buttons Windows has as held to be released.
const RELEASE_WAIT: Duration = Duration::from_secs(2);
/// After a switch, ignore the toggle key briefly (devices re-report held keys).
const TOGGLE_COOLDOWN: Duration = Duration::from_millis(300);

static LOG: OnceLock<Sender<String>> = OnceLock::new();
static QUIT: AtomicBool = AtomicBool::new(false);
static CLEAN: AtomicBool = AtomicBool::new(false);

/// Print without ever blocking the caller (a console in selection mode blocks
/// `println!`, and the input loop must never stall while it owns the keyboard).
pub fn log(msg: String) {
    match LOG.get() {
        Some(tx) => {
            let _ = tx.send(msg);
        }
        None => println!("{msg}"),
    }
}

fn beep(freq: u32) {
    thread::spawn(move || unsafe {
        Beep(freq, 70);
    });
}

unsafe extern "system" fn on_console_ctrl(kind: u32) -> BOOL {
    QUIT.store(true, Ordering::SeqCst);
    if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        // Windows kills us when this returns; give the main thread time to hand
        // the devices back (the watchdog covers it if this isn't enough).
        for _ in 0..90 {
            if CLEAN.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    1
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str);

    // Switching device drivers needs admin: re-launch with a UAC prompt if needed.
    // The watchdog is always started elevated; --restore must never get stuck on a
    // prompt (it also runs from the boot task), so it just tries its best.
    if !matches!(mode, Some("--list" | "--watchdog")) && !safety::is_elevated() {
        if safety::relaunch_elevated().is_ok() {
            return;
        }
        if mode != Some("--restore") {
            eprintln!("ControllerX needs to run as administrator.");
            std::process::exit(1);
        }
    }

    match mode {
        Some("--watchdog") => {
            if let Some(pid) = args.get(2).and_then(|p| p.parse().ok()) {
                safety::run_watchdog(pid);
            }
            return;
        }
        Some("--restore") => {
            restore(&args[2..]);
            safety::remove_boot_task();
            safety::pause_if_own_console();
            return;
        }
        Some("--list") => {
            list_devices();
            return;
        }
        Some("--probe") => {
            probe(args.get(2).map(String::as_str).unwrap_or(""));
            safety::pause_if_own_console();
            return;
        }
        _ => {}
    }

    let (tx, rx) = mpsc::channel::<String>();
    let _ = LOG.set(tx);
    let printer = thread::spawn(move || {
        for msg in rx {
            println!("{msg}");
        }
    });

    let result = run(args.get(1).map(PathBuf::from));
    CLEAN.store(true, Ordering::SeqCst);
    if let Err(e) = result {
        log(format!("\nerror: {e}\n\nPress Enter to exit."));
        thread::sleep(Duration::from_millis(100));
        let _ = std::io::stdin().read_line(&mut String::new());
        std::process::exit(1);
    }
    thread::sleep(Duration::from_millis(100));
    drop(printer);
}

fn list_devices() {
    println!("USB keyboards / mice ControllerX can take:");
    for n in usbtake::list_nodes() {
        println!("  [{}] {}\n      {}", kind(&n), n.name, n.instance_id);
    }
    println!("\nEverything Windows currently sees as a keyboard or mouse:");
    for v in usbtake::visible_inputs() {
        println!("  {v}");
    }
}

/// `--restore [instance-id ...]`: give back everything we may hold, any USB HID
/// interface left without its HID driver, and any device named on the command line.
fn restore(extra: &[String]) {
    let mut results = usbtake::give_back_all();
    let mut todo: Vec<String> = extra.to_vec();
    for (id, name) in usbtake::stray_hid_nodes() {
        println!("Found {name} [{id}] without its HID driver.");
        todo.push(id);
    }
    for id in todo {
        if !results.iter().any(|(done, _)| done.eq_ignore_ascii_case(&id)) {
            let r = usbtake::give_back(&id);
            results.push((id, r));
        }
    }
    if results.is_empty() {
        println!("Nothing to give back - no devices are held by ControllerX.");
    }
    for (id, r) in results {
        match r {
            Ok(usbtake::Back::Done) => println!("Gave back {id}"),
            Ok(usbtake::Back::AfterRestart) => {
                println!("Gave back {id} - another program has it open, so Windows finishes this at the next restart")
            }
            Err(e) => println!("Failed {id}: {e}"),
        }
    }
}

/// `--probe [instance-id part]`: switch each matching USB keyboard/mouse to
/// WinUSB, check it can be opened and read for a few seconds, then give it back.
fn probe(filter: &str) {
    let mut watchdog = match Watchdog::spawn() {
        Ok(w) => w,
        Err(e) => {
            println!("{e}");
            return;
        }
    };
    let in_use = usbtake::in_use_ids();
    let nodes: Vec<usbtake::Node> = usbtake::list_nodes()
        .into_iter()
        .filter(|n| !n.ours && n.instance_id.to_ascii_uppercase().contains(&filter.to_ascii_uppercase()))
        .filter(|n| !in_use.iter().any(|i| i.eq_ignore_ascii_case(&n.instance_id)))
        .collect();
    if nodes.is_empty() {
        println!("No matching device (see `ControllerX --list`).");
    }
    for n in nodes {
        watchdog.beat();
        println!("[{}] {}\n  {}", kind(&n), n.name, n.instance_id);
        let t = Instant::now();
        if let Err(e) = usbtake::take(&n.instance_id) {
            println!("  take failed after {} ms: {e}", t.elapsed().as_millis());
            continue;
        }
        println!("  switched to WinUSB in {} ms", t.elapsed().as_millis());
        let mut path = None;
        while path.is_none() && t.elapsed() < Duration::from_secs(8) {
            path = usbtake::our_interfaces().into_iter().find(|(_, id)| id.eq_ignore_ascii_case(&n.instance_id));
            if path.is_none() {
                safety::sleep_ms(50);
            }
        }
        watchdog.beat();
        match path {
            None => println!("  no WinUSB interface appeared within 8 s"),
            Some((path, _)) => match UsbHid::open(&path) {
                Err(e) => println!("  open failed after {} ms: {e}", t.elapsed().as_millis()),
                Ok(dev) => {
                    println!(
                        "  opened after {} ms: keyboard={} mouse={} report={} bytes",
                        t.elapsed().as_millis(),
                        dev.desc.has_keyboard(),
                        dev.desc.has_mouse(),
                        dev.desc.max_report_len
                    );
                    let (mut dec, mut events) = (Decoder::default(), Vec::new());
                    let (mut reports, mut shown) = (0u32, 0);
                    let mut gaps: Vec<f64> = Vec::new();
                    let mut last: Option<Instant> = None;
                    let end = Instant::now() + Duration::from_secs(4);
                    // Stop after 4 s even if the device sends nothing.
                    let stop = Arc::new(AtomicBool::new(false));
                    {
                        let stop = stop.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(4));
                            stop.store(true, Ordering::SeqCst);
                        });
                    }
                    let r = dev.read_loop(&stop, |report| {
                        let now = Instant::now();
                        if let Some(l) = last {
                            gaps.push(now.duration_since(l).as_secs_f64() * 1000.0);
                        }
                        last = Some(now);
                        reports += 1;
                        dec.decode(&dev.desc, report, &mut events);
                        for e in events.drain(..) {
                            if shown < 6 {
                                println!("    {e:?}");
                                shown += 1;
                            }
                        }
                        now < end
                    });
                    if let Err(e) = r {
                        println!("  read error {e}");
                    }
                    // Report spacing while moving (pauses longer than 50 ms left out).
                    gaps.retain(|&g| g < 50.0);
                    gaps.sort_by(f64::total_cmp);
                    let pct = |p: f64| gaps.get(((gaps.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0.0);
                    println!(
                        "  read {reports} reports; spacing ms: median {:.2}, 90% {:.2}, 99% {:.2}, max {:.2}",
                        pct(0.5),
                        pct(0.9),
                        pct(0.99),
                        gaps.last().copied().unwrap_or(0.0)
                    );
                }
            },
        }
        watchdog.beat();
        match usbtake::give_back(&n.instance_id) {
            Ok(b) => println!("  given back ({b:?}) after {} ms total", t.elapsed().as_millis()),
            Err(e) => println!("  GIVE BACK FAILED: {e}  - run `ControllerX --restore`"),
        }
    }
}

fn kind(n: &usbtake::Node) -> &'static str {
    match (n.keyboard, n.mouse, n.ours) {
        (_, _, true) => "held by ControllerX",
        (true, true, _) => "keyboard + mouse",
        (true, false, _) => "keyboard",
        _ => "mouse",
    }
}

fn run(config_path: Option<PathBuf>) -> Result<(), String> {
    if !safety::is_elevated() {
        return Err("ControllerX must run as administrator (it switches device drivers).".into());
    }
    if !safety::single_instance() {
        return Err("ControllerX is already running.".into());
    }
    unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), 1) };

    let path = match config_path {
        Some(p) => p,
        None => std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("config.toml"),
    };
    let settings = Arc::new(config::load(&path)?);
    log(format!("Config: {}", path.display()));

    // Virtual controller first: if ViGEm is missing, don't touch any drivers.
    let client = vigem_client::Client::connect().map_err(|e| format!("cannot connect to ViGEmBus ({e})\n\n{VIGEM_HELP}"))?;
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (ready_tx, ready_rx) = mpsc::channel();
    let pad_thread = {
        let settings = settings.clone();
        let shared = shared.clone();
        thread::spawn(move || {
            let mut target = vigem_client::Xbox360Wired::new(client, vigem_client::TargetId::XBOX360_WIRED);
            let r = target.plugin().and_then(|_| target.wait_ready());
            let ok = r.is_ok();
            let _ = ready_tx.send(r.map_err(|e| format!("cannot create virtual controller ({e})\n\n{VIGEM_HELP}")));
            if ok {
                pad::run(settings, shared, target);
            }
        })
    };
    ready_rx.recv().map_err(|_| "controller thread died".to_string())??;
    log("Virtual Xbox 360 controller connected.".into());

    // Anything still held from a crash goes back first.
    for (id, r) in usbtake::give_back_all() {
        match r {
            Ok(_) => log(format!("Gave back a device left over from last time: {id}")),
            Err(e) => log(format!("warning: could not give back {id}: {e}")),
        }
    }

    // Safety nets before any driver gets switched.
    let watchdog = Watchdog::spawn()?;
    if let Err(e) = safety::install_boot_task() {
        log(format!("warning: could not add the boot-time restore task ({e})"));
    }

    let (tx, rx) = mpsc::channel();
    hook::start(tx.clone(), settings.toggle);
    let mut app = App {
        settings: settings.clone(),
        shared: shared.clone(),
        tx,
        rx,
        watchdog,
        last_beat: Instant::now(),
        devices: Vec::new(),
        taken: Vec::new(),
        open_failures: HashSet::new(),
        enabled: false,
        switching: false,
        quit: false,
        usb_keys: HashSet::new(),
        native_keys: HashSet::new(),
        windows_held: HashSet::new(),
        toggle_armed: false,
        toggle_ready_at: Instant::now(),
        pending: None,
        verified: false,
        verify_deadline: None,
    };

    app.intro();
    if settings.start_enabled {
        app.turn_on();
    }
    app.main_loop();

    // Always: stop reading, give everything back, clean up.
    if app.enabled {
        app.turn_off("Exiting");
    }
    hook::set_swallow(false, &HashSet::new());
    shared.lock().unwrap().quit = true;
    let _ = pad_thread.join();
    let mut all_back = true;
    for (id, r) in usbtake::give_back_all() {
        if let Err(e) = r {
            log(format!("  {id}: {e}  (run `ControllerX --restore` to retry)"));
            all_back = false;
        }
    }
    // Keep the boot-time restore task if anything is still held.
    if all_back {
        safety::remove_boot_task();
    }
    log("Done.".into());
    Ok(())
}

pub(crate) enum Msg {
    Input(Vec<Event>),
    /// A key from a keyboard Windows owns, seen through the hook.
    NativeKey(u16, bool),
    Lost(String),
}

struct Reader {
    instance_id: String,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

#[derive(Clone, Copy)]
enum Pending {
    Toggle,
    Off(&'static str),
}

struct App {
    settings: Arc<config::Settings>,
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    watchdog: Watchdog,
    last_beat: Instant,
    devices: Vec<Reader>,
    /// Instance IDs of nodes we've switched to WinUSB.
    taken: Vec<String>,
    open_failures: HashSet<String>,
    enabled: bool,
    /// A switch is in progress; the toggle key is ignored.
    switching: bool,
    quit: bool,
    /// Keys held on keyboards we read over WinUSB.
    usb_keys: HashSet<u16>,
    /// Keys held on keyboards Windows owns (seen through the hook).
    native_keys: HashSet<u16>,
    /// While switching ON: keys Windows saw go down and hasn't seen go up yet.
    windows_held: HashSet<u16>,
    /// The toggle key went down; switching happens when it comes back up.
    toggle_armed: bool,
    toggle_ready_at: Instant,
    pending: Option<Pending>,
    /// A key has been read while ON at least once this session.
    verified: bool,
    verify_deadline: Option<Instant>,
}

impl App {
    fn beat(&mut self) {
        if self.last_beat.elapsed() >= Duration::from_millis(500) {
            self.watchdog.beat();
            self.last_beat = Instant::now();
        }
    }

    fn beat_now(&mut self) {
        self.watchdog.beat();
        self.last_beat = Instant::now();
    }

    fn quitting(&self) -> bool {
        self.quit || QUIT.load(Ordering::SeqCst)
    }

    /// USB nodes to take, after the config's `devices` filter, and whether another
    /// program refused to let go of each one before (those are skipped).
    fn nodes(&self) -> Vec<(usbtake::Node, bool)> {
        let filter = &self.settings.devices;
        let in_use = usbtake::in_use_ids();
        usbtake::list_nodes()
            .into_iter()
            .filter(|n| {
                n.ours
                    || filter.is_empty()
                    || filter.iter().any(|f| n.instance_id.to_ascii_uppercase().contains(&f.to_ascii_uppercase()))
            })
            .map(|n| {
                let skip = !n.ours && in_use.iter().any(|i| i.eq_ignore_ascii_case(&n.instance_id));
                (n, skip)
            })
            .collect()
    }

    fn intro(&self) {
        let nodes = self.nodes();
        if nodes.iter().all(|(_, skip)| *skip) {
            log("\nNo USB keyboard or mouse to take (see `ControllerX --list`). While ON, only keyboards \
                 Windows can't hand over are used, through the keyboard hook - there is no mouse aim."
                .into());
        } else {
            log("\nWhile ON, these are taken away from Windows and read by ControllerX:".into());
        }
        for (n, skip) in &nodes {
            if *skip {
                log(format!("  skipped: [{}] {} - another program uses it", kind(n), n.name));
            } else {
                log(format!("  [{}] {}", kind(n), n.name));
            }
        }
        if nodes.iter().any(|(_, skip)| *skip) {
            log(format!("  (to try skipped devices again, delete {})", usbtake::in_use_file().display()));
        }
        log("Other keyboards (laptop, Bluetooth) are blocked with a keyboard hook while ON.\n\
             Other mice and touchpads stay with Windows (`ControllerX --list` shows them)."
            .into());
        let quit_desc: Vec<String> = self.settings.quit.iter().map(|k| Input::Key(*k).to_string()).collect();
        log(format!(
            "\n{} switches ON / OFF. OFF gives the keyboard and mouse back to Windows.\nQuit: {}\n\n[OFF] keyboard & mouse belong to Windows",
            Input::Key(self.settings.toggle),
            if quit_desc.is_empty() { "close this window".into() } else { quit_desc.join("+") }
        ));
    }

    fn main_loop(&mut self) {
        let mut last_desktop_check = Instant::now();
        let mut last_scan = Instant::now();
        let mut bad = 0u32;

        while !self.quitting() {
            if let Ok(msg) = self.rx.recv_timeout(Duration::from_millis(50)) {
                self.on_msg(msg);
            }
            self.beat();

            match self.pending.take() {
                Some(Pending::Toggle) if self.enabled => self.turn_off("Switched OFF"),
                Some(Pending::Toggle) => self.turn_on(),
                Some(Pending::Off(why)) if self.enabled => self.turn_off(why),
                _ => {}
            }
            if !self.enabled {
                bad = 0;
                continue;
            }

            if self.verify_deadline.is_some_and(|d| Instant::now() >= d) {
                self.turn_off("No key was read - switched OFF to be safe");
                continue;
            }

            // Lock screen / UAC / Ctrl+Alt+Del screen: our hook doesn't run there and
            // taken devices can't reach it, so give everything back.
            if last_desktop_check.elapsed() >= Duration::from_millis(250) {
                last_desktop_check = Instant::now();
                bad = if safety::on_default_desktop() { 0 } else { bad + 1 };
                if bad >= 3 {
                    self.turn_off("Secure screen (lock / UAC / Ctrl+Alt+Del) - switched OFF");
                    continue;
                }
            }

            // Pick up replugged devices.
            if last_scan.elapsed() >= Duration::from_secs(1) {
                last_scan = Instant::now();
                if self.devices.len() < self.taken.len() {
                    self.open_new();
                }
            }
        }
    }

    fn turn_on(&mut self) {
        if !safety::on_default_desktop() {
            return;
        }
        self.switching = true;
        log("Switching ON...".into());

        // From here on, keys from keyboards Windows still owns go to us, not to
        // Windows. Keys Windows already saw go down still get their release.
        self.windows_held = self.native_keys.iter().copied().filter(|&u| u != self.settings.toggle).collect();
        hook::set_swallow(true, &self.windows_held);

        // Let Windows see everything released before the devices disappear.
        let deadline = Instant::now() + RELEASE_WAIT;
        let mut told = false;
        while (!self.windows_held.is_empty() || !inject::mouse_buttons_down().is_empty()) && Instant::now() < deadline {
            if !told && deadline - Instant::now() < RELEASE_WAIT - Duration::from_millis(400) {
                log("  (waiting for keys / mouse buttons to be released)".into());
                told = true;
            }
            if let Ok(msg) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.on_msg(msg);
            }
            self.beat();
        }

        // Take the USB devices.
        let nodes = self.nodes();
        let wanted = nodes.iter().filter(|(_, skip)| !skip).count();
        for (n, _) in nodes.iter().filter(|(_, skip)| !skip) {
            self.beat_now();
            if n.ours {
                self.taken.push(n.instance_id.clone());
                continue;
            }
            log(format!("  taking [{}] {}", kind(n), n.name));
            match usbtake::take(&n.instance_id) {
                Ok(()) => self.taken.push(n.instance_id.clone()),
                Err(usbtake::TakeError::InUse) => {
                    log("    another program uses it (RGB / vendor software) - left alone, and skipped from now on".into())
                }
                Err(e) => log(format!("    could not take it: {e}")),
            }
        }
        self.open_taken(Duration::from_secs(4));
        self.beat_now();

        // Anything Windows still has as held would stay stuck: release it.
        for u in std::mem::take(&mut self.windows_held) {
            inject::key_up(u);
        }
        for b in inject::mouse_buttons_down() {
            inject::mouse_up(b);
        }
        hook::set_swallow(true, &HashSet::new());
        // Keys seen through the hook may have been on a keyboard that's gone now;
        // keys still held on the others come back through their key repeat.
        self.native_keys.clear();

        if wanted > 0 && self.taken.is_empty() {
            log("Could not take any USB device - staying OFF.".into());
            hook::set_swallow(false, &HashSet::new());
            self.finish_switch();
            return;
        }

        {
            let mut sh = self.shared.lock().unwrap();
            sh.reset();
            sh.enabled = true;
        }
        self.enabled = true;
        if !self.verified {
            self.verify_deadline = Some(Instant::now() + Duration::from_secs(VERIFY_SECONDS));
        }
        if self.settings.beep {
            beep(1100);
        }
        log(format!(
            "[ON ] controller active - games and apps can't see the keyboard & mouse.   {} = OFF",
            Input::Key(self.settings.toggle)
        ));
        if self.verify_deadline.is_some() {
            log(format!("      Press any key within {VERIFY_SECONDS} s to show it's being read, or it switches back OFF."));
        }
        self.finish_switch();
    }

    fn turn_off(&mut self, why: &str) {
        self.switching = true;
        {
            let mut sh = self.shared.lock().unwrap();
            sh.reset();
            sh.enabled = false;
        }
        self.enabled = false;
        self.verify_deadline = None;
        hook::set_swallow(false, &HashSet::new());
        log(format!("{why} - giving keyboard & mouse back to Windows..."));

        self.stop_readers();
        let mut failed = false;
        for id in std::mem::take(&mut self.taken) {
            self.beat_now();
            match usbtake::give_back(&id) {
                Ok(usbtake::Back::Done) => {}
                Ok(usbtake::Back::AfterRestart) => {
                    log(format!("  {id}: another program has it open - Windows finishes giving it back at the next restart"))
                }
                Err(e) => {
                    log(format!("  {id}: {e}"));
                    failed = true;
                }
            }
        }
        self.beat_now();
        // Let Windows finish setting them up again (skipped when exiting: Windows may
        // only give us a few seconds before closing the window).
        if !self.quitting() {
            usbtake::wait_installs(5000);
        }
        self.usb_keys.clear();
        self.open_failures.clear();

        if self.settings.beep {
            beep(550);
        }
        if failed {
            log("[OFF] some devices could not be given back - run `ControllerX --restore`, or replug them".into());
        } else {
            log("[OFF] keyboard & mouse belong to Windows".into());
        }
        self.finish_switch();
    }

    fn finish_switch(&mut self) {
        self.switching = false;
        self.toggle_armed = false;
        self.pending = None;
        self.toggle_ready_at = Instant::now() + TOGGLE_COOLDOWN;
        self.beat_now();
    }

    /// Wait for the taken nodes' WinUSB interfaces to show up, then open them.
    /// Anything that still can't be read is given straight back - a device must
    /// never sit on WinUSB with nobody reading it.
    fn open_taken(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        loop {
            self.open_new();
            let open: HashSet<&str> = self.devices.iter().map(|d| d.instance_id.as_str()).collect();
            if self.taken.iter().all(|id| open.contains(id.as_str())) || Instant::now() >= deadline {
                break;
            }
            self.beat();
            safety::sleep_ms(100);
        }
        let open: HashSet<String> = self.devices.iter().map(|d| d.instance_id.clone()).collect();
        let (ok, unread): (Vec<String>, Vec<String>) = std::mem::take(&mut self.taken).into_iter().partition(|id| open.contains(id));
        self.taken = ok;
        for id in &unread {
            log(format!("  could not read {id} - giving it back to Windows"));
            self.beat_now();
            let _ = usbtake::give_back(id);
        }
    }

    fn open_new(&mut self) {
        for (path, id) in usbtake::our_interfaces() {
            if self.devices.iter().any(|d| d.instance_id == id) {
                continue;
            }
            match UsbHid::open(&path) {
                Ok(dev) => {
                    self.open_failures.remove(&id);
                    let what = match (dev.desc.has_keyboard(), dev.desc.has_mouse()) {
                        (true, true) => "keyboard + mouse",
                        (true, false) => "keyboard",
                        (false, true) => "mouse",
                        _ => "other",
                    };
                    log(format!("  reading [{what}] {id}"));
                    let stop = Arc::new(AtomicBool::new(false));
                    let thread = spawn_reader(dev, id.clone(), stop.clone(), self.tx.clone(), self.shared.clone());
                    self.devices.push(Reader { instance_id: id, stop, thread });
                }
                Err(e) => {
                    if self.open_failures.insert(id.clone()) {
                        log(format!("  cannot open {id}: {e}"));
                    }
                }
            }
        }
    }

    fn stop_readers(&mut self) {
        for d in &self.devices {
            d.stop.store(true, Ordering::SeqCst);
        }
        for d in self.devices.drain(..) {
            let _ = d.thread.join();
        }
        // Process the release events the readers sent on their way out.
        while let Ok(msg) = self.rx.try_recv() {
            self.on_msg(msg);
        }
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Input(events) => {
                for e in events {
                    self.on_event(e);
                }
            }
            Msg::NativeKey(u, down) => self.on_key(u, down, false),
            Msg::Lost(id) => {
                log(format!("Device disconnected: {id}"));
                if let Some(i) = self.devices.iter().position(|d| d.instance_id == id) {
                    let d = self.devices.remove(i);
                    let _ = d.thread.join();
                }
            }
        }
    }

    fn on_event(&mut self, e: Event) {
        // Media keys are dropped: there's no way to pass them on without simulating
        // input. Mouse events never get here: readers hand them to the controller.
        if let Event::Key(u, down) = e {
            self.on_key(u, down, true);
        }
    }

    /// `usb`: read from a taken keyboard. Otherwise it came through the hook from
    /// a keyboard Windows owns (and Windows got it unless the hook swallowed it).
    fn on_key(&mut self, u: u16, down: bool, usb: bool) {
        let keys = if usb { &mut self.usb_keys } else { &mut self.native_keys };
        // `fresh` = a real press, not a key repeat.
        let fresh = if down {
            keys.insert(u)
        } else {
            keys.remove(&u);
            false
        };
        if !usb && !down {
            self.windows_held.remove(&u);
        }

        if fresh && self.enabled && self.verify_deadline.is_some() {
            self.verified = true;
            self.verify_deadline = None;
            log("      Keyboard confirmed.".into());
        }

        let held = |k: u16| self.usb_keys.contains(&k) || self.native_keys.contains(&k);
        let ctrl = held(usage::LCTRL) || held(usage::RCTRL);
        let alt = held(usage::LALT) || held(usage::RALT);
        if fresh && !self.settings.quit.is_empty() && self.settings.quit.iter().all(|&k| held(k)) {
            log("Quit combo pressed - exiting.".into());
            self.quit = true;
            return;
        }
        // Windows never sees Ctrl+Alt+Del from a taken keyboard; make it hand everything back.
        if fresh && usb && ctrl && alt && (u == usage::DELETE || u == usage::KP_DECIMAL) {
            self.pending = Some(Pending::Off("Ctrl+Alt+Del"));
            return;
        }

        if u == self.settings.toggle {
            // Switch on release: by then the key is up everywhere, so it can't
            // re-trigger when the keyboard changes hands.
            if down {
                if fresh && !self.switching && Instant::now() >= self.toggle_ready_at {
                    self.toggle_armed = true;
                }
            } else if std::mem::take(&mut self.toggle_armed) && !self.switching {
                self.pending = Some(Pending::Toggle);
            }
            return; // never reaches Windows or the controller
        }

        if self.enabled && (fresh || !down) {
            self.shared.lock().unwrap().set_input(Input::Key(u), down);
        }
    }
}

fn spawn_reader(
    dev: UsbHid,
    id: String,
    stop: Arc<AtomicBool>,
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        // Stay on time even while a game keeps every core busy.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
        let mut dec = Decoder::default();
        let mut events = Vec::new();
        // Mouse input goes straight to the controller thread; keys go through
        // the main loop (toggle, quit keys, ...).
        let dispatch = |events: &mut Vec<Event>| -> bool {
            if events.iter().any(Event::is_mouse) {
                let mut sh = shared.lock().unwrap();
                for e in events.iter().filter(|e| e.is_mouse()) {
                    sh.mouse(e);
                }
            }
            events.retain(|e| !e.is_mouse());
            events.is_empty() || tx.send(Msg::Input(std::mem::take(events))).is_ok()
        };
        let result = dev.read_loop(&stop, |report| {
            dec.decode(&dev.desc, report, &mut events);
            dispatch(&mut events)
        });
        // Don't leave anything held.
        dec.release_all(&mut events);
        dispatch(&mut events);
        if result.is_err() {
            let _ = tx.send(Msg::Lost(id));
        }
    })
}
