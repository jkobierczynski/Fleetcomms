//! The Windows overlay window.

use crate::{
    Options, Prompt, Typing, TypingDone, TypingKey, View, chat_lines, metrics, size_for,
    visible_rows,
};
use anyhow::{Result, bail};
use std::sync::{Arc, Mutex, mpsc};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1DCRenderTarget,
    ID2D1Factory, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW,
    HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_BACK, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWL_EXSTYLE, GetForegroundWindow, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId,
    HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
    SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE,
    WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const WM_REDRAW: u32 = WM_APP + 1;
const WM_TYPE: u32 = WM_APP + 2;
const TOPMOST_TIMER: usize = 1;

type Done = Box<dyn FnOnce(TypingDone) + Send>;

/// A typing request waiting for the overlay thread.
type TypeRequest = Arc<Mutex<Option<(Prompt, Done)>>>;

pub struct Window {
    hwnd: usize,
    pending: Arc<Mutex<Option<View>>>,
    typing: TypeRequest,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Window {
    pub fn start(options: Options) -> Result<Window> {
        let pending: Arc<Mutex<Option<View>>> = Arc::new(Mutex::new(None));
        let typing: TypeRequest = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let shared = pending.clone();
        let shared_typing = typing.clone();
        let thread = std::thread::Builder::new()
            .name("fleetcomms-overlay".into())
            .spawn(move || run(options, shared, shared_typing, tx))?;
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Window {
                hwnd,
                pending,
                typing,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                bail!("{e}")
            }
            Err(_) => bail!("the overlay thread stopped during setup"),
        }
    }

    pub fn show(&self, view: View) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(view);
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_REDRAW, WPARAM(0), LPARAM(0));
        }
    }

    pub fn type_chat(&self, prompt: Prompt, done: Done) {
        *self.typing.lock().unwrap_or_else(|e| e.into_inner()) = Some((prompt, done));
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_TYPE, WPARAM(0), LPARAM(0));
        }
    }
}

/// The open text box.
struct Open {
    typing: Typing,
    done: Done,
    /// The window that had focus before (the game); it gets it back.
    previous: HWND,
    /// The first half of a character outside the Basic Multilingual Plane.
    high_surrogate: Option<u16>,
}

struct Painter {
    d2d: ID2D1Factory,
    title: IDWriteTextFormat,
    name: IDWriteTextFormat,
    scale: f32,
}

/// Everything the window procedure needs, owned by the overlay thread.
struct State {
    options: Options,
    pending: Arc<Mutex<Option<View>>>,
    requests: TypeRequest,
    painter: Painter,
    shown: bool,
    /// The last view, redrawn while typing.
    view: Option<View>,
    open: Option<Open>,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
}

fn text_format(
    dw: &IDWriteFactory,
    size: f32,
    bold: bool,
) -> windows::core::Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(
            w!("Segoe UI"),
            None,
            if bold {
                DWRITE_FONT_WEIGHT_SEMI_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            },
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        let trim = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        f.SetTrimming(&trim, None)?;
        Ok(f)
    }
}

fn run(
    options: Options,
    pending: Arc<Mutex<Option<View>>>,
    requests: TypeRequest,
    ready: mpsc::Sender<Result<usize, String>>,
) {
    let setup = || -> windows::core::Result<HWND> {
        unsafe {
            // Real pixels on high-DPI screens (otherwise Windows scales the
            // overlay up and blurs it). Fails harmlessly if already set.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None)?;
            let class = w!("FleetcommsOverlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                class,
                w!("Fleetcomms overlay"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            if options.hide_from_capture {
                // Unsupported before Windows 10 2004; the overlay still works.
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            let painter = Painter {
                title: text_format(&dw, 12.0 * scale, false)?,
                name: text_format(&dw, 14.0 * scale, true)?,
                d2d,
                scale,
            };
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    options,
                    pending,
                    requests,
                    painter,
                    shown: false,
                    view: None,
                    open: None,
                })
            });
            // Games in borderless mode sometimes push themselves on top;
            // re-assert topmost every two seconds.
            SetTimer(Some(hwnd), TOPMOST_TIMER, 2000, None);
            Ok(hwnd)
        }
    };
    let hwnd = match setup() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(format!("could not create the overlay: {e}")));
            return;
        }
    };
    let _ = ready.send(Ok(hwnd.0 as usize));
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Turns key presses into WM_CHAR for the text box.
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    STATE.with(|s| s.borrow_mut().take());
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_REDRAW => {
                redraw(hwnd);
                LRESULT(0)
            }
            WM_TYPE => {
                begin_typing(hwnd);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                let key = if vk == VK_RETURN.0 {
                    Some(TypingKey::Enter)
                } else if vk == VK_ESCAPE.0 {
                    Some(TypingKey::Escape)
                } else if vk == VK_BACK.0 {
                    Some(TypingKey::Backspace)
                } else if vk == VK_TAB.0 {
                    Some(TypingKey::Tab {
                        back: GetKeyState(VK_SHIFT.0 as i32) < 0,
                    })
                } else {
                    None
                };
                match key {
                    Some(k) => {
                        typing_key(hwnd, k);
                        LRESULT(0)
                    }
                    None => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
            }
            WM_CHAR => {
                typing_char(hwnd, wparam.0 as u16);
                LRESULT(0)
            }
            WM_ACTIVATE => {
                // Switching away (Alt+Tab, a click on the game) cancels typing.
                if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    finish(hwnd, TypingDone::Cancel, false);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER => {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                finish(hwnd, TypingDone::Cancel, true);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn redraw(hwnd: HWND) {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return;
        };
        if let Some(v) = st.pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
            st.view = Some(v);
        }
        let Some(view) = &st.view else {
            return;
        };
        let typing = st.open.as_ref().map(|o| &o.typing);
        if unsafe { paint(hwnd, st.options, &st.painter, view, typing) }.is_ok() && !st.shown {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            st.shown = true;
        }
    });
}

