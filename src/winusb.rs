//! Reading a taken keyboard/mouse through WinUSB.

use std::mem::zeroed;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::Usb::*;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::hid::Descriptor;

/// Tells `read_loop` to stop, waking it at once.
pub struct Stop(HANDLE);

// An event handle can be set from any thread.
unsafe impl Send for Stop {}
unsafe impl Sync for Stop {}

impl Stop {
    pub fn new() -> Stop {
        Stop(unsafe { CreateEventW(null(), 1, 0, null()) })
    }

    pub fn set(&self) {
        unsafe { SetEvent(self.0) };
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub struct UsbHid {
    file: HANDLE,
    wu: WINUSB_INTERFACE_HANDLE,
    pipe: u8,
    read_len: usize,
    pub desc: Descriptor,
}

// The handles are only used from one thread at a time.
unsafe impl Send for UsbHid {}

impl UsbHid {
    pub fn open(path: &str) -> Result<UsbHid, String> {
        let wpath: Vec<u16> = path.encode_utf16().chain([0]).collect();
        let file = unsafe {
            CreateFileW(
                wpath.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(format!("open failed: {}", std::io::Error::last_os_error()));
        }
        let mut dev = UsbHid { file, wu: null_mut(), pipe: 0, read_len: 64, desc: Descriptor::default() };
        unsafe {
            if WinUsb_Initialize(file, &mut dev.wu) == 0 {
                dev.wu = null_mut();
                return Err(format!("WinUsb_Initialize failed: {}", std::io::Error::last_os_error()));
            }
            let mut ifd: USB_INTERFACE_DESCRIPTOR = zeroed();
            if WinUsb_QueryInterfaceSettings(dev.wu, 0, &mut ifd) == 0 {
                return Err("cannot query interface".into());
            }
            let mut max_packet = 0u16;
            for i in 0..ifd.bNumEndpoints {
                let mut pipe: WINUSB_PIPE_INFORMATION = zeroed();
                if WinUsb_QueryPipe(dev.wu, 0, i, &mut pipe) != 0
                    && pipe.PipeType == UsbdPipeTypeInterrupt
                    && pipe.PipeId & 0x80 != 0
                {
                    dev.pipe = pipe.PipeId;
                    max_packet = pipe.MaximumPacketSize;
                    break;
                }
            }
            if dev.pipe == 0 {
                return Err("no interrupt IN endpoint".into());
            }
            let iface = ifd.bInterfaceNumber as u16;
            let report_desc = dev.report_descriptor(iface)?;
            dev.desc = Descriptor::parse(&report_desc);

            // SET_IDLE(0): only report on change (what the Windows HID driver asks for too).
            let setup = WINUSB_SETUP_PACKET { RequestType: 0x21, Request: 0x0A, Value: 0, Index: iface, Length: 0 };
            WinUsb_ControlTransfer(dev.wu, setup, null_mut(), 0, null_mut(), null());

            // One packet per read, or a report that's exactly one packet long would sit
            // in the buffer until the next one arrives.
            let mp = (max_packet as usize).max(1);
            dev.read_len = if dev.desc.max_report_len <= mp { mp } else { dev.desc.max_report_len.div_ceil(mp) * mp };
        }
        Ok(dev)
    }

    /// GET_DESCRIPTOR(Report) for `iface`, sized from the HID class descriptor.
    fn report_descriptor(&self, iface: u16) -> Result<Vec<u8>, String> {
        let mut len = 4096usize;
        let mut cfg = vec![0u8; 4096];
        let mut got = 0u32;
        let ok = unsafe {
            WinUsb_GetDescriptor(self.wu, 0x02, 0, 0, cfg.as_mut_ptr(), cfg.len() as u32, &mut got)
        };
        if ok != 0 {
            cfg.truncate(got as usize);
            if let Some(l) = hid_report_len(&cfg, iface as u8) {
                len = l;
            }
        }
        let mut buf = vec![0u8; len];
        let setup = WINUSB_SETUP_PACKET {
            RequestType: 0x81,
            Request: 0x06,
            Value: 0x2200,
            Index: iface,
            Length: len as u16,
        };
        let mut got = 0u32;
        if unsafe { WinUsb_ControlTransfer(self.wu, setup, buf.as_mut_ptr(), len as u32, &mut got, null()) } == 0 {
            return Err(format!("cannot read report descriptor: {}", std::io::Error::last_os_error()));
        }
        buf.truncate(got as usize);
        Ok(buf)
    }

    /// Read reports until `on_report` returns false or `stop` is set.
    ///
    /// Several reads are kept queued, so the USB controller has a request ready
    /// at every poll and reports arrive at the mouse's full, even rate (with a
    /// single read at a time, polls in between are skipped). The thread sleeps
    /// until a report arrives or `stop` is set - no polling.
    pub fn read_loop(&self, stop: &Stop, mut on_report: impl FnMut(&[u8]) -> bool) -> Result<(), u32> {
        const DEPTH: usize = 4;
        let mut bufs = vec![vec![0u8; self.read_len]; DEPTH];
        // Boxed so the OVERLAPPED structs never move while a read is pending.
        let mut ovs: Box<[OVERLAPPED]> = (0..DEPTH).map(|_| unsafe { zeroed() }).collect();
        let events: Vec<HANDLE> = (0..DEPTH).map(|_| unsafe { CreateEventW(null(), 1, 0, null()) }).collect();
        let mut pending = [false; DEPTH];

        let submit = |i: usize, ovs: &mut [OVERLAPPED], bufs: &mut [Vec<u8>]| -> Result<(), u32> {
            unsafe {
                ResetEvent(events[i]);
                ovs[i] = zeroed();
                ovs[i].hEvent = events[i];
                let len = bufs[i].len() as u32;
                if WinUsb_ReadPipe(self.wu, self.pipe, bufs[i].as_mut_ptr(), len, null_mut(), &ovs[i]) == 0 {
                    let e = GetLastError();
                    if e != ERROR_IO_PENDING {
                        return Err(e);
                    }
                }
            }
            Ok(())
        };

        let mut result = Ok(());
        if events.iter().any(|e| e.is_null()) || stop.0.is_null() {
            result = Err(unsafe { GetLastError() });
        } else {
            for (i, p) in pending.iter_mut().enumerate() {
                if let Err(e) = submit(i, &mut ovs, &mut bufs) {
                    result = Err(e);
                    break;
                }
                *p = true;
            }
        }

        let mut i = 0;
        while result.is_ok() {
            // Reads complete in the order they were queued: wait for the oldest.
            let wait = [events[i], stop.0];
            if unsafe { WaitForMultipleObjects(2, wait.as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 {
                break; // stop
            }
            let mut got = 0u32;
            let ok = unsafe { WinUsb_GetOverlappedResult(self.wu, &ovs[i], &mut got, 0) } != 0;
            pending[i] = false;
            if !ok {
                let e = unsafe { GetLastError() };
                if e != ERROR_SEM_TIMEOUT {
                    result = Err(e);
                    break;
                }
            } else if !on_report(&bufs[i][..got as usize]) {
                break;
            }
            match submit(i, &mut ovs, &mut bufs) {
                Ok(()) => pending[i] = true,
                Err(e) => result = Err(e),
            }
            i = (i + 1) % DEPTH;
        }

        // Cancel what's still queued and wait for it, before the buffers go away.
        unsafe {
            WinUsb_AbortPipe(self.wu, self.pipe);
            for j in 0..DEPTH {
                if pending[j] {
                    let mut got = 0u32;
                    WinUsb_GetOverlappedResult(self.wu, &ovs[j], &mut got, 1);
                }
            }
            for e in events {
                if !e.is_null() {
                    CloseHandle(e);
                }
            }
        }
        result
    }
}

impl Drop for UsbHid {
    fn drop(&mut self) {
        unsafe {
            if !self.wu.is_null() {
                WinUsb_Free(self.wu);
            }
            CloseHandle(self.file);
        }
    }
}

/// Find the report-descriptor length in the HID class descriptor that follows
/// interface `iface` (alt setting 0) inside a configuration descriptor.
fn hid_report_len(cfg: &[u8], iface: u8) -> Option<usize> {
    let mut i = 0;
    let mut in_iface = false;
    while i + 2 <= cfg.len() {
        let len = cfg[i] as usize;
        if len < 2 || i + len > cfg.len() {
            break;
        }
        let d = &cfg[i..i + len];
        match d[1] {
            0x04 if len >= 9 => in_iface = d[2] == iface && d[3] == 0,
            0x21 if in_iface && len >= 9 => {
                let n = d[5] as usize;
                for k in 0..n {
                    let at = 6 + 3 * k;
                    if at + 3 <= len && d[at] == 0x22 {
                        return Some(u16::from_le_bytes([d[at + 1], d[at + 2]]) as usize);
                    }
                }
            }
            _ => {}
        }
        i += len;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_report_length_for_the_right_interface() {
        let cfg = [
            9, 2, 59, 0, 2, 1, 0, 0xA0, 50, // config
            9, 4, 0, 0, 1, 3, 1, 1, 0, // iface 0 (keyboard)
            9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, // HID: report desc 63 bytes
            7, 5, 0x81, 3, 8, 0, 10, // endpoint
            9, 4, 1, 0, 1, 3, 1, 2, 0, // iface 1 (mouse)
            9, 0x21, 0x11, 1, 0, 1, 0x22, 0x2A, 0x01, // HID: 298 bytes
            7, 5, 0x82, 3, 8, 0, 1,
        ];
        assert_eq!(super::hid_report_len(&cfg, 0), Some(63));
        assert_eq!(super::hid_report_len(&cfg, 1), Some(298));
        assert_eq!(super::hid_report_len(&cfg, 2), None);
    }
}
