//! Taking USB keyboards/mice away from Windows and giving them back.
//!
//! Same technique PadForge uses for its inbox route: the device's USB node is
//! switched from Windows' HID driver to Windows' own WinUSB driver (winusb.inf,
//! "WinUsb Device"). Nothing is installed or signed - every file is Microsoft's.
//! While on WinUSB, Windows has no keyboard/mouse for that device at all, so no
//! game or application can see it (no Raw Input, no hooks, no HID, nothing).
//!
//! Giving back installs the driver the device had before (its HID driver) again,
//! in place - or Windows' best driver for it, if that isn't known.
//!
//! Every device is written to a journal in %ProgramData%\ControllerX before
//! it's touched, and only removed from it once it's back, so the watchdog, the
//! boot task and `--restore` can always find it.

use std::fs;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Registry::{
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_MULTI_SZ, RegCloseKey, RegDeleteValueW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::core::GUID;

/// Device interface GUID we register for taken devices. It doubles as the marker
/// that tells us (and the watchdog / boot task) which devices are ours.
pub const IFACE_GUID: GUID = GUID::from_u128(0x6b1f3e4a_9c2d_4e5f_8a71_2d4c6e8f0b13);
const IFACE_GUID_STR: &str = "{6B1F3E4A-9C2D-4E5F-8A71-2D4C6E8F0B13}";

const GUID_DEVCLASS_KEYBOARD: GUID = GUID::from_u128(0x4d36e96b_e325_11ce_bfc1_08002be10318);
const GUID_DEVCLASS_MOUSE: GUID = GUID::from_u128(0x4d36e96f_e325_11ce_bfc1_08002be10318);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn last_error() -> String {
    std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32).to_string()
}

/// RAII wrapper for a SetupAPI device-info set.
struct DevSet(HDEVINFO);

impl Drop for DevSet {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

impl DevSet {
    fn new(set: HDEVINFO) -> Option<DevSet> {
        if set == -1 { None } else { Some(DevSet(set)) }
    }

    /// Every devnode created by the USB enumerator.
    fn usb(present_only: bool) -> Option<DevSet> {
        let flags = DIGCF_ALLCLASSES | if present_only { DIGCF_PRESENT } else { 0 };
        let usb = wide("USB");
        DevSet::new(unsafe { SetupDiGetClassDevsW(null(), usb.as_ptr(), null_mut(), flags) })
    }

    /// A set holding exactly one devnode, opened by instance ID.
    fn open(instance_id: &str) -> Result<(DevSet, SP_DEVINFO_DATA), String> {
        let set = DevSet::new(unsafe { SetupDiCreateDeviceInfoList(null(), null_mut()) }).ok_or_else(last_error)?;
        let mut dev = devinfo();
        let id = wide(instance_id);
        if unsafe { SetupDiOpenDeviceInfoW(set.0, id.as_ptr(), null_mut(), 0, &mut dev) } == 0 {
            return Err(format!("cannot open {instance_id}: {}", last_error()));
        }
        Ok((set, dev))
    }

    fn iter(&self) -> impl Iterator<Item = SP_DEVINFO_DATA> + '_ {
        (0..).map_while(move |i| {
            let mut dev = devinfo();
            (unsafe { SetupDiEnumDeviceInfo(self.0, i, &mut dev) } != 0).then_some(dev)
        })
    }

    fn instance_id(&self, dev: &SP_DEVINFO_DATA) -> String {
        let mut buf = [0u16; 512];
        unsafe { SetupDiGetDeviceInstanceIdW(self.0, dev, buf.as_mut_ptr(), buf.len() as u32, null_mut()) };
        from_wide(&buf)
    }

