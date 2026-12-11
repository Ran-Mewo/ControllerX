//! Moves the USB keyboards and mice between Windows and ControllerX on a thread
//! of its own, so the toggle key never waits for Windows to switch drivers.
//!
//! Switching ON turns the controller on at once (keys already come through the
//! keyboard hook), and the mouse joins as soon as Windows has moved it to
//! WinUSB, about half a second later. Switching OFF hands the keyboard back at
//! once and the mouse a moment later.
//!
//! The thread compares what's wanted (ON or OFF) with where each device is and
//! moves one device at a time, mice first. Toggling again half-way just changes
//! what it works towards. Between moves it sleeps until something changes: the
//! wanted state, a key or button being let go, a device being unplugged, or a
//! taken device's interface appearing (Windows tells us). Nothing is polled.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};

use crate::config::Settings;
use crate::hid::{Decoder, Event};
use crate::pad::Shared;
use crate::usbtake::{self, ArrivalWatch, Back, Driver, Node, TakeError};
use crate::winusb::{Stop, UsbHid};
use crate::{Msg, log};

#[derive(Default)]
struct Wanted {
    on: bool,
    quit: bool,
    toggle_held: bool,
    windows_held: bool,
    mouse_held: bool,
    /// Bumped on every change, so the thread never sleeps through one.
    version: u64,
}

type Wake = Arc<(Mutex<Wanted>, Condvar)>;

fn bump(wake: &Wake, f: impl FnOnce(&mut Wanted)) {
    let (lock, cv) = &**wake;
    let mut w = lock.lock().unwrap();
    f(&mut w);
    w.version += 1;
    cv.notify_all();
}

pub struct Switcher {
    wanted: Wake,
    thread: Option<JoinHandle<()>>,
}

impl Switcher {
    pub fn start(settings: Arc<Settings>, tx: Sender<Msg>, shared: Arc<Mutex<Shared>>) -> Switcher {
        let wanted: Wake = Arc::new((Mutex::new(Wanted::default()), Condvar::new()));
        // Wake up when a taken device's interface appears.
        let arrivals = {
            let wanted = wanted.clone();
            ArrivalWatch::new(move || bump(&wanted, |_| {}))
        };
        if let Err(e) = &arrivals {
            log(format!("warning: {e} - an unplugged device won't be picked up again until you switch OFF and ON"));
        }
        let worker = Worker {
            wanted: wanted.clone(),
            settings,
            tx,
            shared,
            held: Vec::new(),
            wanted_count: 0,
            _arrivals: arrivals.ok(),
        };
        let thread = thread::spawn(move || worker.run());
        Switcher { wanted, thread: Some(thread) }
    }

    pub fn set_on(&self, on: bool) {
        bump(&self.wanted, |w| w.on = on);
    }

    /// The toggle key is down. Keyboards never change hands while it is: the
    /// other side would see it pressed again and switch straight back.
    pub fn set_toggle_held(&self, held: bool) {
        bump(&self.wanted, |w| w.toggle_held = held);
    }

    /// Windows has keys as held that it saw go down before switching ON. A
    /// keyboard is only taken once they're up, or Windows would never see them
    /// go up (stuck keys). Meanwhile its keys work through the hook.
    pub fn set_windows_held(&self, held: bool) {
        bump(&self.wanted, |w| w.windows_held = held);
    }

    /// Same for mouse buttons Windows has as held: the mouse waits for them.
    pub fn set_mouse_held(&self, held: bool) {
        bump(&self.wanted, |w| w.mouse_held = held);
    }