fn set_interactive(hwnd: HWND, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let off = (WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0) as isize;
        let ex = if on { ex & !off } else { ex | off };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// Take focus from the game. Windows only lets the foreground window's
/// thread hand out focus, so join its input queue for the moment it takes.
fn take_focus(hwnd: HWND, previous: HWND) {
    unsafe {
        let theirs = GetWindowThreadProcessId(previous, None);
        let ours = GetCurrentThreadId();
        let attached =
            theirs != 0 && theirs != ours && AttachThreadInput(ours, theirs, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(ours, theirs, false);
        }
    }
}

fn begin_typing(hwnd: HWND) {
    let started = STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let st = guard.as_mut()?;
        let (prompt, done) = st
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        if st.open.is_some() || st.view.is_none() {
            return None; // Already typing, or nothing on screen yet.
        }
        let previous = unsafe { GetForegroundWindow() };
        st.open = Some(Open {
            typing: Typing::new(prompt),
            done,
            previous,
            high_surrogate: None,
        });
        Some(previous)
    });
    let Some(previous) = started else { return };
    set_interactive(hwnd, true);
    take_focus(hwnd, previous);
    if unsafe { GetForegroundWindow() } != hwnd {
        // Windows refused the focus change; the keys would go to the game.
        finish(hwnd, TypingDone::Cancel, false);
        return;
    }
    redraw(hwnd);
}

/// Close the text box, give focus back and report how it ended.
fn finish(hwnd: HWND, how: TypingDone, give_back_focus: bool) {
    let open = STATE.with(|cell| cell.borrow_mut().as_mut().and_then(|st| st.open.take()));
    let Some(open) = open else { return };
    set_interactive(hwnd, false);
    if give_back_focus && !open.previous.is_invalid() {
        unsafe {
            let _ = SetForegroundWindow(open.previous);
        }
    }
    (open.done)(how);
    redraw(hwnd);
}

fn typing_key(hwnd: HWND, key: TypingKey) {
    let outcome = STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let open = guard.as_mut()?.open.as_mut()?;
        Some(open.typing.key(key))
    });
    match outcome {
        Some(Some(done)) => finish(hwnd, done, true),
        Some(None) => redraw(hwnd),
        None => {}
    }
}