    /// A registry property as UTF-16, or None if it isn't set.
    fn raw_prop(&self, dev: &SP_DEVINFO_DATA, prop: u32) -> Option<Vec<u16>> {
        let mut buf = vec![0u16; 2048];
        let mut len = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                dev,
                prop,
                null_mut(),
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut len,
            )
        };
        (ok != 0).then(|| {
            buf.truncate((len as usize / 2).min(buf.len()));
            buf
        })
    }

    fn string_prop(&self, dev: &SP_DEVINFO_DATA, prop: u32) -> Option<String> {
        self.raw_prop(dev, prop).map(|b| from_wide(&b)).filter(|s| !s.is_empty())
    }

    fn multi_prop(&self, dev: &SP_DEVINFO_DATA, prop: u32) -> Vec<String> {
        self.raw_prop(dev, prop)
            .map(|b| b.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect())
            .unwrap_or_default()
    }

    fn name(&self, dev: &SP_DEVINFO_DATA) -> String {
        self.string_prop(dev, SPDRP_FRIENDLYNAME)
            .or_else(|| self.string_prop(dev, SPDRP_DEVICEDESC))
            .unwrap_or_else(|| "(unnamed)".into())
    }

    /// Does this devnode carry our DeviceInterfaceGUIDs marker?
    fn is_ours(&self, dev: &SP_DEVINFO_DATA) -> bool {
        let key = unsafe { SetupDiOpenDevRegKey(self.0, dev, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_QUERY_VALUE) };
        if key == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let name = wide("DeviceInterfaceGUIDs");
        let ok = unsafe { RegQueryValueExW(key, name.as_ptr(), null(), null_mut(), buf.as_mut_ptr().cast(), &mut len) };
        unsafe { RegCloseKey(key) };
        if ok != 0 {
            return false;
        }
        buf[..(len as usize / 2).min(buf.len())]
            .split(|&c| c == 0)
            .any(|s| String::from_utf16_lossy(s).eq_ignore_ascii_case(IFACE_GUID_STR))
    }
}

fn devinfo() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..unsafe { zeroed() } }
}

/// Setup classes ("Mouse", "Keyboard", "HIDClass", ...) of a devnode's children.
fn child_classes(devinst: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut child = 0u32;
    if unsafe { CM_Get_Child(&mut child, devinst, 0) } != CR_SUCCESS {
        return out;
    }
    loop {
        let mut buf = [0u16; 128];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe {
            CM_Get_DevNode_Registry_PropertyW(child, CM_DRP_CLASS, null_mut(), buf.as_mut_ptr().cast(), &mut len, 0)
        };
        if r == CR_SUCCESS {
            out.push(from_wide(&buf));
        }
        let mut next = 0u32;
        if unsafe { CM_Get_Sibling(&mut next, child, 0) } != CR_SUCCESS {
            break;
        }
        child = next;
    }
    out
}

#[derive(Clone, Debug)]
pub struct Node {
    pub instance_id: String,
    pub name: String,
    pub keyboard: bool,
    pub mouse: bool,
    /// Already on WinUSB and ours (e.g. left over from a crash).
    pub ours: bool,
}

/// USB nodes that are keyboards/mice on the Windows HID driver, plus nodes we already hold.
pub fn list_nodes() -> Vec<Node> {
    let Some(set) = DevSet::usb(true) else { return Vec::new() };
    let journal = journal_ids();
    let mut out = Vec::new();
    for dev in set.iter() {
        let id = set.instance_id(&dev);
        let service = set.string_prop(&dev, SPDRP_SERVICE).unwrap_or_default();
        let ours = service.eq_ignore_ascii_case("WinUSB")
            && (set.is_ours(&dev) || journal.iter().any(|j| j.eq_ignore_ascii_case(&id)));
        let (mut keyboard, mut mouse) = (false, false);
        if service.eq_ignore_ascii_case("HidUsb") {
            for class in child_classes(dev.DevInst) {
                keyboard |= class.eq_ignore_ascii_case("Keyboard");
                mouse |= class.eq_ignore_ascii_case("Mouse");
            }
        }
        if ours || keyboard || mouse {
            out.push(Node { instance_id: id, name: set.name(&dev), keyboard, mouse, ours });
        }
    }
    out
}

