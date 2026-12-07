//! Minimal HID report-descriptor parser and input-report decoder for keyboards,
//! mice and consumer (media) keys.
//!
//! With the Windows HID driver out of the way, we get raw input reports straight
//! from the USB interrupt endpoint. Their layout differs per device (8/16-bit
//! deltas, report IDs, NKRO bitmaps, ...) so it's read from the report descriptor.

use std::collections::{HashMap, HashSet};

const PAGE_KEYBOARD: u32 = 0x07;
const PAGE_BUTTON: u32 = 0x09;
const PAGE_CONSUMER: u32 = 0x0C;

const GD_POINTER: u32 = 0x0001_0001;
const GD_MOUSE: u32 = 0x0001_0002;
const GD_KEYBOARD: u32 = 0x0001_0006;
const GD_KEYPAD: u32 = 0x0001_0007;
const GD_X: u32 = 0x0001_0030;
const GD_Y: u32 = 0x0001_0031;
const GD_WHEEL: u32 = 0x0001_0038;
const CONSUMER_CONTROL: u32 = 0x000C_0001;
const AC_PAN: u32 = 0x000C_0238;
const KEY_ERROR_ROLLOVER: u32 = 0x0007_0001;

fn page(u: u32) -> u32 {
    u >> 16
}

/// One input event decoded from a report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// HID keyboard usage, pressed?
    Key(u16, bool),
    /// HID consumer usage, pressed?
    Consumer(u16, bool),
    /// Relative mouse motion in device counts (+y = down).
    Move(i32, i32),
    /// HID button number (1 = left), pressed?
    Button(u16, bool),
    /// Wheel detents (+ = away from user).
    Wheel(i32),
    /// Horizontal wheel detents (+ = right).
    HWheel(i32),
}

impl Event {
    pub fn is_mouse(&self) -> bool {
        matches!(self, Event::Move(..) | Event::Button(..) | Event::Wheel(_) | Event::HWheel(_))
    }
}

#[derive(Clone, Debug)]
struct Var {
    report_id: u8,
    offset: u32,
    size: u32,
    signed: bool,
    usage: u32,
    relative: bool,
    app: u32,
}

#[derive(Clone, Debug)]
struct Arr {
    report_id: u8,
    offset: u32,
    size: u32,
    count: u32,
    logical_min: i32,
    usages: Vec<u32>,
    app: u32,
}

#[derive(Default, Debug)]
pub struct Descriptor {
    vars: Vec<Var>,
    arrs: Vec<Arr>,
    has_ids: bool,
    /// Longest input report in bytes, including the report-ID byte.
    pub max_report_len: usize,
}

#[derive(Clone, Default)]
struct Globals {
    page: u32,
    logical_min: i32,
    size: u32,
    count: u32,
    id: u8,
}

/// A local usage: extended (4-byte) usages carry their own page.
#[derive(Clone, Copy)]
struct LocalUsage {
    value: u32,
    extended: bool,
}

impl LocalUsage {
    fn resolve(self, page: u32) -> u32 {
        if self.extended { self.value } else { (page << 16) | (self.value & 0xFFFF) }
    }
}

const MAX_ARRAY_USAGES: u32 = 4096;

