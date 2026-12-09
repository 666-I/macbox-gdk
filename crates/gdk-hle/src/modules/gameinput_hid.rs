//! macOS port: DualSense pads read through HID when XInput has none
//! (`MACBOX_HID_PADS=0` turns it off). A child of `gameinput`.
//!
//! Wine's XInput lists only the pads its HID bus marks as XInput-compatible
//! (`IG_` in the device path). Its SDL backend does that for PlayStation
//! pads; a Wine built without SDL (on macOS, the IOHID bus alone) lists a
//! DualSense as a plain HID gamepad, and XInput finds no pad at all. Here
//! each DualSense (Sony `054c`: `0ce6`, and the Edge, `0df2`) gets a thread
//! of its own that reads its input reports, and an XInput slot with no pad
//! takes the next such pad (see [`pad_for`]).
//!
//! Input report 0x01 (USB, and Bluetooth as macOS hands it to Wine, 64
//! bytes): the sticks at 1 to 4 (0 to 255, right and down larger), the
//! triggers at 5 and 6, then at 8 the hat (low 4 bits: 0 up, clockwise to 7,
//! 8 centred) and square, cross, circle, triangle (0x10 to 0x80), at 9 L1,
//! R1, L2, R2, create, options, L3, R3 (0x01 to 0x80), at 10 PS and the
//! touchpad (0x01, 0x02). Report 0x31 (Bluetooth in its full mode, as
//! Windows gets it) is the same one byte later.
//!
//! Buttons as an Xbox pad's: cross A, circle B, square X, triangle Y,
//! options Menu, create and the touchpad View. PS is not passed on. No
//! rumble (the pad's output report is not written).
#![cfg_attr(not(windows), allow(dead_code))]

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// Sony's USB vendor id.
const SONY: u16 = 0x054c;
/// DualSense and DualSense Edge.
const DUALSENSE: [u16; 2] = [0x0ce6, 0x0df2];

/// The pad state in a DualSense input report, or `None` for any other
/// report.
pub(super) fn parse(report: &[u8]) -> Option<PadState> {
    let at = match report.first()? {
        0x01 => 1,
        0x31 => 2,
        _ => return None,
    };
    let r = report.get(at..at + 10)?;
    // Down is larger in the report and negative on the console pad.
    let axis = |v: u8| ((f32::from(v) - 127.5) / 127.5).clamp(-1.0, 1.0);
    let trigger = |v: u8| f32::from(v) / 255.0;
    let (face, shoulders, system) = (r[7], r[8], r[9]);
    let dpad = match face & 0x0f {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => DOWN | RIGHT,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => UP | LEFT,
        _ => 0,
    };
    let bits: [(u8, u8, u32); 10] = [
        (face, 0x10, X),
        (face, 0x20, A),
        (face, 0x40, B),
        (face, 0x80, Y),
        (shoulders, 0x01, LEFT_SHOULDER),
        (shoulders, 0x02, RIGHT_SHOULDER),
        (shoulders, 0x10, VIEW),
        (shoulders, 0x20, MENU),
        (shoulders, 0x40, LEFT_STICK),
        (shoulders, 0x80, RIGHT_STICK),
    ];
    let mut buttons = bits
        .iter()
        .filter(|&&(byte, bit, _)| byte & bit != 0)
        .fold(dpad, |all, &(_, _, b)| all | b);
    if system & 0x02 != 0 {
        buttons |= VIEW;
    }
    Some(PadState {
        buttons,
        left_trigger: trigger(r[4]),
        right_trigger: trigger(r[5]),
        left_x: axis(r[0]),
        left_y: -axis(r[1]),
        right_x: axis(r[2]),
        right_y: -axis(r[3]),
    })
}

/// Whether a USB vendor and product is a pad read here.
fn ours(vendor: u16, product: u16) -> bool {
    vendor == SONY && DUALSENSE.contains(&product)
}

#[cfg(windows)]
pub(super) use host::pad_for;

