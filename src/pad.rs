//! Turns the captured input state into virtual Xbox 360 controller reports.

use std::collections::{HashMap, VecDeque};
use std::f64::consts::FRAC_1_SQRT_2;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vigem_client::{Client, XButtons, XGamepad, Xbox360Wired};

use crate::config::{Action, Profile, Settings};
use crate::hid::Event;
use crate::keys::{Input, MouseButton, Wheel};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};

/// Wakes the controller thread when `Shared` changes (it sleeps while idle).
static WAKE: Condvar = Condvar::new();

/// State shared between the input threads (writers) and the controller thread (reader).
#[derive(Default)]
pub struct Shared {
    enabled: bool,
    quit: bool,
    /// Something changed since the controller thread last looked.
    dirty: bool,
    /// Held inputs -> press order (used for "last pressed wins" on opposing directions).
    pressed: HashMap<Input, u64>,
    seq: u64,
    /// Raw mouse counts not yet consumed by the controller thread.
    dx: i64,
    dy: i64,
    /// Wheel notches not yet turned into button taps, indexed by `Wheel::index`.
    wheel_taps: [u32; 4],
}

impl Shared {
    fn changed(&mut self) {
        self.dirty = true;
        WAKE.notify_one();
    }

    /// Switch the controller on or off; everything held is let go.
    pub fn set_enabled(&mut self, on: bool) {
        self.pressed.clear();
        self.dx = 0;
        self.dy = 0;
        self.wheel_taps = [0; 4];
        self.enabled = on;
        self.changed();
    }

    pub fn set_quit(&mut self) {
        self.quit = true;
        self.changed();
    }

    pub fn set_input(&mut self, input: Input, down: bool) {
        if down {
            if !self.pressed.contains_key(&input) {
                self.seq += 1;
                self.pressed.insert(input, self.seq);
            }
        } else {
            self.pressed.remove(&input);
        }
        self.changed();
    }

