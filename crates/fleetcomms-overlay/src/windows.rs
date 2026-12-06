//! The Windows overlay window.

use crate::{Options, View, chat_lines, metrics, size_for, visible_rows};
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
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_TOPMOST,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_TIMER,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const WM_REDRAW: u32 = WM_APP + 1;
const TOPMOST_TIMER: usize = 1;

pub struct Window {
    hwnd: usize,
    pending: Arc<Mutex<Option<View>>>,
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
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let shared = pending.clone();
        let thread = std::thread::Builder::new()
            .name("fleetcomms-overlay".into())
            .spawn(move || run(options, shared, tx))?;
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Window {
                hwnd,
                pending,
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
    painter: Painter,
    shown: bool,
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
                    painter,
                    shown: false,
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
        let Some(view) = st.pending.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        if unsafe { paint(hwnd, st.options, &st.painter, &view) }.is_ok() && !st.shown {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            st.shown = true;
        }
    });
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
) -> windows::core::Result<()> {
    unsafe {
        let s = p.scale;
        let (w, h) = size_for(view, s);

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
                let label = if row.is_me {
                    format!("{} (you)", row.name)
                } else {
                    row.name.clone()
                };
                rt.DrawText(
                    &wide(&label),
                    &p.name,
                    &rect(pad + 24.0 * s, top, wf - pad - 4.0 * s, top + row_h),
                    if row.speaking { &lit } else { &text },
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
            if more > 0 {
                top += row_h;
            }
            let chat = chat_lines(view);
            if !chat.is_empty() {
                if rows.is_empty() && more == 0 {
                    top += row_h; // the "Nobody here yet" line
                }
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
