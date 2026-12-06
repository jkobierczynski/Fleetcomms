//! Windows Raw Input backend.
//!
//! A dedicated thread owns a hidden window that receives `WM_INPUT` for the
//! registered device classes even while another application has focus
//! (`RIDEV_INPUTSINK`). Everything not bound is dropped inside `on_input`.

use crate::{Binding, Captured, Edge};
use anyhow::{Result, bail};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidP_GetButtonCaps, HidP_GetCaps,
    HidP_GetUsages, HidP_Input, HidP_MaxUsageListLength,
};
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, RAWHID, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_DEVICE_INFO, RID_INPUT, RIDEV_INPUTSINK, RIDI_DEVICEINFO, RIDI_PREPARSEDDATA, RIM_TYPEHID,
    RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, PostQuitMessage, RI_KEY_BREAK, RI_KEY_E0, RegisterClassExW, WM_CLOSE, WM_DESTROY,
    WM_INPUT, WNDCLASSEXW, WS_EX_TOOLWINDOW,
};

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_ESCAPE: u16 = 0x1B;
const SCAN_RIGHT_SHIFT: u16 = 0x36;
const BUTTON_PAGE: u16 = 0x09;

pub enum Mode {
    Listen {
        bindings: Vec<Binding>,
        on_edge: Box<dyn FnMut(Edge) + Send>,
    },
    Capture {
        on_capture: Option<Box<dyn FnOnce(Captured) + Send>>,
    },
}

/// A HID controller as seen so far.
struct Device {
    vid: u16,
    pid: u16,
    preparsed: Vec<u8>,
    /// Button usage ranges per report id.
    ranges: Vec<(u8, u16, u16)>,
    uses_report_ids: bool,
    max_usages: u32,
    /// Buttons currently down.
    pressed: HashSet<u16>,
    /// Report ids seen at least once; the first report of each only sets the
    /// baseline, so a button held at start is not taken as a fresh press.
    seen: HashSet<u8>,
}

struct State {
    mode: Mode,
    /// Bound keys, mouse buttons and HID buttons currently held (listen mode).
    held: HashSet<Binding>,
    devices: HashMap<usize, Option<Device>>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub struct Thread {
    hwnd: usize,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Thread {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Thread {
    pub fn start(mode: Mode) -> Result<Thread> {
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let handle = std::thread::Builder::new()
            .name("fleetcomms-input".into())
            .spawn(move || run(mode, tx))?;
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Thread {
                hwnd,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                bail!("{e}")
            }
            Err(_) => bail!("the input thread stopped during setup"),
        }
    }
}

fn devices_for(mode: &Mode) -> (bool, bool, bool) {
    match mode {
        Mode::Capture { .. } => (true, true, true),
        Mode::Listen { bindings, .. } => (
            bindings.iter().any(|b| matches!(b, Binding::Key(_))),
            bindings.iter().any(|b| matches!(b, Binding::Mouse(_))),
            bindings.iter().any(|b| matches!(b, Binding::Hid { .. })),
        ),
    }
}

fn run(mode: Mode, ready: mpsc::Sender<Result<usize, String>>) {
    unsafe {
        let class = wide("FleetcommsRawInput");
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        // Fails harmlessly when a previous thread already registered the class.
        RegisterClassExW(&wc);
        // A hidden top-level window (never shown). Message-only windows do not
        // reliably receive background input, so this is a normal window.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(Err(format!(
                "could not create the input window: {}",
                std::io::Error::last_os_error()
            )));
            return;
        }

        let (keyboard, mouse, hid) = devices_for(&mode);
        let mut wanted = Vec::new();
        let mut add = |page: u16, usage: u16| {
            wanted.push(RAWINPUTDEVICE {
                usUsagePage: page,
                usUsage: usage,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            })
        };
        if keyboard {
            add(0x01, 0x06);
        }
        if mouse {
            add(0x01, 0x02);
        }
        if hid {
            add(0x01, 0x04); // joystick
            add(0x01, 0x05); // gamepad
            add(0x01, 0x08); // multi-axis controller
        }
        if !wanted.is_empty()
            && RegisterRawInputDevices(
                wanted.as_ptr(),
                wanted.len() as u32,
                size_of::<RAWINPUTDEVICE>() as u32,
            ) == 0
        {
            let _ = ready.send(Err(format!(
                "could not register for Raw Input: {}",
                std::io::Error::last_os_error()
            )));
            DestroyWindow(hwnd);
            return;
        }

        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                mode,
                held: HashSet::new(),
                devices: HashMap::new(),
            })
        });
        let _ = ready.send(Ok(hwnd as usize));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        // Registrations end with the window; drop the state with the thread.
        STATE.with(|s| s.borrow_mut().take());
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_INPUT => {
                on_input(lparam);
                // DefWindowProc must still run so the system can clean up.
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Copy the event out of the system buffer. A `u64` buffer keeps it aligned.
unsafe fn read_raw(lparam: LPARAM) -> Option<Vec<u64>> {
    unsafe {
        let header = size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        GetRawInputData(
            lparam as _,
            RID_INPUT,
            std::ptr::null_mut(),
            &mut size,
            header,
        );
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let got = GetRawInputData(
            lparam as _,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            header,
        );
        (got != u32::MAX && got != 0).then_some(buf)
    }
}

/// Distinguish left and right modifiers, which share one virtual key code.
fn normalize_vk(vk: u16, make_code: u16, flags: u32) -> u16 {
    let e0 = flags & RI_KEY_E0 != 0;
    match vk {
        VK_SHIFT if make_code == SCAN_RIGHT_SHIFT => 0xA1,
        VK_SHIFT => 0xA0,
        VK_CONTROL if e0 => 0xA3,
        VK_CONTROL => 0xA2,
        VK_MENU if e0 => 0xA5,
        VK_MENU => 0xA4,
        other => other,
    }
}

fn on_input(lparam: LPARAM) {
    let Some(buf) = (unsafe { read_raw(lparam) }) else {
        return;
    };
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    let mut edges: Vec<(Binding, bool)> = Vec::new();
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else { return };
        match raw.header.dwType {
            RIM_TYPEKEYBOARD => {
                let kb = unsafe { raw.data.keyboard };
                if kb.VKey == 0xFF || kb.VKey == 0 {
                    return; // Fake keys sent as part of escape sequences.
                }
                let flags = kb.Flags as u32;
                let vk = normalize_vk(kb.VKey, kb.MakeCode, flags);
                edges.push((Binding::Key(vk), flags & RI_KEY_BREAK == 0));
            }
            RIM_TYPEMOUSE => {
                let f = unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags };
                for (button, down, up) in
                    [(3u8, 0x10u16, 0x20u16), (4, 0x40, 0x80), (5, 0x100, 0x200)]
                {
                    if f & down != 0 {
                        edges.push((Binding::Mouse(button), true));
                    }
                    if f & up != 0 {
                        edges.push((Binding::Mouse(button), false));
                    }
                }
            }
            RIM_TYPEHID => {
                // SAFETY: the buffer holds `size_of_val(&buf)` initialised bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
                hid_edges(state, raw, bytes, &mut edges)
            }
            _ => {}
        }
        dispatch(state, edges);
    });
}