fn typing_char(hwnd: HWND, unit: u16) {
    let ch = STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let open = guard.as_mut()?.open.as_mut()?;
        if (0xD800..0xDC00).contains(&unit) {
            open.high_surrogate = Some(unit);
            return None;
        }
        let units: Vec<u16> = match open.high_surrogate.take() {
            Some(hi) => vec![hi, unit],
            None => vec![unit],
        };
        char::decode_utf16(units).next()?.ok()
    });
    // Enter, Tab, Backspace and Esc also arrive here as control characters;
    // the text box ignores those (they were handled as WM_KEYDOWN).
    if let Some(c) = ch.filter(|c| !c.is_control()) {
        typing_key(hwnd, TypingKey::Char(c));
    }
}

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Draw the view into a per-pixel-alpha bitmap and give it to the window.
unsafe fn paint(
    hwnd: HWND,
    options: Options,
    p: &Painter,
    view: &View,
    typing: Option<&Typing>,
) -> windows::core::Result<()> {
    unsafe {
        let s = p.scale;
        let (w, h) = size_for(view, typing.is_some(), s);

        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let _ = GetMonitorInfoW(mon, &mut mi);
        let r = mi.rcWork;
        let (x, y) = options.place((r.left, r.top, r.right, r.bottom), w, h, s);

        let dc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(e);
            }
        };
        let old = SelectObject(dc, HGDIOBJ(bmp.0));

        let result = (|| -> windows::core::Result<()> {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let rt: ID2D1DCRenderTarget = p.d2d.CreateDCRenderTarget(&props)?;
            let bounds = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            rt.BindDC(dc, &bounds)?;
            let brush = |c: D2D1_COLOR_F| -> windows::core::Result<ID2D1SolidColorBrush> {
                rt.CreateSolidColorBrush(&c, None)
            };
            let bg = brush(color(0.04, 0.06, 0.09, 0.72))?;
            let dim = brush(color(0.70, 0.75, 0.80, 0.9))?;
            let text = brush(color(0.88, 0.90, 0.92, 1.0))?;
            let lit = brush(color(0.30, 0.95, 0.50, 1.0))?;
            let lit_bg = brush(color(0.30, 0.95, 0.50, 0.16))?;
            let idle = brush(color(0.50, 0.55, 0.60, 0.8))?;
            let field_bg = brush(color(0.0, 0.0, 0.0, 0.55))?;

            let (wf, hf) = (w as f32, h as f32);
            let pad = metrics::PAD * s;
            let row_h = metrics::ROW * s;
            rt.BeginDraw();
            rt.Clear(Some(&color(0.0, 0.0, 0.0, 0.0)));
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rect(0.0, 0.0, wf, hf),
                    radiusX: 8.0 * s,
                    radiusY: 8.0 * s,
                },
                &bg,
            );
            rt.DrawText(
                &wide(&view.title),
                &p.title,
                &rect(pad + 4.0 * s, pad, wf - pad, pad + metrics::HEADER * s),
                &dim,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );

            let (rows, more) = visible_rows(view);
            let mut top = pad + metrics::HEADER * s;
            if rows.is_empty() {
                rt.DrawText(
                    &wide("Nobody here yet"),
                    &p.title,
                    &rect(pad + 4.0 * s, top, wf - pad, top + row_h),
                    &dim,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            for row in rows {
                if row.speaking {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: rect(pad, top + 1.0 * s, wf - pad, top + row_h - 1.0 * s),
                            radiusX: 4.0 * s,
                            radiusY: 4.0 * s,
                        },
                        &lit_bg,
                    );
                }
                let cy = top + row_h / 2.0;
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: windows_numerics::Vector2 {
                            x: pad + 12.0 * s,
                            y: cy,
                        },
                        radiusX: 4.5 * s,
                        radiusY: 4.5 * s,
                    },
                    if row.speaking { &lit } else { &idle },
                );
                let label = match (row.is_me, row.away) {
                    (true, true) => format!("{} (you, away)", row.name),
                    (true, false) => format!("{} (you)", row.name),
                    (false, true) => format!("{} (away)", row.name),
                    (false, false) => row.name.clone(),
                };
                rt.DrawText(
                    &wide(&label),
                    &p.name,
                    &rect(pad + 24.0 * s, top, wf - pad - 4.0 * s, top + row_h),
                    if row.speaking {
                        &lit
                    } else if row.away {
                        &dim
                    } else {
                        &text
                    },
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                top += row_h;
            }
            if more > 0 {
                rt.DrawText(
                    &wide(&format!("+{more} more")),
                    &p.title,
                    &rect(pad + 24.0 * s, top, wf - pad, top + row_h),
                    &dim,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            // Below the roster, as size_for counts it.
            let lines = rows.len().max(1) + usize::from(more > 0);
            let mut top = pad + metrics::HEADER * s + row_h * lines as f32;
            let chat = chat_lines(view);
            if !chat.is_empty() {
                top += metrics::GAP * s;
                rt.FillRectangle(&rect(pad, top - 3.0 * s, wf - pad, top - 2.0 * s), &idle);
                let chat_h = metrics::CHAT_ROW * s;
                for line in chat {
                    rt.DrawText(
                        &wide(&line),
                        &p.title,
                        &rect(pad + 4.0 * s, top, wf - pad, top + chat_h),
                        &text,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                    top += chat_h;
                }
            }
            if let Some(t) = typing {
                top += metrics::GAP * s;
                let box_h = metrics::TYPE_ROW * s;
                let field = rect(pad, top + 1.0 * s, wf - pad, top + box_h - 1.0 * s);
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: field,
                        radiusX: 4.0 * s,
                        radiusY: 4.0 * s,
                    },
                    &field_bg,
                );
                rt.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: field,
                        radiusX: 4.0 * s,
                        radiusY: 4.0 * s,
                    },
                    &lit,
                    1.0 * s,
                    None,
                );
                rt.DrawText(
                    &wide(&t.line()),
                    &p.title,
                    &rect(pad + 6.0 * s, top, wf - pad - 4.0 * s, top + box_h),
                    &text,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                top += box_h;
                rt.DrawText(
                    &wide(t.hint()),
                    &p.title,
                    &rect(pad + 4.0 * s, top, wf - pad, top + metrics::CHAT_ROW * s),
                    &dim,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            rt.EndDraw(None, None)?;

            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: crate::alpha(options.opacity),
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                None,
                Some(&POINT { x, y }),
                Some(&SIZE { cx: w, cy: h }),
                Some(dc),
                Some(&POINT { x: 0, y: 0 }),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        })();

        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        result
    }
}