/// Keyboards/mice Windows can still see (Bluetooth, PS/2, laptop, virtual, untaken...).
pub fn visible_inputs() -> Vec<String> {
    let mut out = Vec::new();
    for (class, label) in [(GUID_DEVCLASS_KEYBOARD, "keyboard"), (GUID_DEVCLASS_MOUSE, "mouse")] {
        let Some(set) = DevSet::new(unsafe { SetupDiGetClassDevsW(&class, null(), null_mut(), DIGCF_PRESENT) }) else {
            continue;
        };
        for dev in set.iter() {
            out.push(format!("{label}: {}  [{}]", set.name(&dev), set.instance_id(&dev)));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// State kept on disk (%ProgramData%\ControllerX), so a crash at any moment
// can't leave a device behind that nothing knows about.
// ---------------------------------------------------------------------------

fn state_dir() -> PathBuf {
    PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into())).join("ControllerX")
}

fn read_ids(file: &str) -> Vec<String> {
    fs::read_to_string(state_dir().join(file))
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

fn write_ids(file: &str, ids: &[String]) -> std::io::Result<()> {
    let path = state_dir().join(file);
    if ids.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    fs::create_dir_all(state_dir())?;
    fs::write(path, ids.join("\r\n") + "\r\n")
}

const JOURNAL: &str = "held.txt";
const IN_USE: &str = "in-use.txt";

/// Devices we may have switched and not given back yet.
fn journal_ids() -> Vec<String> {
    read_ids(JOURNAL)
}

fn journal_add(id: &str) -> std::io::Result<()> {
    let mut ids = journal_ids();
    if !ids.iter().any(|i| i.eq_ignore_ascii_case(id)) {
        ids.push(id.to_string());
        write_ids(JOURNAL, &ids)?;
    }
    Ok(())
}

fn journal_remove(id: &str) {
    let mut ids = journal_ids();
    let n = ids.len();
    ids.retain(|i| !i.eq_ignore_ascii_case(id));
    if ids.len() != n {
        let _ = write_ids(JOURNAL, &ids);
    }
}

/// Devices another program refused to let go of (RGB / vendor software).
/// They're skipped from then on; delete the file to try them again.
pub fn in_use_ids() -> Vec<String> {
    read_ids(IN_USE)
}

pub fn in_use_file() -> PathBuf {
    state_dir().join(IN_USE)
}

fn remember_in_use(id: &str) {
    let mut ids = in_use_ids();
    if !ids.iter().any(|i| i.eq_ignore_ascii_case(id)) {
        ids.push(id.to_string());
        let _ = write_ids(IN_USE, &ids);
    }
}

// ---------------------------------------------------------------------------
// Taking
// ---------------------------------------------------------------------------

pub enum TakeError {
    /// Another program has the device open and wouldn't let Windows stop it.
    InUse,
    Failed(String),
}

impl std::fmt::Display for TakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TakeError::InUse => f.write_str("another program is using it (often RGB or vendor software)"),
            TakeError::Failed(e) => f.write_str(e),
        }
    }
}

/// Move a USB node onto Windows' WinUSB driver. Needs admin.
///
/// Returns the driver it had, so giving it back can put exactly that one back.
pub fn take(instance_id: &str) -> Result<Option<Driver>, TakeError> {
    journal_add(instance_id)
        .map_err(|e| TakeError::Failed(format!("cannot write {}: {e}", state_dir().join(JOURNAL).display())))?;
    let original = current_driver(instance_id);
    let r = take_inner(instance_id);
    if r.is_err() {
        // Never leave a half-switched device behind.
        let _ = give_back_to(instance_id, original.as_ref());
    }
    if matches!(r, Err(TakeError::InUse)) {
        remember_in_use(instance_id);
    }
    r.map(|()| original)
}

fn take_inner(instance_id: &str) -> Result<(), TakeError> {
    use TakeError::Failed;
    // 1. Install winusb.inf's "WinUsb Device" entry, selected explicitly. It's
    //    only offered to nodes in WinUSB's setup class, so the node is moved to
    //    that class first; that just updates the registry, and the device keeps
    //    running on its HID driver until the install switches it over in one go.
    //    If a program holds the device open, Windows refuses to stop it and only
    //    schedules the change for the next restart: undo that and leave it alone.
    match set_class(instance_id, USBDEVICE_CLASS).map_err(Failed).and_then(|()| install_winusb(instance_id)) {
        Ok(()) => {}
        Err(TakeError::InUse) => return Err(TakeError::InUse),
        // The slower way: the null driver first (one more device restart), which
        // also makes the node accept winusb.inf.
        Err(_) => {
            null_driver(instance_id)?;
            install_winusb(instance_id)?;
        }
    }

    // 2. Tell WinUSB which device interface to create (it doubles as our marker).
    //    Windows resets the device's configuration while it installs a driver, so
    //    this must come after the install, followed by a restart so WinUSB reads it.
    write_marker(instance_id).map_err(Failed)?;
    restart_device(instance_id).map_err(Failed)
}

/// Setup class of WinUSB devices (winusb.inf), as the registry stores it.
const USBDEVICE_CLASS: &str = "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}";

