//! Config file (TOML) and its resolved, ready-to-use form.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use vigem_client::XButtons;

use crate::keys::{self, Input};

pub const DEFAULT_CONFIG: &str = include_str!("../config.default.toml");

/// Stick deflection per (mouse count / ms) per sensitivity point.
/// Sensitivity 100 saturates the stick at about 6.7 counts/ms (~21 cm/s at 800 DPI).
const SENS_SCALE: f64 = 0.0015;

// ---------------------------------------------------------------------------
// Raw file format
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    toggle_key: String,
    #[serde(default)]
    quit_keys: Vec<String>,
    #[serde(default)]
    start_enabled: bool,
    #[serde(default = "yes")]
    beep: bool,
    #[serde(default = "default_rate")]
    update_rate_hz: u32,
    #[serde(default)]
    devices: Vec<String>,
    mouse: MouseFile,
    movement: MovementFile,
    #[serde(default)]
    buttons: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    wheel: WheelFile,
}

fn yes() -> bool {
    true
}
fn default_rate() -> u32 {
    1000
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseFile {
    sensitivity_x: f64,
    sensitivity_y: f64,
    #[serde(default = "default_smoothing")]
    smoothing: f64,
    #[serde(default = "default_curve")]
    curve: f64,
    #[serde(default)]
    curve_points: Vec<[f64; 2]>,
    #[serde(default)]
    deadzone_compensation: f64,
    #[serde(default)]
    invert_y: bool,
    ads: Option<AdsFile>,
}

fn default_smoothing() -> f64 {
    15.0
}
fn default_curve() -> f64 {
    64.0
}

/// Every field is optional; missing ones inherit from `[mouse]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdsFile {
    key: Option<String>,
    sensitivity_x: Option<f64>,
    sensitivity_y: Option<f64>,
    smoothing: Option<f64>,
    curve: Option<f64>,
    curve_points: Option<Vec<[f64; 2]>>,
    deadzone_compensation: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovementFile {
    #[serde(default)]
    up: Vec<String>,
    #[serde(default)]
    down: Vec<String>,
    #[serde(default)]
    left: Vec<String>,
    #[serde(default)]
    right: Vec<String>,
    #[serde(default = "default_socd")]
    socd: String,
    #[serde(default)]
    walk_keys: Vec<String>,
    #[serde(default = "default_walk")]
    walk_scale: f64,
}

fn default_socd() -> String {
    "last".into()
}
fn default_walk() -> f64 {
    50.0
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
struct WheelFile {
    hold_ms: u64,
    gap_ms: u64,
    max_queued: u32,
}

impl Default for WheelFile {
    fn default() -> Self {
        WheelFile { hold_ms: 50, gap_ms: 40, max_queued: 3 }
    }
}

// ---------------------------------------------------------------------------
// Resolved settings
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum Dir {
    Up = 0,
    Down = 1,
    Left = 2,
    Right = 3,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Button(u16),
    LeftTrigger,
    RightTrigger,
    Move(Dir),
    Walk,
}

/// Mouse-to-stick response for one mode (hip fire or ADS).
#[derive(Clone, Debug)]
pub struct Profile {
    pub scale_x: f64,
    pub scale_y: f64,
    pub window: Duration,
    pub exponent: f64,
    /// Piecewise-linear curve in 0..=1 units, always starting at (0,0) and ending at x=1.
    pub points: Vec<(f64, f64)>,
    pub deadzone: f64,
}

pub struct Settings {
    /// HID keyboard usage.
    pub toggle: u16,
    pub quit: Vec<u16>,
    /// Instance-ID filters for devices to take; empty = every USB keyboard and mouse.
    pub devices: Vec<String>,
    pub start_enabled: bool,
    pub beep: bool,
    pub update_rate_hz: u32,
    pub actions: HashMap<Input, Vec<Action>>,
    pub hip: Profile,
    pub ads: Profile,
    pub ads_key: Option<Input>,
    pub invert_y: bool,
    pub socd_last: bool,
    pub walk_scale: f64,
    pub wheel_hold: Duration,
    pub wheel_gap: Duration,
    pub wheel_max_queued: u32,
}

fn parse_input(name: &str, ctx: &str) -> Result<Input, String> {
    keys::parse(name).ok_or_else(|| format!("{ctx}: unknown key name \"{name}\""))
}

fn parse_key(name: &str, ctx: &str) -> Result<u16, String> {
    match parse_input(name, ctx)? {
        Input::Key(k) => Ok(k),
        _ => Err(format!("{ctx}: \"{name}\" must be a keyboard key")),
    }
}

fn button_target(name: &str) -> Option<Action> {
    let b = |raw| Some(Action::Button(raw));
    match name.to_ascii_lowercase().as_str() {
        "a" => b(XButtons::A),
        "b" => b(XButtons::B),
        "x" => b(XButtons::X),
        "y" => b(XButtons::Y),
        "lb" => b(XButtons::LB),
        "rb" => b(XButtons::RB),
        "back" | "view" | "select" => b(XButtons::BACK),
        "start" | "menu" => b(XButtons::START),
        "guide" | "home" => b(XButtons::GUIDE),
        "ls" | "l3" | "lthumb" => b(XButtons::LTHUMB),
        "rs" | "r3" | "rthumb" => b(XButtons::RTHUMB),
        "dpadup" => b(XButtons::UP),
        "dpaddown" => b(XButtons::DOWN),
        "dpadleft" => b(XButtons::LEFT),
        "dpadright" => b(XButtons::RIGHT),
        "lt" => Some(Action::LeftTrigger),
        "rt" => Some(Action::RightTrigger),
        _ => None,
    }
}

fn build_profile(sx: f64, sy: f64, smoothing: f64, curve: f64, points: &[[f64; 2]], dz: f64) -> Profile {
    let mut pts: Vec<(f64, f64)> = points
        .iter()
        .map(|p| ((p[0] / 100.0).clamp(0.0, 1.0), (p[1] / 100.0).clamp(0.0, 1.0)))
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    if pts.first().is_none_or(|p| p.0 > 0.0) {
        pts.insert(0, (0.0, 0.0));
    }
    if pts.last().is_none_or(|p| p.0 < 1.0) {
        pts.push((1.0, 1.0));
    }
    Profile {
        scale_x: sx.max(0.0) * SENS_SCALE,
        scale_y: sy.max(0.0) * SENS_SCALE,
        window: Duration::from_secs_f64(smoothing.clamp(2.0, 500.0) / 1000.0),
        exponent: curve.clamp(1.0, 256.0) / 64.0,
        points: pts,
        deadzone: (dz / 100.0).clamp(0.0, 0.99),
    }
}

pub fn load(path: &Path) -> Result<Settings, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(path, DEFAULT_CONFIG).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            crate::log(format!("Created default config at {}", path.display()));
            DEFAULT_CONFIG.to_string()
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse(text: &str) -> Result<Settings, String> {
    let f: File = toml::from_str(text).map_err(|e| e.to_string())?;

    let mut actions: HashMap<Input, Vec<Action>> = HashMap::new();
    let mut bind = |names: &[String], action: Action, ctx: &str| -> Result<(), String> {
        for n in names {
            actions.entry(parse_input(n, ctx)?).or_default().push(action);
        }
        Ok(())
    };

    for (target, names) in &f.buttons {
        let action = button_target(target).ok_or_else(|| format!("[buttons]: unknown controller button \"{target}\""))?;
        bind(names, action, &format!("[buttons] {target}"))?;
    }
    let m = &f.movement;
    bind(&m.up, Action::Move(Dir::Up), "[movement] up")?;
    bind(&m.down, Action::Move(Dir::Down), "[movement] down")?;
    bind(&m.left, Action::Move(Dir::Left), "[movement] left")?;
    bind(&m.right, Action::Move(Dir::Right), "[movement] right")?;
    bind(&m.walk_keys, Action::Walk, "[movement] walk_keys")?;

    let socd_last = match m.socd.to_ascii_lowercase().as_str() {
        "last" => true,
        "neutral" => false,
        other => return Err(format!("[movement] socd must be \"last\" or \"neutral\", got \"{other}\"")),
    };

    let toggle = parse_key(&f.toggle_key, "toggle_key")?;
    if actions.contains_key(&Input::Key(toggle)) {
        return Err(format!("toggle_key \"{}\" is also bound to a controller input", f.toggle_key));
    }
    let quit = f.quit_keys.iter().map(|n| parse_key(n, "quit_keys")).collect::<Result<Vec<_>, _>>()?;

    let mo = &f.mouse;
    let hip = build_profile(mo.sensitivity_x, mo.sensitivity_y, mo.smoothing, mo.curve, &mo.curve_points, mo.deadzone_compensation);
    let (ads, ads_key) = match &mo.ads {
        None => (hip.clone(), None),
        Some(a) => (
            build_profile(
                a.sensitivity_x.unwrap_or(mo.sensitivity_x),
                a.sensitivity_y.unwrap_or(mo.sensitivity_y),
                a.smoothing.unwrap_or(mo.smoothing),
                a.curve.unwrap_or(mo.curve),
                a.curve_points.as_deref().unwrap_or(&mo.curve_points),
                a.deadzone_compensation.unwrap_or(mo.deadzone_compensation),
            ),
            a.key.as_deref().map(|k| parse_input(k, "[mouse.ads] key")).transpose()?,
        ),
    };

    Ok(Settings {
        toggle,
        quit,
        devices: f.devices.clone(),
        start_enabled: f.start_enabled,
        beep: f.beep,
        update_rate_hz: f.update_rate_hz.clamp(60, 8000),
        actions,
        hip,
        ads,
        ads_key,
        invert_y: mo.invert_y,
        socd_last,
        walk_scale: (m.walk_scale / 100.0).clamp(0.0, 1.0),
        wheel_hold: Duration::from_millis(f.wheel.hold_ms.max(1)),
        wheel_gap: Duration::from_millis(f.wheel.gap_ms),
        wheel_max_queued: f.wheel.max_queued.max(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_resolves() {
        let s = parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(s.toggle, 0x35);
        assert_eq!(s.quit.len(), 3);
        assert!(!s.start_enabled);
        assert_eq!(s.ads_key, Some(Input::Mouse(keys::MouseButton::Right)));
        let space = s.actions.get(&keys::parse("Space").unwrap()).unwrap();
        assert!(matches!(space[..], [Action::Button(XButtons::A)]));
        let rmb = s.actions.get(&keys::parse("MouseRight").unwrap()).unwrap();
        assert!(matches!(rmb[..], [Action::LeftTrigger]));
        assert_eq!(s.hip.exponent, 1.0);
        assert_eq!(s.hip.window, Duration::from_millis(15));
        assert_eq!(s.hip.deadzone, 0.06);
        assert_eq!(s.ads.deadzone, 0.06);
    }

    #[test]
    fn typos_are_reported() {
        let bad = DEFAULT_CONFIG.replace("A = [\"Space\"]", "A = [\"Spcae\"]");
        assert!(parse(&bad).err().unwrap().contains("Spcae"));
        let bad = DEFAULT_CONFIG.replace("smoothing = 15\n# Response", "smoothin = 15\n# Response");
        assert!(parse(&bad).is_err());
    }
}