fn dispatch(state: &mut State, edges: Vec<(Binding, bool)>) {
    match &mut state.mode {
        Mode::Listen { bindings, on_edge } => {
            for (b, pressed) in edges {
                if !bindings.contains(&b) {
                    continue; // Unbound input is dropped here.
                }
                // Key repeat sends more presses while held: report the first only.
                let changed = if pressed {
                    state.held.insert(b)
                } else {
                    state.held.remove(&b)
                };
                if changed {
                    for (index, _) in bindings.iter().enumerate().filter(|(_, x)| **x == b) {
                        on_edge(Edge { index, pressed });
                    }
                }
            }
        }
        Mode::Capture { on_capture } => {
            let Some((b, _)) = edges.into_iter().find(|(_, pressed)| *pressed) else {
                return;
            };
            let result = if b == Binding::Key(VK_ESCAPE) {
                Captured::Cancelled
            } else {
                Captured::Pressed(b)
            };
            // Only the first press counts; later input is ignored until shutdown.
            if let Some(cb) = on_capture.take() {
                cb(result);
            }
        }
    }
}

fn hid_edges(state: &mut State, raw: &RAWINPUT, bytes: &[u8], edges: &mut Vec<(Binding, bool)>) {
    let handle = raw.header.hDevice;
    let entry = state
        .devices
        .entry(handle as usize)
        .or_insert_with(|| unsafe { open_device(handle) });
    let Some(dev) = entry.as_mut() else {
        return; // Not readable as a HID controller; ignored from now on.
    };
    let hid = unsafe { &raw.data.hid };
    let size = hid.dwSizeHid as usize;
    let count = hid.dwCount as usize;
    if size == 0 || count == 0 {
        return;
    }
    // The reports follow the RAWHID header fields in the same buffer.
    let start = std::mem::offset_of!(RAWINPUT, data) + std::mem::offset_of!(RAWHID, bRawData);
    for i in 0..count {
        let Some(report) = bytes.get(start + i * size..start + (i + 1) * size) else {
            return;
        };
        let report_id = if dev.uses_report_ids { report[0] } else { 0 };
        let in_scope: Vec<(u16, u16)> = dev
            .ranges
            .iter()
            .filter(|(id, _, _)| *id == report_id)
            .map(|(_, lo, hi)| (*lo, *hi))
            .collect();
        if in_scope.is_empty() {
            continue;
        }
        let mut usages = vec![0u16; dev.max_usages.max(1) as usize];
        let mut len = usages.len() as u32;
        let status = unsafe {
            HidP_GetUsages(
                HidP_Input,
                BUTTON_PAGE,
                0,
                usages.as_mut_ptr(),
                &mut len,
                dev.preparsed.as_ptr() as isize,
                report.as_ptr() as *mut u8,
                size as u32,
            )
        };
        if status != HIDP_STATUS_SUCCESS {
            continue;
        }
        let now: HashSet<u16> = usages[..len as usize].iter().copied().collect();
        let first = dev.seen.insert(report_id);
        let in_range = |u: u16| in_scope.iter().any(|(lo, hi)| (*lo..=*hi).contains(&u));
        let released: Vec<u16> = dev
            .pressed
            .iter()
            .copied()
            .filter(|u| in_range(*u) && !now.contains(u))
            .collect();
        let pressed: Vec<u16> = now
            .iter()
            .copied()
            .filter(|u| !dev.pressed.contains(u))
            .collect();
        for u in &released {
            dev.pressed.remove(u);
        }
        for u in &pressed {
            dev.pressed.insert(*u);
        }
        if first {
            continue; // Baseline only.
        }
        let (vid, pid) = (dev.vid, dev.pid);
        for button in released {
            edges.push((Binding::Hid { vid, pid, button }, false));
        }
        for button in pressed {
            edges.push((Binding::Hid { vid, pid, button }, true));
        }
    }
}