    /// Apply a mouse event from a reader (motion, buttons, wheel).
    pub fn mouse(&mut self, e: &Event) {
        match *e {
            Event::Move(dx, dy) if self.enabled => {
                self.dx += dx as i64;
                self.dy += dy as i64;
                self.changed();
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
            self.changed();
        }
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
    /// When this tap next changes what the controller shows (a held tap is
    /// released, or the next queued one starts after the gap), if it will.
    fn next_change(&self) -> Option<Instant> {
        match (self.down_until, self.idle_at) {
            (Some(t), _) => Some(t),
            (None, Some(t)) if self.pending > 0 => Some(t),
            _ => None,
        }
    }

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

/// Longest gap between two mouse reports that still counts as one movement.
const MAX_GAP: Duration = Duration::from_millis(80);

/// Mouse counts that arrived on one controller tick.
struct Report {
    at: Instant,
    /// Gap since the previous report, if there was one recently: the time these
    /// counts took to gather. They are played back over the same time after `at`.
    gap: Option<Duration>,
    dx: i64,
    dy: i64,
}

/// Mouse velocity from the recent reports.
///
/// A plain moving average breaks down for slow, precise movement: the mouse then
/// sends a report only every 20-80 ms, so the average pulses between a blip and
/// zero. Instead, each report's counts are played back evenly over the gap since
/// the report before it, and that is averaged over `window`. Slow movement gives
/// a steady stick. Fast movement (a report every 1-2 ms) is the same moving
/// average as before, 1-2 ms later. Every count is used exactly once, so the aim
/// ends up where the mouse went.
#[derive(Default)]
struct Velocity {
    reports: VecDeque<Report>,
}

impl Velocity {
    fn push(&mut self, at: Instant, dx: i64, dy: i64) {
        let gap = self.reports.back().map(|r| at.duration_since(r.at)).filter(|g| !g.is_zero() && *g <= MAX_GAP);
        self.reports.push_back(Report { at, gap, dx, dy });
    }

    fn clear(&mut self) {
        self.reports.clear();
    }

    /// Every report has been fully played back: the stick rests until the next one.
    fn idle(&self, now: Instant, window: Duration) -> bool {
        self.reports.iter().all(|r| now.duration_since(r.at) >= window + r.gap.unwrap_or_default())
    }

    /// Counts per ms at `now`.
    fn at(&mut self, now: Instant, window: Duration) -> (f64, f64) {
        let done = |r: &Report| now.duration_since(r.at) >= window + r.gap.unwrap_or_default();
        // Keep the newest: the next report measures its gap from it.
        while self.reports.len() > 1 && done(&self.reports[0]) {
            self.reports.pop_front();
        }
        let w = window.as_secs_f64();
        let (mut sx, mut sy) = (0.0, 0.0);
        for r in &self.reports {
            let age = now.duration_since(r.at).as_secs_f64();
            // Share of the counts played back inside the window (0..w seconds ago).
            let share = match r.gap {
                Some(g) => {
                    let g = g.as_secs_f64();
                    (age.min(w) - (age - g).max(0.0)).max(0.0) / g
                }
                // After a pause the gap is unknown: count it all at once, like a plain average.
                None if age < w => 1.0,
                None => 0.0,
            };
            sx += r.dx as f64 * share;
            sy += r.dy as f64 * share;
        }
        let ms = w * 1000.0;
        (sx / ms, sy / ms)
    }
}

fn axis_i16(v: f64) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// What the controller thread waits for before its next update.
enum Next {
    /// The stick is playing back mouse movement: the next sample, at `update_rate_hz`.
    Sample,
    /// A wheel tap changes at this moment (or an input changes before that).
    At(Instant),
    /// Nothing will change by itself: an input change.
    Input,
}

pub fn run(settings: Arc<Settings>, shared: Arc<Mutex<Shared>>, mut pad: Xbox360Wired<Client>) {
    // Stay on time even while a game keeps every core busy.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    let s = &*settings;
    let period = Duration::from_secs_f64(1.0 / s.update_rate_hz as f64);
    let mut next_sample = Instant::now();
    let mut velocity = Velocity::default();
    let mut taps = [Tap::default(); 4];
    let mut last: Option<XGamepad> = None;
    let mut failing = false;
    let mut wait = Next::At(Instant::now());

    loop {
        match wait {
            Next::Sample => {
                next_sample += period;
                let now = Instant::now();
                if next_sample > now {
                    thread::sleep(next_sample - now);
                } else {
                    next_sample = now; // fell behind: carry on from now, no catching up
                }
            }
            Next::At(t) => {
                let sh = shared.lock().unwrap();
                let timeout = t.saturating_duration_since(Instant::now());
                drop(WAKE.wait_timeout_while(sh, timeout, |sh| !sh.dirty));
                next_sample = Instant::now();
            }
            Next::Input => {
                drop(WAKE.wait_while(shared.lock().unwrap(), |sh| !sh.dirty));
                next_sample = Instant::now();
            }
        }
        let now = Instant::now();

        let (enabled, d, dx, dy, ads) = {
            let mut sh = shared.lock().unwrap();
            if sh.quit {
                break;
            }
            sh.dirty = false;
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
            velocity.clear();
            taps = [Tap::default(); 4];
            XGamepad::default()
        } else {
            let profile = if ads { &s.ads } else { &s.hip };
            if dx != 0 || dy != 0 {
                velocity.push(now, dx, dy);
            }
            let (vx, vy) = velocity.at(now, profile.window);
            let (rx, mut ry) = profile.stick(vx, vy);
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

        // Keep sampling while the stick still plays back mouse movement (or the
        // last update failed); otherwise sleep until a tap changes or an input does.
        let window = s.hip.window.max(s.ads.window);
        wait = if last != Some(report) || (enabled && !velocity.idle(now, window)) {
            Next::Sample
        } else {
            match taps.iter().filter_map(Tap::next_change).min() {
                Some(t) if enabled => Next::At(t),
                _ => Next::Input,
            }
        };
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

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Feed `counts(tick)` at 1 kHz and return the x velocity at every tick.
    fn run_velocity(ticks: u64, counts: impl Fn(u64) -> i64) -> Vec<f64> {
        let (t0, w) = (Instant::now(), ms(15));
        let mut v = Velocity::default();
        (0..ticks)
            .map(|i| {
                let now = t0 + ms(i);
                if counts(i) != 0 {
                    v.push(now, counts(i), 0);
                }
                v.at(now, w).0
            })
            .collect()
    }

    #[test]
    fn fast_movement_is_a_steady_average() {
        // 500 Hz mouse, 4 counts per report, for 60 ms.
        let v = run_velocity(100, |i| if i < 60 && i.is_multiple_of(2) { 4 } else { 0 });
        for (i, &x) in v.iter().enumerate().take(61).skip(17) {
            assert!((x - 2.0).abs() < 1e-9, "tick {i}: {x}");
        }
        assert!(v[75..].iter().all(|&x| x == 0.0), "stops 15 ms after the movement");
    }

    #[test]
    fn slow_movement_holds_steady() {
        // One count every 40 ms: a plain 15 ms average would pulse 15 ms on, 25 ms off.
        let v = run_velocity(300, |i| if i <= 200 && i.is_multiple_of(40) { 1 } else { 0 });
        for (i, &x) in v.iter().enumerate().take(241).skip(55) {
            assert!((x - 1.0 / 40.0).abs() < 1e-9, "tick {i}: {x}");
        }
        assert!(v[255..].iter().all(|&x| x == 0.0));
    }

    #[test]
    fn nudge_after_a_flick_ignores_the_flick() {
        // A fast flick, a 50 ms pause, then a single count.
        let v = run_velocity(150, |i| match i {
            0..20 if i.is_multiple_of(2) => 20,
            68 => 1,
            _ => 0,
        });
        assert_eq!(v[67], 0.0);
        assert!(v[68..83].iter().all(|&x| x <= 1.0 / 50.0 + 1e-9));
        assert!((v[83] - 1.0 / 50.0).abs() < 1e-9);
    }

    #[test]
    fn every_count_is_used_once() {
        let counts = |i: u64| match i {
            0..40 if i.is_multiple_of(2) => 7,
            60..300 if i.is_multiple_of(23) => 1,
            320..330 => -3,
            _ => 0,
        };
        let total: i64 = (0..500).map(counts).sum();
        let played: f64 = run_velocity(500, counts).iter().sum(); // counts/ms x 1 ms ticks
        assert!((played - total as f64).abs() < 1e-6, "{played} vs {total}");
    }
}