fn set_class(instance_id: &str, class: &str) -> Result<(), String> {
    let (set, mut dev) = DevSet::open(instance_id)?;
    let v = wide(class);
    if unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, &mut dev, SPDRP_CLASSGUID, v.as_ptr().cast(), (v.len() * 2) as u32) }
        == 0
    {
        return Err(format!("cannot change the device's setup class: {}", last_error()));
    }
    Ok(())
}

fn null_driver(instance_id: &str) -> Result<(), TakeError> {
    let (set, dev) = DevSet::open(instance_id).map_err(TakeError::Failed)?;
    let mut reboot = 0;
    if unsafe { DiInstallDevice(null_mut(), set.0, &dev, null(), DIIDFLAG_INSTALLNULLDRIVER, &mut reboot) } == 0 {
        return Err(TakeError::Failed(format!("cannot detach the HID driver: {}", last_error())));
    }
    if reboot != 0 {
        return Err(TakeError::InUse);
    }
    Ok(())
}

fn write_marker(instance_id: &str) -> Result<(), String> {
    let (set, dev) = DevSet::open(instance_id)?;
    let key = unsafe { SetupDiCreateDevRegKeyW(set.0, &dev, DICS_FLAG_GLOBAL, 0, DIREG_DEV, null(), null()) };
    if key == INVALID_HANDLE_VALUE {
        return Err(format!("cannot open device key: {}", last_error()));
    }
    let value: Vec<u16> = IFACE_GUID_STR.encode_utf16().chain([0, 0]).collect();
    let name = wide("DeviceInterfaceGUIDs");
    let r = unsafe {
        RegSetValueExW(key, name.as_ptr(), 0, REG_MULTI_SZ, value.as_ptr().cast(), (value.len() * 2) as u32)
    };
    unsafe { RegCloseKey(key) };
    if r != 0 {
        return Err(format!("cannot write DeviceInterfaceGUIDs (error {r})"));
    }
    Ok(())
}

/// Stop and start the device again (what Device Manager's disable + enable does).
fn restart_device(instance_id: &str) -> Result<(), String> {
    let (set, dev) = DevSet::open(instance_id)?;
    unsafe {
        let params = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: DICS_PROPCHANGE,
            Scope: DICS_FLAG_CONFIGSPECIFIC,
            HwProfile: 0,
        };
        if SetupDiSetClassInstallParamsW(set.0, &dev, &params.ClassInstallHeader, size_of::<SP_PROPCHANGE_PARAMS>() as u32)
            == 0
            || SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, &dev) == 0
        {
            return Err(format!("cannot restart the device: {}", last_error()));
        }
        let mut p: SP_DEVINSTALL_PARAMS_W = zeroed();
        p.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        if SetupDiGetDeviceInstallParamsW(set.0, &dev, &mut p) != 0 && p.Flags & (DI_NEEDREBOOT | DI_NEEDRESTART) != 0 {
            return Err("Windows wants a restart to switch this device".into());
        }
    }
    Ok(())
}