    /// Give every device back to Windows, then stop.
    pub fn stop(&mut self) {
        bump(&self.wanted, |w| {
            w.on = false;
            w.quit = true;
        });
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Reader {
    stop: Arc<Stop>,
    /// Set when the thread ends by itself (the device went away).
    ended: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Reader {
    fn stop(self) {
        self.stop.set();
        let _ = self.thread.join();
    }
}

/// A device on WinUSB.
struct Device {
    node: Node,
    /// The driver it had, to put exactly that one back.
    original: Option<Driver>,
    /// None while unplugged (or not showing up yet).
    reader: Option<Reader>,
}

struct Worker {
    wanted: Wake,
    settings: Arc<Settings>,
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
    held: Vec<Device>,
    /// How many devices this ON wanted to take.
    wanted_count: usize,
    _arrivals: Option<ArrivalWatch>,
}

impl Worker {
    fn run(mut self) {
        let mut todo: Option<Vec<Node>> = None;
        loop {
            let (on, quit, toggle_held, windows_held, mouse_held, seen) = {
                let w = self.wanted.0.lock().unwrap();
                (w.on, w.quit, w.toggle_held, w.windows_held, w.mouse_held, w.version)
            };

            if on {
                // Unplugged / replugged devices.
                self.check_readers();
                let todo = todo.get_or_insert_with(|| self.nodes_to_take());
                // Next device whose keys and buttons Windows has seen go up (mice
                // first, as the list is ordered).
                let ready = |n: &Node| !(n.keyboard && (toggle_held || windows_held)) && !(n.mouse && mouse_held);
                if let Some(i) = todo.iter().position(ready) {
                    let node = todo.remove(i);
                    self.take(node);
                    if todo.is_empty() && self.wanted_count > 0 && self.held.is_empty() {
                        let _ = self.tx.send(Msg::NothingTaken);
                    }
                    continue;
                }
            } else {
                todo = None;
                // Mice first; a keyboard only once the toggle key is up.
                if let Some(i) = self.held.iter().position(|d| quit || !toggle_held || !d.node.keyboard) {
                    let d = self.held.remove(i);
                    self.give_back(d);
                    continue;
                }
                if quit {
                    break;
                }
            }

            // Sleep until something changes.
            let (lock, cv) = &*self.wanted;
            drop(cv.wait_while(lock.lock().unwrap(), |w| w.version == seen));
        }
    }

    /// USB nodes to take, after the config's `devices` filter: mice first, so
    /// aiming works as soon as possible (keys already work through the hook).
    /// Devices another program refused to let go of before are skipped.
    fn nodes_to_take(&mut self) -> Vec<Node> {
        let filter = &self.settings.devices;
        let in_use = usbtake::in_use_ids();
        let mut nodes: Vec<Node> = usbtake::list_nodes()
            .into_iter()
            .filter(|n| !self.held.iter().any(|d| d.node.instance_id.eq_ignore_ascii_case(&n.instance_id)))
            .filter(|n| {
                n.ours
                    || filter.is_empty()
                    || filter.iter().any(|f| n.instance_id.to_ascii_uppercase().contains(&f.to_ascii_uppercase()))
            })
            .filter(|n| n.ours || !in_use.iter().any(|i| i.eq_ignore_ascii_case(&n.instance_id)))
            .collect();
        mice_first(&mut nodes);
        self.wanted_count = nodes.len();
        nodes
    }

    fn take(&mut self, node: Node) {
        let t = Instant::now();
        let name = label(&node);
        // A node already on WinUSB (left over from a crash) only needs opening.
        let taken = if node.ours { Ok(None) } else { usbtake::take(&node.instance_id) };
        let original = match taken {
            Ok(original) => original,
            Err(e) => {
                return match e {
                    TakeError::InUse => log(format!(
                        "      {name}: another program uses it (RGB / vendor software) - left alone, and skipped from now on"
                    )),
                    e => log(format!("      {name}: could not take it: {e}")),
                };
            }
        };
        let failure = match self.open(&node) {
            Opened::Reading(reader) => {
                log(format!("      {name} taken ({} ms)", t.elapsed().as_millis()));
                return self.keep(Device { node, original, reader: Some(reader) });
            }
            // Running on WinUSB, but its interface isn't there yet: Windows tells
            // us when it is.
            Opened::NotYet if usbtake::is_started(&node.instance_id) => {
                return self.keep(Device { node, original, reader: None });
            }
            Opened::NotYet => "it didn't start on WinUSB".to_string(),
            Opened::Failed(e) => e,
        };
        // A device must never sit on WinUSB with nobody reading it.
        log(format!("      {name}: can't read it ({failure}) - gave it back to Windows"));
        let _ = usbtake::give_back_to(&node.instance_id, original.as_ref());
    }

    fn keep(&mut self, d: Device) {
        if d.node.keyboard {
            let _ = self.tx.send(Msg::KeyboardTaken);
        }
        self.held.push(d);
    }

    fn give_back(&mut self, mut d: Device) {
        let name = label(&d.node);
        if let Some(r) = d.reader.take() {
            r.stop();
        }
        let t = Instant::now();
        let r = usbtake::give_back_to(&d.node.instance_id, d.original.as_ref());
        match r {
            Ok(Back::Done) => log(format!("      {name} back with Windows ({} ms)", t.elapsed().as_millis())),
            Ok(Back::AfterRestart) => {
                log(format!("      {name}: another program has it open - Windows finishes giving it back at the next restart"))
            }
            Err(e) => log(format!("      {name}: {e} - run `ControllerX --restore`, or replug it")),
        }
    }

    /// Notice unplugged devices, and pick them up again once their interface is
    /// back (a replugged device comes back on WinUSB, the driver it has now).
    fn check_readers(&mut self) {
        for i in 0..self.held.len() {
            let d = &mut self.held[i];
            if d.reader.as_ref().is_some_and(|r| r.ended.load(Ordering::SeqCst)) {
                if let Some(r) = d.reader.take() {
                    r.stop();
                }
                log(format!("Device disconnected: {}", label(&d.node)));
            }
            if self.held[i].reader.is_none()
                && let Opened::Reading(reader) = self.open(&self.held[i].node)
            {
                log(format!("      {} reading", label(&self.held[i].node)));
                self.held[i].reader = Some(reader);
            }
        }
    }

    /// Open a taken node's WinUSB interface and start reading it.
    fn open(&self, node: &Node) -> Opened {
        let Some(path) = usbtake::interface_path(&node.instance_id) else { return Opened::NotYet };
        let dev = match UsbHid::open(&path) {
            Ok(dev) => dev,
            Err(e) => return Opened::Failed(e),
        };
        // Only take what we can decode, or its keys / movement would just be lost.
        if (node.keyboard && !dev.desc.has_keyboard()) || (node.mouse && !dev.desc.has_mouse()) {
            return Opened::Failed("its reports aren't a keyboard / mouse ControllerX understands".into());
        }
        Opened::Reading(spawn_reader(dev, self.tx.clone(), self.shared.clone(), self.wanted.clone()))
    }
}

enum Opened {
    Reading(Reader),
    /// Its WinUSB interface isn't there (yet).
    NotYet,
    Failed(String),
}

/// Mice before keyboards: aiming should work as soon as possible, while keys
/// already work through the hook in the meantime.
fn mice_first(nodes: &mut [Node]) {
    nodes.sort_by_key(|n| (n.keyboard, !n.mouse));
}

fn label(n: &Node) -> String {
    let kind = match (n.keyboard, n.mouse) {
        (true, true) => "keyboard + mouse",
        (true, false) => "keyboard",
        (false, true) => "mouse",
        _ => "device",
    };
    format!("[{kind}] {}", n.name)
}

fn spawn_reader(dev: UsbHid, tx: Sender<Msg>, shared: Arc<Mutex<Shared>>, wake: Wake) -> Reader {
    let stop = Arc::new(Stop::new());
    let ended = Arc::new(AtomicBool::new(false));
    let thread = {
        let (stop, ended) = (stop.clone(), ended.clone());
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
            // Ends on `stop`, or when the device goes away.
            let result = dev.read_loop(&stop, |report| {
                dec.decode(&dev.desc, report, &mut events);
                dispatch(&mut events)
            });
            // Don't leave anything held.
            dec.release_all(&mut events);
            dispatch(&mut events);
            if result.is_err() {
                // The device went away: let the switcher know.
                ended.store(true, Ordering::SeqCst);
                bump(&wake, |_| {});
            }
        })
    };
    Reader { stop, ended, thread }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, keyboard: bool, mouse: bool) -> Node {
        Node { instance_id: name.into(), name: name.into(), keyboard, mouse, ours: false }
    }

    #[test]
    fn mice_are_taken_first() {
        let mut nodes =
            vec![node("kb", true, false), node("combo", true, true), node("mouse", false, true), node("kb2", true, false)];
        mice_first(&mut nodes);
        let order: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(order, ["mouse", "combo", "kb", "kb2"]);
    }
}
