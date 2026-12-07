//! Turns the captured input state into virtual Xbox 360 controller reports.

use std::collections::{HashMap, VecDeque};
use std::f64::consts::FRAC_1_SQRT_2;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vigem_client::{Client, XButtons, XGamepad, Xbox360Wired};

use crate::config::{Action, Profile, Settings};
use crate::hid::Event;
use crate::keys::{Input, MouseButton, Wheel};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};

/// State shared between the input thread (writer) and the controller thread (reader).
#[derive(Default)]
pub struct Shared {
    pub enabled: bool,
    pub quit: bool,
    /// Held inputs -> press order (used for "last pressed wins" on opposing directions).
    pressed: HashMap<Input, u64>,
    seq: u64,
    /// Raw mouse counts not yet consumed by the controller thread.
    pub dx: i64,
    pub dy: i64,
    /// Wheel notches not yet turned into button taps, indexed by `Wheel::index`.
    pub wheel_taps: [u32; 4],
}

impl Shared {
    pub fn set_input(&mut self, input: Input, down: bool) {
        if down {
            if !self.pressed.contains_key(&input) {
                self.seq += 1;
                self.pressed.insert(input, self.seq);
            }
        } else {
            self.pressed.remove(&input);
        }
    }

    /// Apply a mouse event from a reader (motion, buttons, wheel).
    pub fn mouse(&mut self, e: &Event) {
        match *e {
            Event::Move(dx, dy) if self.enabled => {
                self.dx += dx as i64;
                self.dy += dy as i64;
            }
            Event::Button(n, down) if self.enabled || !down => {
                if let Some(b) = MouseButton::from_hid(n) {
                    self.set_input(Input::Mouse(b), down);
                }
            }
            Event::Wheel(d) => self.wheel(d, Wheel::Up, Wheel::Down),
            Event::HWheel(d) => self.wheel(d, Wheel::Right, Wheel::Left),
            _ => {}
        }
    }

    fn wheel(&mut self, detents: i32, pos: Wheel, neg: Wheel) {
        if self.enabled && detents != 0 {
            let w = if detents > 0 { pos } else { neg };
            self.wheel_taps[w.index()] += detents.unsigned_abs();
        }
    }

    pub fn reset(&mut self) {
        self.pressed.clear();
        self.dx = 0;
        self.dy = 0;
        self.wheel_taps = [0; 4];
    }
}

/// Turns wheel notches into press/release taps a game can actually see.
#[derive(Default, Clone, Copy)]
struct Tap {
    pending: u32,
    down_until: Option<Instant>,
    idle_at: Option<Instant>,
}

impl Tap {
    fn tick(&mut self, now: Instant, hold: Duration, gap: Duration) -> bool {
        if let Some(t) = self.down_until {
            if now < t {
                return true;
            }
            self.down_until = None;
            self.idle_at = Some(t + gap);
        }
        if let Some(t) = self.idle_at {
            if now < t {
                return false;
            }
            self.idle_at = None;
        }
        if self.pending > 0 {
            self.pending -= 1;
            self.down_until = Some(now + hold);
            return true;
        }
        false
    }
}

#[derive(Default)]
struct Digital {
    buttons: u16,
    lt: bool,
    rt: bool,
    lx: f64,
    ly: f64,
}

fn digital(s: &Settings, held: impl Iterator<Item = (Input, u64)>) -> Digital {
    let mut d = Digital::default();
    let mut dirs: [Option<u64>; 4] = [None; 4];
    let mut walk = false;
    for (input, seq) in held {
        for a in s.actions.get(&input).map(Vec::as_slice).unwrap_or(&[]) {
            match *a {
                Action::Button(b) => d.buttons |= b,
                Action::LeftTrigger => d.lt = true,
                Action::RightTrigger => d.rt = true,
                Action::Move(dir) => dirs[dir as usize] = dirs[dir as usize].max(Some(seq)),
                Action::Walk => walk = true,
            }
        }
    }
    let axis = |neg: Option<u64>, pos: Option<u64>| match (neg, pos) {
        (Some(n), Some(p)) if s.socd_last => {
            if p > n {
                1.0
            } else {
                -1.0
            }
        }
        (Some(_), Some(_)) => 0.0,
        (Some(_), None) => -1.0,
        (None, Some(_)) => 1.0,
        (None, None) => 0.0,
    };
    let (mut x, mut y) = (axis(dirs[2], dirs[3]), axis(dirs[1], dirs[0]));
    if x != 0.0 && y != 0.0 {
        // Diagonals stay on the unit circle, like a real stick gate.
        x *= FRAC_1_SQRT_2;
        y *= FRAC_1_SQRT_2;
    }
    if walk {
        x *= s.walk_scale;
        y *= s.walk_scale;
    }
    d.lx = x;
    d.ly = y;
    d
}

impl Profile {
    /// Magnitude shaping: saturate -> exponent -> curve points -> anti-deadzone.
    fn shape(&self, m: f64) -> f64 {
        let m = m.min(1.0);
        let mut y = m.powf(self.exponent);
        if let Some(i) = self.points.windows(2).position(|w| y <= w[1].0) {
            let (a, b) = (self.points[i], self.points[i + 1]);
            let t = if b.0 > a.0 { (y - a.0) / (b.0 - a.0) } else { 1.0 };
            y = a.1 + t * (b.1 - a.1);
        }
        (self.deadzone + (1.0 - self.deadzone) * y).min(1.0)
    }