fn install_winusb(instance_id: &str) -> Result<(), TakeError> {
    use TakeError::Failed;
    let (set, mut dev) = DevSet::open(instance_id).map_err(Failed)?;
    unsafe {
        if SetupDiSetSelectedDevice(set.0, &dev) == 0 {
            return Err(Failed(format!("SetupDiSetSelectedDevice: {}", last_error())));
        }
        let mut params: SP_DEVINSTALL_PARAMS_W = zeroed();
        params.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        if SetupDiGetDeviceInstallParamsW(set.0, &dev, &mut params) == 0 {
            return Err(Failed(format!("SetupDiGetDeviceInstallParams: {}", last_error())));
        }
        params.Flags |= DI_ENUMSINGLEINF;
        params.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let inf: Vec<u16> = format!("{windir}\\INF\\winusb.inf").encode_utf16().collect();
        if inf.len() >= params.DriverPath.len() {
            return Err(Failed("Windows path too long".into()));
        }
        params.DriverPath[..inf.len()].copy_from_slice(&inf);
        if SetupDiSetDeviceInstallParamsW(set.0, &dev, &params) == 0 {
            return Err(Failed(format!("SetupDiSetDeviceInstallParams: {}", last_error())));
        }
        if SetupDiBuildDriverInfoList(set.0, &mut dev, SPDIT_CLASSDRIVER) == 0 {
            return Err(Failed(format!("cannot read winusb.inf: {}", last_error())));
        }
        let result = (|| {
            let mut drv: SP_DRVINFO_DATA_V2_W = zeroed();
            drv.cbSize = size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
            let mut found = false;
            for i in 0.. {
                if SetupDiEnumDriverInfoW(set.0, &dev, SPDIT_CLASSDRIVER, i, &mut drv) == 0 {
                    break;
                }
                if driver_hardware_id(&set, &dev, &drv).eq_ignore_ascii_case("USB\\MS_COMP_WINUSB") {
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(Failed("winusb.inf has no \"WinUsb Device\" entry".to_string()));
            }
            if SetupDiSetSelectedDriverW(set.0, &mut dev, &mut drv) == 0 {
                return Err(Failed(format!("SetupDiSetSelectedDriver: {}", last_error())));
            }
            let mut reboot = 0;
            if DiInstallDevice(null_mut(), set.0, &dev, &drv, DIIDFLAG_NOFINISHINSTALLUI, &mut reboot) == 0 {
                return Err(Failed(format!("installing WinUSB failed: {}", last_error())));
            }
            if reboot != 0 {
                return Err(TakeError::InUse);
            }
            Ok(())
        })();
        SetupDiDestroyDriverInfoList(set.0, &dev, SPDIT_CLASSDRIVER);
        result
    }
}

fn driver_hardware_id(set: &DevSet, dev: &SP_DEVINFO_DATA, drv: &SP_DRVINFO_DATA_V2_W) -> String {
    driver_detail(set, dev, drv).map(|(_, hw)| hw).unwrap_or_default()
}

/// (install section, hardware ID) of a driver in a driver list.
fn driver_detail(set: &DevSet, dev: &SP_DEVINFO_DATA, drv: &SP_DRVINFO_DATA_V2_W) -> Option<(String, String)> {
    let mut need = 0u32;
    unsafe { SetupDiGetDriverInfoDetailW(set.0, dev, drv, null_mut(), 0, &mut need) };
    if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || need == 0 {
        return None;
    }
    let header = size_of::<SP_DRVINFO_DETAIL_DATA_W>();
    let mut buf = vec![0u64; (need as usize).max(header).div_ceil(8)];
    let detail = buf.as_mut_ptr() as *mut SP_DRVINFO_DETAIL_DATA_W;
    unsafe {
        (*detail).cbSize = header as u32;
        if SetupDiGetDriverInfoDetailW(set.0, dev, drv, detail, (buf.len() * 8) as u32, null_mut()) == 0 {
            return None;
        }
        let off = std::mem::offset_of!(SP_DRVINFO_DETAIL_DATA_W, HardwareID);
        let p = (detail as *const u8).add(off) as *const u16;
        let max = (buf.len() * 8 - off) / 2;
        Some((from_wide(&(*detail).SectionName), from_wide(std::slice::from_raw_parts(p, max))))
    }
}

// ---------------------------------------------------------------------------
// Giving back
// ---------------------------------------------------------------------------

/// A node's driver, as Windows recorded it when it installed it.
#[derive(Clone, Debug)]
pub struct Driver {
    /// INF file name in %SystemRoot%\INF, e.g. "input.inf".
    inf: String,
    /// Install section actually used, e.g. "HID_Inst.NT".
    section: String,
}

/// The driver a node is on now.
fn current_driver(instance_id: &str) -> Option<Driver> {
    let (set, dev) = DevSet::open(instance_id).ok()?;
    let key = unsafe { SetupDiOpenDevRegKey(set.0, &dev, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_QUERY_VALUE) };
    if key == INVALID_HANDLE_VALUE {
        return None;
    }
    let read = |name: &str| -> Option<String> {
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        let n = wide(name);
        let r = unsafe { RegQueryValueExW(key, n.as_ptr(), null(), null_mut(), buf.as_mut_ptr().cast(), &mut len) };
        (r == 0).then(|| from_wide(&buf[..(len as usize / 2).min(buf.len())])).filter(|s| !s.is_empty())
    };
    let driver = read("InfPath").zip(read("InfSection")).map(|(inf, section)| Driver { inf, section });
    unsafe { RegCloseKey(key) };
    driver
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Back {
    Done,
    /// Windows' driver is set up again but only starts after a restart, because
    /// another program holds the device open. It keeps working until then.
    AfterRestart,
}

fn service_of(set: &DevSet, dev: &SP_DEVINFO_DATA) -> Option<String> {
    set.string_prop(dev, SPDRP_SERVICE)
}

fn is_winusb(service: &Option<String>) -> bool {
    service.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("WinUSB"))
}

/// Give one node back to Windows' own driver.
pub fn give_back(instance_id: &str) -> Result<Back, String> {
    give_back_to(instance_id, None)
}

/// Give one node back to Windows' own driver: `original` (the driver it had
/// before it was taken) if known, otherwise Windows' best driver for it.
///
/// The driver is installed in place. That never deletes the device and never
/// forces it away from a program that has it open. Only a node still stuck on
/// WinUSB - which nothing but us can hold - falls back to uninstall + re-detect.
pub fn give_back_to(instance_id: &str, original: Option<&Driver>) -> Result<Back, String> {
    let (service, class) = match DevSet::open(instance_id) {
        Ok((set, dev)) => (service_of(&set, &dev), set.string_prop(&dev, SPDRP_CLASSGUID)),
        // The device doesn't exist any more: nothing to give back.
        Err(_) if !device_exists(instance_id) => {
            journal_remove(instance_id);
            return Ok(Back::Done);
        }
        Err(e) => return Err(e),
    };
    // A node taking was interrupted on can still be in WinUSB's setup class.
    let usb_class = class.is_some_and(|c| c.eq_ignore_ascii_case(USBDEVICE_CLASS));
    let r = if service.is_some() && !is_winusb(&service) && !usb_class {
        Ok(Back::Done) // already on a normal driver
    } else {
        let off_winusb = |b: Back| {
            let (set, dev) = DevSet::open(instance_id)?;
            if is_winusb(&service_of(&set, &dev)) { Err("it is still on WinUSB".to_string()) } else { Ok(b) }
        };
        let installed = original
            .ok_or_else(String::new)
            .and_then(|d| install_driver(instance_id, d))
            .and_then(off_winusb)
            .or_else(|_| install_best(instance_id).and_then(off_winusb));
        match installed {
            Err(_) if is_winusb(&service) => uninstall_and_redetect(instance_id).map(|()| Back::Done),
            other => other,
        }
    };
    if r.is_ok() {
        clear_marker(instance_id);
        journal_remove(instance_id);
    }
    r
}

/// Install exactly `driver` on the node: only its INF is read, so there's no
/// search through every driver on the system (that alone takes Windows ~0.6 s).
fn install_driver(instance_id: &str, driver: &Driver) -> Result<Back, String> {
    let (set, mut dev) = DevSet::open(instance_id)?;
    unsafe {
        let mut params: SP_DEVINSTALL_PARAMS_W = zeroed();
        params.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        if SetupDiGetDeviceInstallParamsW(set.0, &dev, &mut params) == 0 {
            return Err(format!("SetupDiGetDeviceInstallParams: {}", last_error()));
        }
        params.Flags |= DI_ENUMSINGLEINF;
        params.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let inf: Vec<u16> = format!("{windir}\\INF\\{}", driver.inf).encode_utf16().collect();
        if inf.len() >= params.DriverPath.len() {
            return Err("INF path too long".into());
        }
        params.DriverPath[..inf.len()].copy_from_slice(&inf);
        if SetupDiSetDeviceInstallParamsW(set.0, &dev, &params) == 0 {
            return Err(format!("SetupDiSetDeviceInstallParams: {}", last_error()));
        }
        if SetupDiBuildDriverInfoList(set.0, &mut dev, SPDIT_COMPATDRIVER) == 0 {
            return Err(format!("cannot read {}: {}", driver.inf, last_error()));
        }
        let result = (|| {
            for i in 0.. {
                let mut drv: SP_DRVINFO_DATA_V2_W = zeroed();
                drv.cbSize = size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
                if SetupDiEnumDriverInfoW(set.0, &dev, SPDIT_COMPATDRIVER, i, &mut drv) == 0 {
                    break;
                }
                let Some((section, _)) = driver_detail(&set, &dev, &drv) else { continue };
                if !section_matches(&driver.section, &section) {
                    continue;
                }
                if SetupDiSetSelectedDriverW(set.0, &mut dev, &mut drv) == 0 {
                    return Err(format!("SetupDiSetSelectedDriver: {}", last_error()));
                }
                let mut reboot = 0;
                if DiInstallDevice(null_mut(), set.0, &dev, &drv, DIIDFLAG_NOFINISHINSTALLUI, &mut reboot) == 0 {
                    return Err(format!("reinstalling Windows' driver failed: {}", last_error()));
                }
                return Ok(if reboot != 0 { Back::AfterRestart } else { Back::Done });
            }
            Err(format!("{} [{}] doesn't fit the device any more", driver.inf, driver.section))
        })();
        SetupDiDestroyDriverInfoList(set.0, &dev, SPDIT_COMPATDRIVER);
        result
    }
}

/// Does the install section Windows recorded ("HID_Inst.NT", with the platform
/// decoration it picked) belong to the INF entry `entry` ("HID_Inst")?
fn section_matches(recorded: &str, entry: &str) -> bool {
    let (r, e) = (recorded.to_ascii_lowercase(), entry.to_ascii_lowercase());
    !e.is_empty() && (r == e || r.strip_prefix(&e).is_some_and(|rest| rest.starts_with('.')))
}

fn device_exists(instance_id: &str) -> bool {
    let mut devinst = 0u32;
    let id = wide(instance_id);
    unsafe { CM_Locate_DevNodeW(&mut devinst, id.as_ptr(), CM_LOCATE_DEVNODE_PHANTOM) == CR_SUCCESS }
}

/// Install Windows' best-matching driver from the driver store.
fn install_best(instance_id: &str) -> Result<Back, String> {
    let (set, dev) = DevSet::open(instance_id)?;
    let mut reboot = 0;
    if unsafe { DiInstallDevice(null_mut(), set.0, &dev, null(), DIIDFLAG_NOFINISHINSTALLUI, &mut reboot) } == 0 {
        return Err(format!("reinstalling Windows' driver failed: {}", last_error()));
    }
    Ok(if reboot != 0 { Back::AfterRestart } else { Back::Done })
}

/// Last resort: uninstall the node and have its parent (USB hub / composite
/// device) re-detect it, so Windows installs its own driver from scratch.
fn uninstall_and_redetect(instance_id: &str) -> Result<(), String> {
    let (set, dev) = DevSet::open(instance_id)?;
    let mut parent = 0u32;
    let has_parent = unsafe { CM_Get_Parent(&mut parent, dev.DevInst, 0) } == CR_SUCCESS;
    let mut reboot = 0;
    if unsafe { DiUninstallDevice(null_mut(), set.0, &dev, 0, &mut reboot) } == 0 {
        return Err(format!("cannot uninstall {instance_id}: {}", last_error()));
    }
    drop(set);
    if !has_parent || unsafe { CM_Reenumerate_DevNode(parent, CM_REENUMERATE_SYNCHRONOUS) } != CR_SUCCESS {
        rescan();
    }
    Ok(())
}

fn clear_marker(instance_id: &str) {
    let Ok((set, dev)) = DevSet::open(instance_id) else { return };
    unsafe {
        let key = SetupDiOpenDevRegKey(set.0, &dev, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_SET_VALUE);
        if key != INVALID_HANDLE_VALUE {
            let name = wide("DeviceInterfaceGUIDs");
            RegDeleteValueW(key, name.as_ptr());
            RegCloseKey(key);
        }
    }
}

/// Wait until Windows has finished setting devices up (its install queue is empty).
pub fn wait_installs() {
    unsafe { CMP_WaitNoPendingInstallEvents(windows_sys::Win32::System::Threading::INFINITE) };
}

/// Every node we may hold: in the journal, or carrying our marker (present or not).
fn held_ids() -> Vec<String> {
    let mut ids = journal_ids();
    if let Some(set) = DevSet::usb(false) {
        for d in set.iter() {
            let id = set.instance_id(&d);
            if set.is_ours(&d) && !ids.iter().any(|i| i.eq_ignore_ascii_case(&id)) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Give back every node we may hold.
pub fn give_back_all() -> Vec<(String, Result<Back, String>)> {
    held_ids()
        .into_iter()
        .map(|id| {
            let r = give_back(&id);
            (id, r)
        })
        .collect()
}

/// Present USB HID interfaces without their HID driver - on WinUSB, or with no
/// driver at all - whether or not we left a record of them. For `--restore`.
pub fn stray_hid_nodes() -> Vec<(String, String)> {
    let Some(set) = DevSet::usb(true) else { return Vec::new() };
    set.iter()
        .filter(|d| {
            let service = service_of(&set, d);
            (service.is_none() || is_winusb(&service))
                && set
                    .multi_prop(d, SPDRP_COMPATIBLEIDS)
                    .iter()
                    .any(|c| c.to_ascii_uppercase().starts_with("USB\\CLASS_03"))
        })
        .map(|d| (set.instance_id(&d), set.name(&d)))
        .collect()
}

/// "Scan for hardware changes".
pub fn rescan() {
    let mut root = 0u32;
    unsafe {
        if CM_Locate_DevNodeW(&mut root, null(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS {
            CM_Reenumerate_DevNode(root, CM_REENUMERATE_SYNCHRONOUS);
        }
    }
}

/// The WinUSB interface path of a taken node, if it's there right now.
pub fn interface_path(instance_id: &str) -> Option<String> {
    our_interfaces().into_iter().find(|(_, id)| id.eq_ignore_ascii_case(instance_id)).map(|(path, _)| path)
}

/// Is the node running (on whatever driver it has)?
pub fn is_started(instance_id: &str) -> bool {
    let mut devinst = 0u32;
    let id = wide(instance_id);
    let (mut status, mut problem) = (0u32, 0u32);
    unsafe {
        CM_Locate_DevNodeW(&mut devinst, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS
            && CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) == CR_SUCCESS
            && status & DN_STARTED != 0
    }
}

type ArrivalFn = Box<dyn Fn() + Send + Sync>;

/// Calls a function whenever one of our WinUSB interfaces appears - a device
/// was just taken, or a taken device was plugged back in. Windows sends the
/// notification; nothing is polled. Stops when dropped.
pub struct ArrivalWatch {
    handle: HCMNOTIFICATION,
    callback: *mut ArrivalFn,
}

// The callback is Send + Sync; the handle is only used to unregister.
unsafe impl Send for ArrivalWatch {}

impl ArrivalWatch {
    pub fn new(on_arrival: impl Fn() + Send + Sync + 'static) -> Result<ArrivalWatch, String> {
        let callback: *mut ArrivalFn = Box::into_raw(Box::new(Box::new(on_arrival)));
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            Reserved: 0,
            u: CM_NOTIFY_FILTER_0 { DeviceInterface: CM_NOTIFY_FILTER_0_2 { ClassGuid: IFACE_GUID } },
        };
        let mut handle: HCMNOTIFICATION = null_mut();
        let r = unsafe { CM_Register_Notification(&filter, callback as *const _, Some(on_notify), &mut handle) };
        if r != CR_SUCCESS {
            drop(unsafe { Box::from_raw(callback) });
            return Err(format!("CM_Register_Notification failed ({r})"));
        }
        Ok(ArrivalWatch { handle, callback })
    }
}

unsafe extern "system" fn on_notify(
    _: HCMNOTIFICATION,
    context: *const core::ffi::c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    if action == CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL {
        let f = unsafe { &*(context as *const ArrivalFn) };
        f();
    }
    0
}

impl Drop for ArrivalWatch {
    fn drop(&mut self) {
        unsafe {
            // Returns once no callback is running any more, so the callback can go.
            CM_Unregister_Notification(self.handle);
            drop(Box::from_raw(self.callback));
        }
    }
}

/// Paths of present WinUSB interfaces we registered, with their node's instance ID.
pub fn our_interfaces() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(set) = DevSet::new(unsafe {
        SetupDiGetClassDevsW(&IFACE_GUID, null(), null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
    }) else {
        return out;
    };
    for i in 0.. {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = unsafe { zeroed() };
        ifd.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInterfaces(set.0, null(), &IFACE_GUID, i, &mut ifd) } == 0 {
            break;
        }
        let mut need = 0u32;
        unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, &ifd, null_mut(), 0, &mut need, null_mut()) };
        if need == 0 {
            continue;
        }
        let mut buf = vec![0u64; (need as usize).div_ceil(8)];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        let mut dev = devinfo();
        unsafe {
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set.0, &ifd, detail, need, null_mut(), &mut dev) == 0 {
                continue;
            }
            let off = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
            let p = (detail as *const u8).add(off) as *const u16;
            let path = from_wide(std::slice::from_raw_parts(p, (need as usize - off) / 2));
            out.push((path, set.instance_id(&dev)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::section_matches;

    #[test]
    fn recorded_section_matches_its_inf_entry() {
        assert!(section_matches("HID_Inst.NT", "HID_Inst"));
        assert!(section_matches("hid_inst.nt", "HID_Inst"));
        assert!(section_matches("HID_Inst", "HID_Inst"));
        assert!(!section_matches("HID_Inst2.NT", "HID_Inst"));
        assert!(!section_matches("HID_Inst.NT", "HID_Inst.NTamd64"));
        assert!(!section_matches("HID_Inst.NT", ""));
    }
}
