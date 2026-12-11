//! ControllerX: keyboard + mouse -> virtual Xbox 360 controller.
//!
//! * The toggle key (grave by default) switches emulation ON and OFF the moment
//!   it's pressed.
//! * ON: your USB keyboard and mouse are moved onto Windows' WinUSB driver (same
//!   trick as PadForge's "Use Only in PadForge"), so Windows - and therefore every
//!   game and app - can't see them at all. We read them directly and drive a
//!   virtual Xbox 360 controller (ViGEmBus). Keyboards that can't be moved (laptop
//!   PS/2, Bluetooth) are blocked with a low-level keyboard hook instead.
//! * OFF: the devices go back to Windows' own drivers. Windows gets your real
//!   hardware again - nothing is simulated.
//! * Moving devices takes Windows a few hundred ms each, so it happens in the
//!   background (`switcher`): the controller and the keyboard switch at once.
//! * On exit (or crash, via the watchdog / boot task) the devices go back too.

// The exe is named ControllerX.
#![allow(non_snake_case)]

mod config;
mod hid;
mod hook;
mod keys;
mod pad;
mod safety;
mod switcher;
mod usbtake;
mod winusb;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hid::{Decoder, Event};
use keys::{Input, usage};
use pad::Shared;
use safety::Watchdog;
use switcher::Switcher;
use windows_sys::Win32::Foundation::BOOL;
use windows_sys::Win32::System::Console::{CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Diagnostics::Debug::Beep;
use winusb::UsbHid;

const VIGEM_HELP: &str = "The ViGEmBus driver is required.
  Install ViGEmBus_1.22.0_x64_x86_arm64.exe from https://github.com/nefarius/ViGEmBus/releases";

static LOG: OnceLock<Sender<Option<String>>> = OnceLock::new();
static QUIT: AtomicBool = AtomicBool::new(false);
/// The main loop's inbox, for the console close handler.
static MAIN_TX: OnceLock<Sender<Msg>> = OnceLock::new();
/// Set once the devices are back and everything is cleaned up.
static CLEAN: Mutex<bool> = Mutex::new(false);
static CLEANED: Condvar = Condvar::new();

/// Print without ever blocking the caller (a console in selection mode blocks
/// `println!`, and the input loop must never stall while it owns the keyboard).
pub fn log(msg: String) {
    match LOG.get() {
        Some(tx) => {
            let _ = tx.send(Some(msg));
        }
        None => println!("{msg}"),
    }
}

/// Let the printer thread print everything logged so far, and end it.
fn finish_log(printer: JoinHandle<()>) {
    if let Some(tx) = LOG.get() {
        let _ = tx.send(None);
    }
    let _ = printer.join();
}

fn beep(freq: u32) {
    thread::spawn(move || unsafe {
        Beep(freq, 70);
    });
}

unsafe extern "system" fn on_console_ctrl(kind: u32) -> BOOL {
    QUIT.store(true, Ordering::SeqCst);
    // Wake the main loop, which otherwise sleeps until it has something to do.
    if let Some(tx) = MAIN_TX.get() {
        let _ = tx.send(Msg::Quit);
    }
    if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        // Windows ends the process once this returns: hold it until the devices
        // are back. (Windows itself only waits a few seconds; if that's not
        // enough, the watchdog finishes the job.)
        drop(CLEANED.wait_while(CLEAN.lock().unwrap(), |clean| !*clean));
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

    let (tx, rx) = mpsc::channel::<Option<String>>();
    let _ = LOG.set(tx);
    let printer = thread::spawn(move || {
        while let Ok(Some(msg)) = rx.recv() {
            println!("{msg}");
        }
    });

    let result = run(args.get(1).map(PathBuf::from));
    *CLEAN.lock().unwrap() = true;
    CLEANED.notify_all();
    if let Err(e) = result {
        log(format!("\nerror: {e}"));
        finish_log(printer);
        println!("\nPress Enter to exit.");
        let _ = std::io::stdin().read_line(&mut String::new());
        std::process::exit(1);
    }
    finish_log(printer);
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
    // Gives the device back if this process dies mid-test.
    let _watchdog = match Watchdog::spawn() {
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
    // Windows announces each WinUSB interface of ours that appears.
    let arrivals = Arc::new((Mutex::new(0u64), Condvar::new()));
    let watch = {
        let a = arrivals.clone();
        usbtake::ArrivalWatch::new(move || {
            *a.0.lock().unwrap() += 1;
            a.1.notify_all();
        })
    };
    for n in nodes {
        println!("[{}] {}\n  {}", kind(&n), n.name, n.instance_id);
        let t = Instant::now();
        let original = match usbtake::take(&n.instance_id) {
            Ok(original) => original,
            Err(e) => {
                println!("  take failed after {} ms: {e}", t.elapsed().as_millis());
                continue;
            }
        };
        println!("  switched to WinUSB in {} ms", t.elapsed().as_millis());
        let path = loop {
            let seen = *arrivals.0.lock().unwrap();
            if let Some(path) = usbtake::interface_path(&n.instance_id) {
                break Some(path);
            }
            if watch.is_err() || !usbtake::is_started(&n.instance_id) {
                break None;
            }
            drop(arrivals.1.wait_while(arrivals.0.lock().unwrap(), |count| *count == seen));
        };
        match path {
            None => println!("  it didn't start on WinUSB"),
            Some(path) => match UsbHid::open(&path) {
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
                    // Read for 4 s - that's the sample this test measures.
                    let stop = Arc::new(winusb::Stop::new());
                    {
                        let stop = stop.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(4));
                            stop.set();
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
                        true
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
        let back = Instant::now();
        match usbtake::give_back_to(&n.instance_id, original.as_ref()) {
            Ok(b) => println!("  given back ({b:?}) in {} ms", back.elapsed().as_millis()),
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
    let _ = MAIN_TX.set(tx.clone());
    hook::start(tx.clone(), settings.toggle);
    let switcher = Switcher::start(settings.clone(), tx, shared.clone());
    let mut app = App {
        settings: settings.clone(),
        shared: shared.clone(),
        rx,
        _watchdog: watchdog,
        switcher,
        enabled: false,
        quit: false,
        usb_keys: HashSet::new(),
        native_keys: HashSet::new(),
        windows_held: HashSet::new(),
        toggle_down: false,
        pending: None,
    };

    app.intro();
    if settings.start_enabled {
        app.turn_on();
    }
    app.main_loop();

    // Always: give everything back, clean up.
    if app.enabled {
        app.turn_off("Exiting");
    }
    app.switcher.stop();
    hook::set_swallow(false, &HashSet::new());
    shared.lock().unwrap().set_quit();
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
    /// The switcher took a keyboard away from Windows.
    KeyboardTaken,
    /// Switching ON couldn't take any of the USB devices.
    NothingTaken,
    /// The input desktop changed (lock screen, UAC, Ctrl+Alt+Del screen, or back).
    DesktopSwitched,
    /// Every mouse button Windows had as held is up now.
    MouseButtonsUp,
    /// The console window is closing (or Ctrl+C).
    Quit,
}

#[derive(Clone, Copy)]
enum Pending {
    Toggle,
    Off(&'static str),
}

struct App {
    settings: Arc<config::Settings>,
    shared: Arc<Mutex<Shared>>,
    rx: Receiver<Msg>,
    /// Gives the devices back if this process dies; it just waits for us to exit.
    _watchdog: Watchdog,
    /// Moves the USB devices between Windows and us in the background.
    switcher: Switcher,
    enabled: bool,
    quit: bool,
    /// Keys held on keyboards we read over WinUSB.
    usb_keys: HashSet<u16>,
    /// Keys held on keyboards Windows owns (seen through the hook).
    native_keys: HashSet<u16>,
    /// While ON: keys Windows saw go down (before ON) and hasn't seen go up yet.
    windows_held: HashSet<u16>,
    /// The toggle key is down. It switches once per press, when it goes down.
    toggle_down: bool,
    pending: Option<Pending>,
}

impl App {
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

    /// Sleeps until a message arrives: a key, a device change, a desktop switch.
    fn main_loop(&mut self) {
        while !self.quitting() {
            let Ok(msg) = self.rx.recv() else { break };
            self.on_msg(msg);
            match self.pending.take() {
                Some(Pending::Toggle) if self.enabled => self.turn_off("keyboard & mouse go back to Windows"),
                Some(Pending::Toggle) => self.turn_on(),
                Some(Pending::Off(why)) if self.enabled => self.turn_off(why),
                _ => {}
            }
        }
    }

    /// Instant: the controller is on as soon as this returns, with keys coming
    /// through the hook. The switcher takes the USB devices in the background;
    /// the mouse joins as soon as Windows has handed it over.
    fn turn_on(&mut self) {
        if !safety::on_default_desktop() {
            return;
        }
        // From here on, keys from keyboards Windows still owns go to us, not to
        // Windows. Keys Windows already saw go down still get their release.
        self.windows_held = self.native_keys.iter().copied().filter(|&u| u != self.settings.toggle).collect();
        hook::set_swallow(true, &self.windows_held);
        self.switcher.set_windows_held(!self.windows_held.is_empty());
        // Same for mouse buttons: the mouse waits until Windows has seen them go up.
        if hook::mouse_buttons_down() {
            self.switcher.set_mouse_held(true);
            hook::watch_mouse_buttons();
        }
        self.shared.lock().unwrap().set_enabled(true);
        self.enabled = true;
        self.switcher.set_on(true);
        if self.settings.beep {
            beep(1100);
        }
        log(format!("[ON ] controller active   {} = OFF", Input::Key(self.settings.toggle)));
    }

    /// Instant for the controller and for keyboards Windows owns; the switcher
    /// gives the USB devices back in the background.
    fn turn_off(&mut self, why: &str) {
        self.shared.lock().unwrap().set_enabled(false);
        self.enabled = false;
        hook::set_swallow(false, &HashSet::new());
        self.windows_held.clear();
        self.switcher.set_windows_held(false);
        self.switcher.set_on(false);
        if self.settings.beep {
            beep(550);
        }
        log(format!("[OFF] {why}"));
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Input(events) => {
                for e in events {
                    self.on_event(e);
                }
            }
            Msg::NativeKey(u, down) => self.on_key(u, down, false),
            Msg::KeyboardTaken => {
                // Keys seen through the hook may have been on that keyboard; keys
                // still held on the others come back through their key repeat.
                self.native_keys.clear();
            }
            Msg::NothingTaken => {
                if self.enabled {
                    self.pending = Some(Pending::Off("Could not take any USB device - switched OFF"));
                }
            }
            // Lock screen / UAC / Ctrl+Alt+Del screen: our hook doesn't run there and
            // taken devices can't reach it, so give everything back.
            Msg::DesktopSwitched => {
                if self.enabled && !safety::on_default_desktop() {
                    self.pending = Some(Pending::Off("Secure screen (lock / UAC / Ctrl+Alt+Del) - switched OFF"));
                }
            }
            Msg::MouseButtonsUp => self.switcher.set_mouse_held(false),
            Msg::Quit => self.quit = true,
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
        if !usb && !down && self.windows_held.remove(&u) && self.windows_held.is_empty() {
            self.switcher.set_windows_held(false);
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
            self.pending = Some(Pending::Off("Ctrl+Alt+Del - switched OFF"));
            return;
        }

        if u == self.settings.toggle {
            // Switch the moment it's pressed, once per press (key repeat and the
            // same key showing up on another keyboard don't count). Keyboards
            // never change hands while it's down, so its release always arrives.
            if down && !self.toggle_down {
                self.toggle_down = true;
                self.pending = Some(Pending::Toggle);
                self.switcher.set_toggle_held(true);
            } else if !down && self.toggle_down {
                self.toggle_down = false;
                self.switcher.set_toggle_held(false);
            }
            return; // never reaches Windows or the controller
        }

        if self.enabled && (fresh || !down) {
            self.shared.lock().unwrap().set_input(Input::Key(u), down);
        }
    }
}