    /// Mouse velocity (counts/ms, screen axes) -> stick (-1..1, y up).
    fn stick(&self, vx: f64, vy: f64) -> (f64, f64) {
        let ax = vx * self.scale_x;
        let ay = vy * self.scale_y;
        let m = (ax * ax + ay * ay).sqrt();
        if m < 1e-9 {
            return (0.0, 0.0);
        }
        let out = self.shape(m);
        (ax / m * out, -ay / m * out)
    }
}

fn axis_i16(v: f64) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

pub fn run(settings: Arc<Settings>, shared: Arc<Mutex<Shared>>, mut pad: Xbox360Wired<Client>) {
    // Stay on time even while a game keeps every core busy.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    let s = &*settings;
    let period = Duration::from_secs_f64(1.0 / s.update_rate_hz as f64);
    let mut next = Instant::now();
    let mut history: VecDeque<(Instant, i64, i64)> = VecDeque::new();
    let mut taps = [Tap::default(); 4];
    let mut last: Option<XGamepad> = None;
    let mut failing = false;

    loop {
        next += period;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else if now - next > Duration::from_millis(100) {
            next = now; // we were stalled; don't try to catch up
        }
        let now = Instant::now();

        let (enabled, d, dx, dy, ads) = {
            let mut sh = shared.lock().unwrap();
            if sh.quit {
                break;
            }
            let (dx, dy) = (std::mem::take(&mut sh.dx), std::mem::take(&mut sh.dy));
            let new_taps = std::mem::take(&mut sh.wheel_taps);
            if !sh.enabled {
                (false, Digital::default(), 0, 0, false)
            } else {
                let mut wheel_held = Vec::new();
                for w in Wheel::ALL {
                    let t = &mut taps[w.index()];
                    t.pending = (t.pending + new_taps[w.index()]).min(s.wheel_max_queued);
                    if t.tick(now, s.wheel_hold, s.wheel_gap) {
                        wheel_held.push((Input::Wheel(w), 0));
                    }
                }
                let held = sh.pressed.iter().map(|(&i, &q)| (i, q)).chain(wheel_held);
                let d = digital(s, held);
                let ads = s.ads_key.is_some_and(|k| sh.pressed.contains_key(&k));
                (true, d, dx, dy, ads)
            }
        };

        let report = if !enabled {
            history.clear();
            taps = [Tap::default(); 4];
            XGamepad::default()
        } else {
            let profile = if ads { &s.ads } else { &s.hip };
            if dx != 0 || dy != 0 {
                history.push_back((now, dx, dy));
            }
            while history.front().is_some_and(|&(t, _, _)| now.duration_since(t) >= profile.window) {
                history.pop_front();
            }
            let (sx, sy) = history.iter().fold((0i64, 0i64), |(ax, ay), &(_, x, y)| (ax + x, ay + y));
            let ms = profile.window.as_secs_f64() * 1000.0;
            let (rx, mut ry) = profile.stick(sx as f64 / ms, sy as f64 / ms);
            if s.invert_y {
                ry = -ry;
            }
            XGamepad {
                buttons: XButtons { raw: d.buttons },
                left_trigger: if d.lt { 255 } else { 0 },
                right_trigger: if d.rt { 255 } else { 0 },
                thumb_lx: axis_i16(d.lx),
                thumb_ly: axis_i16(d.ly),
                thumb_rx: axis_i16(rx),
                thumb_ry: axis_i16(ry),
            }
        };

        if last != Some(report) {
            match pad.update(&report) {
                Ok(()) => {
                    last = Some(report);
                    if failing {
                        crate::log("Virtual controller is updating again.".into());
                        failing = false;
                    }
                }
                Err(e) => {
                    if !failing {
                        crate::log(format!("Virtual controller update failed: {e}"));
                        failing = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear() -> Profile {
        Profile {
            scale_x: 0.1,
            scale_y: 0.1,
            window: Duration::from_millis(15),
            exponent: 1.0,
            points: vec![(0.0, 0.0), (0.25, 0.25), (0.5, 0.5), (1.0, 1.0)],
            deadzone: 0.0,
        }
    }

    #[test]
    fn linear_profile_is_identity_until_saturation() {
        let p = linear();
        let (x, y) = p.stick(5.0, 0.0);
        assert!((x - 0.5).abs() < 1e-9 && y == 0.0);
        let (x, _) = p.stick(50.0, 0.0);
        assert!((x - 1.0).abs() < 1e-9);
    }

    #[test]
    fn mouse_down_is_stick_down() {
        let (_, y) = linear().stick(0.0, 3.0);
        assert!(y < 0.0);
    }

    #[test]
    fn anti_deadzone_lifts_small_moves() {
        let p = Profile { deadzone: 0.1, ..linear() };
        let (x, _) = p.stick(0.01, 0.0);
        assert!(x >= 0.1);
        assert_eq!(p.stick(0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn wheel_tap_holds_then_gaps() {
        let t0 = Instant::now();
        let (hold, gap) = (Duration::from_millis(50), Duration::from_millis(40));
        let mut t = Tap { pending: 2, ..Default::default() };
        assert!(t.tick(t0, hold, gap));
        assert!(t.tick(t0 + Duration::from_millis(49), hold, gap));
        assert!(!t.tick(t0 + Duration::from_millis(60), hold, gap));
        assert!(t.tick(t0 + Duration::from_millis(91), hold, gap));
        assert!(!t.tick(t0 + Duration::from_millis(200), hold, gap));
        assert!(!t.tick(t0 + Duration::from_millis(300), hold, gap));
    }
}