impl Descriptor {
    pub fn parse(d: &[u8]) -> Descriptor {
        let mut out = Descriptor::default();
        let mut g = Globals::default();
        let mut stack: Vec<Globals> = Vec::new();
        let mut usages: Vec<LocalUsage> = Vec::new();
        let mut usage_min: Option<LocalUsage> = None;
        let mut usage_max: Option<LocalUsage> = None;
        let mut offsets: HashMap<u8, u32> = HashMap::new();
        // (collection type, usage) stack; `app` is the innermost application collection.
        let mut collections: Vec<(u32, u32)> = Vec::new();

        let mut i = 0;
        while i < d.len() {
            let prefix = d[i];
            i += 1;
            if prefix == 0xFE {
                // Long item: size byte, tag byte, data.
                let Some(&size) = d.get(i) else { break };
                i += 2 + size as usize;
                continue;
            }
            let size = [0usize, 1, 2, 4][(prefix & 3) as usize];
            if i + size > d.len() {
                break;
            }
            let data = &d[i..i + size];
            i += size;
            let uval = data.iter().rev().fold(0u32, |acc, &b| (acc << 8) | b as u32);
            let sval = match size {
                1 => uval as u8 as i8 as i32,
                2 => uval as u16 as i16 as i32,
                _ => uval as i32,
            };
            let tag = prefix >> 4;

            match (prefix >> 2) & 3 {
                // Main items
                0 => {
                    match tag {
                        0x8 => {
                            // Input
                            let list: Vec<u32> = if !usages.is_empty() {
                                usages.iter().map(|u| u.resolve(g.page)).collect()
                            } else if let (Some(lo), Some(hi)) = (usage_min, usage_max) {
                                let (lo, hi) = (lo.resolve(g.page), hi.resolve(g.page));
                                (lo..=hi.min(lo.saturating_add(MAX_ARRAY_USAGES))).collect()
                            } else {
                                Vec::new()
                            };
                            let app = collections.iter().rev().find(|c| c.0 == 1).map_or(0, |c| c.1);
                            let off = offsets.entry(g.id).or_insert(0);
                            let total = g.size.saturating_mul(g.count);
                            let usable = (1..=32).contains(&g.size);
                            let flags = uval;
                            if flags & 1 == 0 && usable {
                                if flags & 2 != 0 {
                                    for k in 0..g.count {
                                        let usage = list.get(k as usize).or(list.last()).copied().unwrap_or(0);
                                        out.vars.push(Var {
                                            report_id: g.id,
                                            offset: *off + k * g.size,
                                            size: g.size,
                                            signed: g.logical_min < 0,
                                            usage,
                                            relative: flags & 4 != 0,
                                            app,
                                        });
                                    }
                                } else {
                                    out.arrs.push(Arr {
                                        report_id: g.id,
                                        offset: *off,
                                        size: g.size,
                                        count: g.count,
                                        logical_min: g.logical_min,
                                        usages: list,
                                        app,
                                    });
                                }
                            }
                            *off += total;
                            let bytes = (*off as usize).div_ceil(8) + usize::from(out.has_ids);
                            out.max_report_len = out.max_report_len.max(bytes);
                        }
                        0xA => {
                            // Collection
                            let usage = usages.first().map_or(0, |u| u.resolve(g.page));
                            collections.push((uval, usage));
                        }
                        0xC => {
                            collections.pop();
                        }
                        _ => {} // Output / Feature
                    }
                    usages.clear();
                    usage_min = None;
                    usage_max = None;
                }
                // Global items
                1 => match tag {
                    0x0 => g.page = uval,
                    0x1 => g.logical_min = sval,
                    0x7 => g.size = uval,
                    0x8 => {
                        g.id = uval as u8;
                        out.has_ids = true;
                    }
                    0x9 => g.count = uval,
                    0xA => stack.push(g.clone()),
                    0xB => {
                        if let Some(s) = stack.pop() {
                            g = s;
                        }
                    }
                    _ => {}
                },
                // Local items
                2 => {
                    let lu = LocalUsage { value: uval, extended: size == 4 };
                    match tag {
                        0x0 => usages.push(lu),
                        0x1 => usage_min = Some(lu),
                        0x2 => usage_max = Some(lu),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn is_pointer_app(app: u32) -> bool {
        app == GD_MOUSE || app == GD_POINTER
    }

    pub fn has_mouse(&self) -> bool {
        self.vars.iter().any(|v| Self::is_pointer_app(v.app) && (v.usage == GD_X || v.usage == GD_Y) && v.relative)
    }

    pub fn has_keyboard(&self) -> bool {
        self.vars.iter().any(|v| page(v.usage) == PAGE_KEYBOARD)
            || self.arrs.iter().any(|a| a.usages.iter().any(|&u| page(u) == PAGE_KEYBOARD))
    }
}

fn bits(data: &[u8], offset: u32, size: u32) -> Option<u32> {
    let end = offset + size;
    if end as usize > data.len() * 8 {
        return None;
    }
    let mut v = 0u64;
    let first = (offset / 8) as usize;
    let last = ((end - 1) / 8) as usize;
    for (n, &b) in data[first..=last].iter().enumerate() {
        v |= (b as u64) << (8 * n);
    }
    v >>= offset % 8;
    let mask = if size == 32 { u32::MAX as u64 } else { (1u64 << size) - 1 };
    Some((v & mask) as u32)
}

fn sign_extend(v: u32, size: u32) -> i32 {
    if size >= 32 {
        v as i32
    } else {
        let shift = 32 - size;
        ((v << shift) as i32) >> shift
    }
}

/// Per-device decoder state (what's currently held, per report ID).
#[derive(Default)]
pub struct Decoder {
    keys: HashMap<u8, HashSet<u32>>,
    buttons: HashMap<u8, u32>,
}

impl Decoder {
    /// Release events for everything currently held (device lost or being closed).
    pub fn release_all(&mut self, out: &mut Vec<Event>) {
        for (_, keys) in self.keys.drain() {
            out.extend(keys.into_iter().map(|u| key_event(u, false)));
        }
        for (_, b) in self.buttons.drain() {
            out.extend((0..32).filter(|n| b & (1 << n) != 0).map(|n| Event::Button(n as u16 + 1, false)));
        }
    }

    pub fn decode(&mut self, desc: &Descriptor, report: &[u8], out: &mut Vec<Event>) {
        let (id, data) = if desc.has_ids {
            match report.split_first() {
                Some((&id, rest)) => (id, rest),
                None => return,
            }
        } else {
            (0, report)
        };

        let (mut dx, mut dy, mut wheel, mut pan) = (0i32, 0i32, 0i32, 0i32);
        let mut buttons = 0u32;
        let mut has_buttons = false;
        let mut held: HashSet<u32> = HashSet::new();
        let mut has_keys = false;
        let mut rollover = false;

        for v in desc.vars.iter().filter(|v| v.report_id == id) {
            let Some(raw) = bits(data, v.offset, v.size) else { continue };
            let val = if v.signed { sign_extend(raw, v.size) } else { raw as i32 };
            let p = page(v.usage);
            if Descriptor::is_pointer_app(v.app) {
                match v.usage {
                    GD_X if v.relative => dx += val,
                    GD_Y if v.relative => dy += val,
                    GD_WHEEL => wheel += val,
                    AC_PAN => pan += val,
                    _ if p == PAGE_BUTTON => {
                        has_buttons = true;
                        let n = v.usage & 0xFFFF;
                        if (1..=32).contains(&n) && val != 0 {
                            buttons |= 1 << (n - 1);
                        }
                    }
                    _ => {}
                }
            } else if p == PAGE_KEYBOARD || (p == PAGE_CONSUMER && v.app == CONSUMER_CONTROL) {
                has_keys = true;
                if val != 0 && v.usage & 0xFFFF != 0 {
                    held.insert(v.usage);
                }
            } else if v.usage == AC_PAN {
                pan += val;
            }
        }

        for a in desc.arrs.iter().filter(|a| a.report_id == id) {
            let relevant = a.app == GD_KEYBOARD
                || a.app == GD_KEYPAD
                || a.app == CONSUMER_CONTROL
                || a.usages.first().is_some_and(|&u| page(u) == PAGE_KEYBOARD);
            if !relevant {
                continue;
            }
            has_keys = true;
            for k in 0..a.count {
                let Some(raw) = bits(data, a.offset + k * a.size, a.size) else { continue };
                let idx = if a.logical_min < 0 { sign_extend(raw, a.size) } else { raw as i32 } - a.logical_min;
                let Some(&usage) = usize::try_from(idx).ok().and_then(|i| a.usages.get(i)) else { continue };
                if usage == KEY_ERROR_ROLLOVER {
                    rollover = true;
                } else if usage & 0xFFFF != 0 && matches!(page(usage), PAGE_KEYBOARD | PAGE_CONSUMER) {
                    held.insert(usage);
                }
            }
        }

        if dx != 0 || dy != 0 {
            out.push(Event::Move(dx, dy));
        }
        if has_buttons {
            let prev = self.buttons.insert(id, buttons).unwrap_or(0);
            let changed = prev ^ buttons;
            for n in 0..32 {
                if changed & (1 << n) != 0 {
                    out.push(Event::Button(n as u16 + 1, buttons & (1 << n) != 0));
                }
            }
        }
        if wheel != 0 {
            out.push(Event::Wheel(wheel));
        }
        if pan != 0 {
            out.push(Event::HWheel(pan));
        }
        if has_keys && !rollover {
            let prev = self.keys.entry(id).or_default();
            for &u in prev.difference(&held) {
                out.push(key_event(u, false));
            }
            for &u in held.difference(prev) {
                out.push(key_event(u, true));
            }
            *prev = held;
        }
    }
}

fn key_event(u: u32, down: bool) -> Event {
    if page(u) == PAGE_CONSUMER {
        Event::Consumer(u as u16, down)
    } else {
        Event::Key(u as u16, down)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    // Standard boot-style 5-button mouse with 8-bit X/Y and wheel (no report IDs).
    const MOUSE: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15,
        0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01, 0x05, 0x01,
        0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, 0xC0,
        0xC0,
    ];

    // Gaming-mouse style: report ID 1, 16 buttons, 16-bit X/Y, 8-bit wheel, AC Pan.
    const MOUSE16: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29,
        0x10, 0x15, 0x00, 0x25, 0x01, 0x95, 0x10, 0x75, 0x01, 0x81, 0x02, 0x05, 0x01, 0x16, 0x01, 0x80, 0x26,
        0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x09, 0x30, 0x09, 0x31, 0x81, 0x06, 0x15, 0x81, 0x25, 0x7F, 0x75,
        0x08, 0x95, 0x01, 0x09, 0x38, 0x81, 0x06, 0x05, 0x0C, 0x0A, 0x38, 0x02, 0x95, 0x01, 0x81, 0x06, 0xC0,
        0xC0,
    ];

    // Boot keyboard: modifiers bitmap, reserved byte, 6-key array; LED output.
    const KEYBOARD: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75,
        0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01, 0x05, 0x08,
        0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15,
        0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0,
    ];

    // NKRO keyboard: report ID 2 with a bitmap of usages 0x00..0x77, plus consumer array on ID 3.
    const NKRO: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x02, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x19, 0x00, 0x29, 0x77, 0x95, 0x78, 0x81, 0x02, 0xC0, 0x05,
        0x0C, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x03, 0x15, 0x00, 0x26, 0xFF, 0x03, 0x19, 0x00, 0x2A, 0xFF, 0x03,
        0x75, 0x10, 0x95, 0x01, 0x81, 0x00, 0xC0,
    ];

    fn run(desc: &Descriptor, dec: &mut Decoder, report: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        dec.decode(desc, report, &mut out);
        out
    }

    #[test]
    fn boot_mouse() {
        let d = Descriptor::parse(MOUSE);
        assert!(d.has_mouse() && !d.has_keyboard());
        assert_eq!(d.max_report_len, 4);
        let mut dec = Decoder::default();
        let ev = run(&d, &mut dec, &[0b0000_0011, 5, 0xFB, 1]);
        assert_eq!(ev, vec![Event::Move(5, -5), Event::Button(1, true), Event::Button(2, true), Event::Wheel(1)]);
        let ev = run(&d, &mut dec, &[0b0000_0010, 0, 0, 0xFF]);
        assert_eq!(ev, vec![Event::Button(1, false), Event::Wheel(-1)]);
    }

    #[test]
    fn sixteen_bit_mouse_with_report_id() {
        let d = Descriptor::parse(MOUSE16);
        assert!(d.has_mouse());
        assert_eq!(d.max_report_len, 1 + 2 + 4 + 1 + 1);
        let mut dec = Decoder::default();
        // id=1, buttons=0x0010 (button 5), x=+300, y=-2, wheel 0, pan +1
        let ev = run(&d, &mut dec, &[1, 0x10, 0x00, 0x2C, 0x01, 0xFE, 0xFF, 0x00, 0x01]);
        assert_eq!(ev, vec![Event::Move(300, -2), Event::Button(5, true), Event::HWheel(1)]);
        // Other report IDs are ignored.
        assert!(run(&d, &mut dec, &[7, 1, 2, 3]).is_empty());
    }

    #[test]
    fn boot_keyboard() {
        let d = Descriptor::parse(KEYBOARD);
        assert!(d.has_keyboard() && !d.has_mouse());
        let mut dec = Decoder::default();
        // Left shift + 'w'
        let ev = run(&d, &mut dec, &[0x02, 0, 0x1A, 0, 0, 0, 0, 0]);
        assert!(ev.contains(&Event::Key(0xE1, true)) && ev.contains(&Event::Key(0x1A, true)));
        assert_eq!(ev.len(), 2);
        // Rollover error leaves state untouched.
        assert!(run(&d, &mut dec, &[0x02, 0, 1, 1, 1, 1, 1, 1]).is_empty());
        let ev = run(&d, &mut dec, &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(ev.contains(&Event::Key(0xE1, false)) && ev.contains(&Event::Key(0x1A, false)));
    }

    #[test]
    fn nkro_and_consumer() {
        let d = Descriptor::parse(NKRO);
        assert!(d.has_keyboard());
        let mut dec = Decoder::default();
        // id 2: modifiers 0, bitmap with usage 0x04 ('a') and 0x2C (space).
        let mut r = vec![2u8, 0];
        r.extend([0u8; 15]);
        r[2] |= 1 << 4; // usage 4 -> byte 0 of bitmap, bit 4
        r[2 + 0x2C / 8] |= 1 << (0x2C % 8);
        let ev = run(&d, &mut dec, &r);
        assert_eq!(ev.len(), 2);
        assert!(ev.contains(&Event::Key(0x04, true)) && ev.contains(&Event::Key(0x2C, true)));
        // id 3: volume up (0xE9), then release.
        assert_eq!(run(&d, &mut dec, &[3, 0xE9, 0x00]), vec![Event::Consumer(0xE9, true)]);
        assert_eq!(run(&d, &mut dec, &[3, 0, 0]), vec![Event::Consumer(0xE9, false)]);
    }
}