#[cfg(windows)]
mod host {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        GUID_DEVINTERFACE_HID, HIDD_ATTRIBUTES, HIDP_CAPS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetPreparsedData, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    };

    use super::super::PadState;

    /// Look for newly connected pads this often.
    const RESCAN: Duration = Duration::from_secs(2);

    /// One pad's latest reading (`None` once its reads failed: gone) and its
    /// report count.
    type Reading = Arc<Mutex<Option<(PadState, u32)>>>;

    struct Device {
        path: Vec<u16>,
        reading: Reading,
    }

    #[derive(Default)]
    struct Pads {
        devices: Vec<Device>,
        scanned: Option<Instant>,
    }

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("MACBOX_HID_PADS").as_deref() != Ok("0"))
    }

    /// The `index`th connected pad read here (in the order they were found),
    /// with its report count; looks for new pads at most every [`RESCAN`].
    pub(in super::super) fn pad_for(index: usize) -> Option<(PadState, u32)> {
        if !on() {
            return None;
        }
        static PADS: OnceLock<Mutex<Pads>> = OnceLock::new();
        let mut pads = PADS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gone = |d: &Device| {
            d.reading
                .lock()
                .map(|r| r.is_none() && Arc::strong_count(&d.reading) == 1)
                .unwrap_or(true)
        };
        if pads.scanned.is_none_or(|at| at.elapsed() >= RESCAN) {
            pads.scanned = Some(Instant::now());
            pads.devices.retain(|d| !gone(d));
            for path in hid_paths() {
                if pads.devices.iter().any(|d| d.path == path) {
                    continue;
                }
                if let Some(reading) = open(&path) {
                    tracing::info!(path = %String::from_utf16_lossy(&path[..path.len() - 1]), "HID pad: DualSense opened");
                    pads.devices.push(Device { path, reading });
                }
            }
        }
        pads.devices
            .iter()
            .filter_map(|d| *d.reading.lock().unwrap_or_else(|e| e.into_inner()))
            .nth(index)
    }

    /// The device paths (NUL-terminated) of the HID interfaces present.
    fn hid_paths() -> Vec<Vec<u16>> {
        let mut paths = Vec::new();
        // SAFETY: a plain query; the set is destroyed below.
        let set = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVINTERFACE_HID,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if set == -1 {
            return paths;
        }
        for index in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: a valid set and an out structure of the stated size.
            if unsafe {
                SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &GUID_DEVINTERFACE_HID, index, &mut interface)
            } == 0
            {
                break;
            }
            // The detail is a size and a path: room for 1024 UTF-16 units,
            // aligned for the structure.
            let mut buffer = vec![0u64; 520];
            let detail = buffer.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            // SAFETY: `detail` points into `buffer`, which is large enough
            // and aligned for the header.
            unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
            let size = (buffer.len() * 8) as u32;
            // SAFETY: the buffer is `size` bytes.
            if unsafe {
                SetupDiGetDeviceInterfaceDetailW(set, &interface, detail, size, std::ptr::null_mut(), std::ptr::null_mut())
            } == 0
            {
                continue;
            }
            // SAFETY: the path is NUL-terminated within the buffer.
            let path = unsafe {
                let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
                let max = (size as usize - 4) / 2;
                let Some(len) = (0..max).find(|&i| *start.add(i) == 0) else {
                    continue;
                };
                std::slice::from_raw_parts(start, len + 1).to_vec()
            };
            paths.push(path);
        }
        // SAFETY: the set made above.
        unsafe { SetupDiDestroyDeviceInfoList(set) };
        paths
    }

    /// Opens the device at `path` if it is a pad read here, and starts its
    /// reader thread.
    fn open(path: &[u16]) -> Option<Reading> {
        // SAFETY: a NUL-terminated path.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: an open device and an out structure of the stated size.
        let known = unsafe { HidD_GetAttributes(handle, &mut attributes) }
            && super::ours(attributes.VendorID, attributes.ProductID);
        let length = known.then(|| report_length(handle)).flatten();
        let Some(length) = length else {
            // SAFETY: opened above, not used after.
            unsafe { CloseHandle(handle) };
            return None;
        };
        let reading: Reading = Arc::new(Mutex::new(None));
        let theirs = Arc::clone(&reading);
        let raw = handle as usize;
        let started = std::thread::Builder::new()
            .name("macbox-hid-pad".into())
            .spawn(move || read_reports(raw as HANDLE, length, &theirs));
        if started.is_err() {
            // SAFETY: opened above; no thread has it.
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(reading)
    }

    /// The device's input report length in bytes.
    fn report_length(handle: HANDLE) -> Option<usize> {
        let mut data = 0;
        // SAFETY: an open device; freed below.
        if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
            return None;
        }
        let mut caps = HIDP_CAPS::default();
        // SAFETY: the preparsed data from above.
        let status = unsafe { HidP_GetCaps(data, &mut caps) };
        // SAFETY: from `HidD_GetPreparsedData`.
        unsafe { HidD_FreePreparsedData(data) };
        // HIDP_STATUS_SUCCESS
        (status == 0x0011_0000 && caps.InputReportByteLength > 0).then_some(usize::from(caps.InputReportByteLength))
    }

    /// Reads reports until a read fails (the pad went away), keeping the
    /// latest pad state; then marks the pad gone and closes it.
    fn read_reports(handle: HANDLE, length: usize, reading: &Reading) {
        let mut report = vec![0u8; length];
        let mut count = 0u32;
        loop {
            let mut got = 0;
            // SAFETY: an open device and a buffer of `length` bytes.
            let ok = unsafe {
                ReadFile(handle, report.as_mut_ptr(), length as u32, &mut got, std::ptr::null_mut())
            };
            if ok == 0 {
                break;
            }
            if let Some(pad) = super::parse(&report[..got as usize]) {
                count = count.wrapping_add(1);
                *reading.lock().unwrap_or_else(|e| e.into_inner()) = Some((pad, count));
            }
        }
        *reading.lock().unwrap_or_else(|e| e.into_inner()) = None;
        tracing::info!("HID pad: DualSense reads ended (disconnected)");
        // SAFETY: opened by `open`; this thread was its only user.
        unsafe { CloseHandle(handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report as the pad sends it at rest: sticks centred, hat centred.
    fn at_rest() -> [u8; 64] {
        let mut r = [0u8; 64];
        r[0] = 0x01;
        r[1..5].copy_from_slice(&[0x80, 0x80, 0x80, 0x80]);
        r[8] = 0x08;
        r
    }

    #[test]
    fn a_dualsense_report_at_rest_is_a_pad_at_rest() {
        let pad = parse(&at_rest()).unwrap();
        assert_eq!(pad.buttons, 0);
        assert!(pad.left_x.abs() < 0.01 && pad.left_y.abs() < 0.01);
        assert_eq!((pad.left_trigger, pad.right_trigger), (0.0, 0.0));
    }

    #[test]
    fn dualsense_buttons_become_xbox_buttons() {
        let mut r = at_rest();
        r[8] = 0x20 | 0x80 | 0x02; // cross, triangle, hat right
        r[9] = 0x01 | 0x20 | 0x80; // L1, options, R3
        r[10] = 0x02; // touchpad
        assert_eq!(parse(&r).unwrap().buttons, A | Y | RIGHT | LEFT_SHOULDER | MENU | RIGHT_STICK | VIEW);
        r[8] = 0x10 | 0x40 | 0x07; // square, circle, hat up-left
        r[9] = 0x02 | 0x10 | 0x40; // R1, create, L3
        r[10] = 0x01; // PS: not passed on
        assert_eq!(parse(&r).unwrap().buttons, X | B | UP | LEFT | RIGHT_SHOULDER | VIEW | LEFT_STICK);
    }

    #[test]
    fn dualsense_sticks_and_triggers_scale_with_up_positive() {
        let mut r = at_rest();
        r[1..7].copy_from_slice(&[0xff, 0x00, 0x00, 0xff, 0xff, 0x80]);
        let pad = parse(&r).unwrap();
        assert_eq!((pad.left_x, pad.left_y, pad.right_x, pad.right_y), (1.0, 1.0, -1.0, -1.0));
        assert_eq!(pad.left_trigger, 1.0);
        assert!((pad.right_trigger - 128.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn the_bluetooth_full_report_reads_one_byte_later() {
        let usb = at_rest();
        let mut bt = [0u8; 78];
        bt[0] = 0x31;
        bt[2..65].copy_from_slice(&usb[1..64]);
        bt[9] = 0x28; // cross, hat centred
        let mut usb_cross = usb;
        usb_cross[8] = 0x28;
        assert_eq!(parse(&bt), parse(&usb_cross));
        assert_eq!(parse(&[0x05, 0, 0]), None);
    }

    #[test]
    fn only_dualsense_pads_are_read() {
        assert!(ours(0x054c, 0x0ce6) && ours(0x054c, 0x0df2));
        assert!(!ours(0x054c, 0x05c4) && !ours(0x045e, 0x0b13));
    }
}