/// Read a HID controller's ids and button layout.
unsafe fn open_device(handle: HANDLE) -> Option<Device> {
    unsafe {
        let mut info: RID_DEVICE_INFO = std::mem::zeroed();
        info.cbSize = size_of::<RID_DEVICE_INFO>() as u32;
        let mut size = info.cbSize;
        if GetRawInputDeviceInfoW(
            handle,
            RIDI_DEVICEINFO,
            (&mut info as *mut RID_DEVICE_INFO).cast(),
            &mut size,
        ) == u32::MAX
            || info.dwType != RIM_TYPEHID
        {
            return None;
        }
        let vid = info.Anonymous.hid.dwVendorId as u16;
        let pid = info.Anonymous.hid.dwProductId as u16;

        let mut size = 0u32;
        GetRawInputDeviceInfoW(handle, RIDI_PREPARSEDDATA, std::ptr::null_mut(), &mut size);
        if size == 0 {
            return None;
        }
        let mut preparsed = vec![0u8; size as usize];
        if GetRawInputDeviceInfoW(
            handle,
            RIDI_PREPARSEDDATA,
            preparsed.as_mut_ptr().cast(),
            &mut size,
        ) == u32::MAX
        {
            return None;
        }
        let pp = preparsed.as_ptr() as isize;

        let mut caps: HIDP_CAPS = std::mem::zeroed();
        if HidP_GetCaps(pp, &mut caps) != HIDP_STATUS_SUCCESS {
            return None;
        }
        let mut n = caps.NumberInputButtonCaps;
        let mut ranges = Vec::new();
        if n > 0 {
            let mut bc: Vec<HIDP_BUTTON_CAPS> = vec![std::mem::zeroed(); n as usize];
            if HidP_GetButtonCaps(HidP_Input, bc.as_mut_ptr(), &mut n, pp) != HIDP_STATUS_SUCCESS {
                return None;
            }
            for c in &bc[..n as usize] {
                if c.UsagePage != BUTTON_PAGE {
                    continue;
                }
                let (lo, hi) = if c.IsRange != 0 {
                    (c.Anonymous.Range.UsageMin, c.Anonymous.Range.UsageMax)
                } else {
                    (c.Anonymous.NotRange.Usage, c.Anonymous.NotRange.Usage)
                };
                ranges.push((c.ReportID, lo, hi));
            }
        }
        if ranges.is_empty() {
            return None; // No buttons to bind.
        }
        let uses_report_ids = ranges.iter().any(|(id, _, _)| *id != 0);
        let max_usages = HidP_MaxUsageListLength(HidP_Input, BUTTON_PAGE, pp);
        Some(Device {
            vid,
            pid,
            preparsed,
            ranges,
            uses_report_ids,
            max_usages,
            pressed: HashSet::new(),
            seen: HashSet::new(),
        })
    }
}

/// The keyboard layout's name for a key, such as "Caps Lock" or "Num 5".
pub fn key_name(vk: u16) -> Option<String> {
    unsafe {
        let sc = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX);
        if sc == 0 {
            return None;
        }
        let extended = (sc & 0xFF00) == 0xE000;
        let lparam = (((sc & 0xFF) << 16) | if extended { 1 << 24 } else { 0 }) as i32;
        let mut buf = [0u16; 64];
        let n = GetKeyNameTextW(lparam, buf.as_mut_ptr(), buf.len() as i32);
        (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
    }
}
