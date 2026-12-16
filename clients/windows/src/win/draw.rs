//! Full-screen click-through Screen Draw & Ink Overlay for Guide mode and `ink.draw`.
//!
//! Renders circles, highlight boxes, arrows, numbered step badges, labels, and
//! floating answer cards with `WDA_EXCLUDEFROMCAPTURE` (invisible to AI screenshots)
//! and `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` (clicks pass right through).
//! Sleeps at 0% CPU (`SW_HIDE` + blocking `GetMessageW`) whenever no marks are active.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_BOLD, FW_SEMIBOLD, GetDC, HBITMAP, HDC, HFONT, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const WM_DRAW_EVENT: u32 = WM_APP + 20;

#[derive(Clone, Debug)]
pub enum DrawShape {
    Circle {
        x: f32,
        y: f32,
        r: f32,
        label: Option<String>,
    },
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        label: Option<String>,
    },
    Arrow {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        label: Option<String>,
    },
    Step {
        num: u32,
        x: f32,
        y: f32,
        label: Option<String>,
    },
    Label {
        x: f32,
        y: f32,
        text: String,
    },
    Answer {
        text: String,
    },
}

#[derive(Clone)]
struct DrawItem {
    shape: DrawShape,
    color: (f32, f32, f32),
    created: Instant,
    ttl_secs: f32,
}

enum DrawCmd {
    Add(DrawItem),
    Clear,
}

struct DrawShared {
    pending: Vec<DrawCmd>,
}

struct DrawHandle {
    hwnd: isize,
    shared: Arc<Mutex<DrawShared>>,
    _thread: Option<JoinHandle<()>>,
}

static GLOBAL_DRAW: OnceLock<Mutex<Option<DrawHandle>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<DrawHandle>> {
    GLOBAL_DRAW.get_or_init(|| Mutex::new(None))
}

pub fn start() {
    let Ok(mut guard) = slot().lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    let shared = Arc::new(Mutex::new(DrawShared { pending: Vec::new() }));
    let shared_bg = shared.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
    let Ok(thread) = std::thread::Builder::new()
        .name("freefall-draw".into())
        .spawn(move || draw_thread(shared_bg, ready_tx))
    else {
        return;
    };
    if let Ok(Ok(hwnd)) = ready_rx.recv_timeout(Duration::from_secs(3)) {
        *guard = Some(DrawHandle {
            hwnd,
            shared,
            _thread: Some(thread),
        });
    }
}

pub fn stop() {
    let handle = slot().lock().ok().and_then(|mut g| g.take());
    if let Some(mut h) = handle {
        if h.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = h._thread.take() {
            let _ = t.join();
        }
    }
}

pub fn clear() {
    post_cmd(DrawCmd::Clear);
}

pub fn add_shape(shape: DrawShape, color_hex: Option<&str>, ttl_ms: u64) {
    let color = parse_color(color_hex.unwrap_or("#0A84FF"));
    let ttl_secs = (ttl_ms.clamp(600, 15_000) as f32) / 1000.0;
    post_cmd(DrawCmd::Add(DrawItem {
        shape,
        color,
        created: Instant::now(),
        ttl_secs,
    }));
}

/// Parse a Freefall draw command line (already mapped to screen coordinates) and push it to the overlay.
pub fn handle_draw_line(line: &str, scale_x: f32, scale_y: f32, off_x: f32, off_y: f32) -> bool {
    let trimmed = line.trim();
    if trimmed.eq_ignore_ascii_case("clear") || trimmed.starts_with("erase ") {
        clear();
        return true;
    }
    let parts = tokenize(trimmed);
    if parts.is_empty() {
        return false;
    }
    let verb = parts[0].to_lowercase();
    let mx = |v: f32| off_x + v * scale_x;
    let my = |v: f32| off_y + v * scale_y;
    let ms = |v: f32| v * ((scale_x + scale_y) * 0.5);
    let num = |i: usize| parts.get(i).and_then(|s| s.parse::<f32>().ok());
    let quoted_tail = |start: usize| -> Option<String> {
        parts
            .get(start..)
            .and_then(|sl| sl.iter().find(|s| !s.starts_with("color=") && !s.starts_with('@') && *s != "keep"))
            .cloned()
    };
    let color = parts
        .iter()
        .find_map(|s| s.strip_prefix("color="))
        .unwrap_or("#0A84FF");
    let ttl = if parts.iter().any(|s| s == "keep") { 12_000 } else { 5_500 };

    match verb.as_str() {
        "circle" => {
            if let (Some(x), Some(y)) = (num(1), num(2)) {
                let r = num(3).unwrap_or(28.0);
                add_shape(
                    DrawShape::Circle {
                        x: mx(x),
                        y: my(y),
                        r: ms(r).clamp(12.0, 240.0),
                        label: quoted_tail(4),
                    },
                    Some(color),
                    ttl,
                );
                return true;
            }
        }
        "box" | "highlight" | "rect" => {
            if let (Some(x), Some(y), Some(w), Some(h)) = (num(1), num(2), num(3), num(4)) {
                add_shape(
                    DrawShape::Rect {
                        x: mx(x),
                        y: my(y),
                        w: (w * scale_x).max(12.0),
                        h: (h * scale_y).max(12.0),
                        label: quoted_tail(5),
                    },
                    Some(color),
                    ttl,
                );
                return true;
            }
        }
        "arrow" | "line" => {
            if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (num(1), num(2), num(3), num(4)) {
                add_shape(
                    DrawShape::Arrow {
                        x1: mx(x1),
                        y1: my(y1),
                        x2: mx(x2),
                        y2: my(y2),
                        label: quoted_tail(5),
                    },
                    Some(color),
                    ttl,
                );
                return true;
            }
        }
        "step" => {
            if let (Some(k), Some(x), Some(y)) = (num(1), num(2), num(3)) {
                add_shape(
                    DrawShape::Step {
                        num: (k.round() as u32).clamp(1, 99),
                        x: mx(x),
                        y: my(y),
                        label: quoted_tail(4),
                    },
                    Some(color),
                    ttl,
                );
                return true;
            }
        }
        "label" | "text" | "card" => {
            if let (Some(x), Some(y), Some(text)) = (num(1), num(2), quoted_tail(3)) {
                add_shape(DrawShape::Label { x: mx(x), y: my(y), text }, Some(color), ttl);
                return true;
            }
        }
        "answer" => {
            if let Some(text) = quoted_tail(1) {
                add_shape(DrawShape::Answer { text }, Some(color), 9_000);
                return true;
            }
        }
        _ => {}
    }
    false
}

fn tokenize(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quote {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(if n == 'n' { '\n' } else { n });
                }
            } else if c == '"' {
                in_quote = false;
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            in_quote = true;
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_color(s: &str) -> (f32, f32, f32) {
    match s.trim().to_lowercase().as_str() {
        "red" => (255.0, 69.0, 58.0),
        "orange" => (255.0, 159.0, 10.0),
        "yellow" => (255.0, 214.0, 10.0),
        "green" => (48.0, 209.0, 88.0),
        "purple" => (191.0, 90.0, 242.0),
        "cyan" | "teal" => (100.0, 210.0, 255.0),
        "white" => (245.0, 248.0, 255.0),
        hex if hex.starts_with('#') && hex.len() >= 7 => {
            let r = u8::from_str_radix(&hex[1..3], 16).unwrap_or(10) as f32;
            let g = u8::from_str_radix(&hex[3..5], 16).unwrap_or(132) as f32;
            let b = u8::from_str_radix(&hex[5..7], 16).unwrap_or(255) as f32;
            (r, g, b)
        }
        _ => (10.0, 132.0, 255.0),
    }
}

fn post_cmd(cmd: DrawCmd) {
    let Ok(guard) = slot().lock() else {
        return;
    };
    let Some(h) = guard.as_ref() else {
        return;
    };
    if let Ok(mut s) = h.shared.lock() {
        if s.pending.len() < 64 {
            s.pending.push(cmd);
        }
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(h.hwnd as *mut _)), WM_DRAW_EVENT, WPARAM(0), LPARAM(0));
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct DrawSurface {
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    screen_dc: HDC,
    mem_dc: HDC,
    bmp: HBITMAP,
    pixels: *mut u32,
    text_dc: HDC,
    text_bmp: HBITMAP,
    text_pixels: *mut u32,
    font_label: HFONT,
    font_step: HFONT,
}

impl DrawSurface {
    unsafe fn new(ox: i32, oy: i32, w: i32, h: i32) -> Result<Self, String> {
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let text_dc = CreateCompatibleDC(Some(screen_dc));
            let (bmp, pixels) = create_dib(mem_dc, w, h)?;
            let (text_bmp, text_pixels) = create_dib(text_dc, w, h)?;
            SelectObject(mem_dc, bmp.into());
            SelectObject(text_dc, text_bmp.into());
            SetBkMode(text_dc, TRANSPARENT);
            SetTextColor(text_dc, COLORREF(0x00FF_FFFF));
            let face = to_wide("Segoe UI");
            let mut face_buf = [0u16; 32];
            for (i, &c) in face.iter().take(31).enumerate() {
                face_buf[i] = c;
            }
            let font_label = CreateFontW(
                -14,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                FONT_CHARSET(1),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(4),
                0,
                PCWSTR(face_buf.as_ptr()),
            );
            let font_step = CreateFontW(
                -15,
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                FONT_CHARSET(1),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(4),
                0,
                PCWSTR(face_buf.as_ptr()),
            );
            Ok(Self {
                ox,
                oy,
                w,
                h,
                screen_dc,
                mem_dc,
                bmp,
                pixels,
                text_dc,
                text_bmp,
                text_pixels,
                font_label,
                font_step,
            })
        }
    }
}

unsafe fn create_dib(dc: HDC, w: i32, h: i32) -> Result<(HBITMAP, *mut u32), String> {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("draw CreateDIBSection: {e}"))?;
        if bits.is_null() {
            return Err("draw DIB null".into());
        }
        Ok((bmp, bits as *mut u32))
    }
}

impl Drop for DrawSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font_label.into());
            let _ = DeleteObject(self.font_step.into());
            let _ = DeleteObject(self.text_bmp.into());
            let _ = DeleteDC(self.text_dc);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

fn draw_thread(shared: Arc<Mutex<DrawShared>>, ready: Sender<Result<isize, String>>) {
    unsafe {
        let ox = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let oy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).clamp(640, 7680);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).clamp(480, 4320);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls_name = to_wide("FreefallScreenDrawOverlay");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = match CreateWindowExW(
            ex_style,
            PCWSTR(cls_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            ox,
            oy,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("draw CreateWindowExW: {e}")));
                return;
            }
        };
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let surface = match DrawSurface::new(ox, oy, w, h) {
            Ok(s) => s,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut items: Vec<DrawItem> = Vec::new();
        let mut visible = false;
        let mut msg = MSG::default();

        loop {
            let now = Instant::now();
            items.retain(|it| now.duration_since(it.created).as_secs_f32() < it.ttl_secs);
            if !items.is_empty() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return;
                    }
                    if msg.message == WM_DRAW_EVENT {
                        drain_cmds(&shared, &mut items);
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                drain_cmds(&shared, &mut items);
                if items.is_empty() {
                    if visible {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                        visible = false;
                    }
                    continue;
                }
                if !visible {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    visible = true;
                }
                paint_all(hwnd, &surface, &items);
                let _ = DwmFlush();
            } else {
                if visible {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    visible = false;
                }
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break;
                }
                if msg.message == WM_DRAW_EVENT {
                    drain_cmds(&shared, &mut items);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn drain_cmds(shared: &Arc<Mutex<DrawShared>>, items: &mut Vec<DrawItem>) {
    if let Ok(mut guard) = shared.lock() {
        for cmd in guard.pending.drain(..) {
            match cmd {
                DrawCmd::Clear => items.clear(),
                DrawCmd::Add(it) => {
                    if items.len() >= 16 {
                        items.remove(0);
                    }
                    items.push(it);
                }
            }
        }
    }
}

#[inline]
fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp01((x - e0) / (e1 - e0));
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn dist_seg(px: f32, py: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let vx = x2 - x1;
    let vy = y2 - y1;
    let l2 = vx * vx + vy * vy;
    if l2 < 1e-4 {
        return ((px - x1).powi(2) + (py - y1).powi(2)).sqrt();
    }
    let t = (((px - x1) * vx + (py - y1) * vy) / l2).clamp(0.0, 1.0);
    let proj_x = x1 + t * vx;
    let proj_y = y1 + t * vy;
    ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt()
}

#[inline]
fn blend_px(dst: &mut u32, sr: f32, sg: f32, sb: f32, sa: f32) {
    let sa = clamp01(sa);
    if sa <= 0.002 {
        return;
    }
    let cur = *dst;
    let da = ((cur >> 24) & 0xFF) as f32 / 255.0;
    let dr = ((cur >> 16) & 0xFF) as f32;
    let dg = ((cur >> 8) & 0xFF) as f32;
    let db = (cur & 0xFF) as f32;
    let inv = 1.0 - sa;
    let out_a = sa + da * inv;
    let out_r = (sr * sa + dr * inv).clamp(0.0, 255.0);
    let out_g = (sg * sa + dg * inv).clamp(0.0, 255.0);
    let out_b = (sb * sa + db * inv).clamp(0.0, 255.0);
    let a8 = (out_a * 255.0 + 0.5) as u32;
    let r8 = (out_r + 0.5) as u32;
    let g8 = (out_g + 0.5) as u32;
    let b8 = (out_b + 0.5) as u32;
    *dst = (a8 << 24) | (r8.min(a8) << 16) | (g8.min(a8) << 8) | b8.min(a8);
}

unsafe fn draw_pill_label(
    surface: &DrawSurface,
    pixels: &mut [u32],
    x: f32,
    y: f32,
    text: &str,
    accent: (f32, f32, f32),
    alpha: f32,
    multiline: bool,
) {
    if text.is_empty() || alpha <= 0.01 {
        return;
    }
    let pw = if multiline {
        360.0f32.min(surface.w as f32 - 48.0)
    } else {
        (text.chars().count() as f32 * 13.0 + 28.0).clamp(72.0, 320.0)
    };
    let ph = if multiline {
        let lines = (text.chars().count() as f32 / 22.0).ceil().clamp(2.0, 8.0);
        lines * 22.0 + 24.0
    } else {
        30.0
    };
    let bx = x.clamp(16.0, (surface.w as f32 - pw - 16.0).max(16.0));
    let by = y.clamp(16.0, (surface.h as f32 - ph - 16.0).max(16.0));
    let x0 = (bx - 8.0).max(0.0) as i32;
    let y0 = (by - 8.0).max(0.0) as i32;
    let x1 = (bx + pw + 8.0).min(surface.w as f32) as i32;
    let y1 = (by + ph + 8.0).min(surface.h as f32) as i32;

    // Clear text region and draw white text mask
    unsafe {
        let tbuf = std::slice::from_raw_parts_mut(surface.text_pixels, (surface.w * surface.h) as usize);
        for py in y0..y1 {
            let row = (py * surface.w) as usize;
            tbuf[row + x0 as usize..row + x1 as usize].fill(0);
        }
        SelectObject(surface.text_dc, surface.font_label.into());
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: bx as i32 + 12,
            top: by as i32 + if multiline { 10 } else { 0 },
            right: (bx + pw) as i32 - 12,
            bottom: (by + ph) as i32 - if multiline { 10 } else { 0 },
        };
        let flags = if multiline {
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX
        } else {
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
        };
        let _ = DrawTextW(surface.text_dc, &mut wide, &mut rc, flags);

        let cx = bx + pw * 0.5;
        let cy = by + ph * 0.5;
        let rad = if multiline { 14.0 } else { 15.0 };
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let row = (py * surface.w) as usize;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let sd = sd_rounded_box(fx - cx, fy - cy, pw * 0.5, ph * 0.5, rad);
                if sd < 7.0 {
                    let dst = &mut pixels[row + px as usize];
                    if sd > 0.0 {
                        let sh = (1.0 - sd / 7.0).powi(2) * 0.34 * alpha;
                        blend_px(dst, 0.0, 0.0, 0.0, sh);
                    }
                    let bg_a = (1.0 - smoothstep(-0.7, 0.7, sd)) * 0.88 * alpha;
                    if bg_a > 0.002 {
                        blend_px(dst, 18.0, 22.0, 30.0, bg_a);
                        let rim = (1.0 - smoothstep(0.0, 1.4, (sd + 0.6).abs())) * 0.55 * alpha;
                        blend_px(dst, accent.0 * 0.5 + 128.0, accent.1 * 0.5 + 128.0, accent.2 * 0.5 + 128.0, rim);
                    }
                    let mask = (tbuf[row + px as usize] & 0xFF) as f32 / 255.0;
                    if mask > 0.01 && sd < 0.0 {
                        blend_px(dst, 246.0, 249.0, 255.0, mask * 0.96 * alpha);
                    }
                }
            }
        }
    }
}

unsafe fn paint_all(hwnd: HWND, surface: &DrawSurface, items: &[DrawItem]) {
    let now = Instant::now();
    let total = (surface.w * surface.h) as usize;
    let pixels = unsafe { std::slice::from_raw_parts_mut(surface.pixels, total) };
    pixels.fill(0);

    for it in items {
        let age = now.duration_since(it.created).as_secs_f32();
        let fade_in = smoothstep(0.0, 0.16, age);
        let fade_out = 1.0 - smoothstep(it.ttl_secs - 0.55, it.ttl_secs, age);
        let alpha = clamp01(fade_in * fade_out);
        if alpha <= 0.01 {
            continue;
        }
        let (cr, cg, cb) = it.color;
        let ox = surface.ox as f32;
        let oy = surface.oy as f32;

        match &it.shape {
            DrawShape::Circle { x, y, r, label } => {
                let lx = *x - ox;
                let ly = *y - oy;
                let x0 = (lx - *r - 12.0).max(0.0) as i32;
                let y0 = (ly - *r - 12.0).max(0.0) as i32;
                let x1 = (lx + *r + 12.0).min(surface.w as f32) as i32;
                let y1 = (ly + *r + 12.0).min(surface.h as f32) as i32;
                let pop = 0.85 + 0.15 * fade_in;
                let rad = *r * pop;
                for py in y0..y1 {
                    let fy = py as f32 + 0.5;
                    let row = (py * surface.w) as usize;
                    for px in x0..x1 {
                        let fx = px as f32 + 0.5;
                        let d = ((fx - lx).powi(2) + (fy - ly).powi(2)).sqrt();
                        let ring = 1.0 - smoothstep(1.6, 3.6, (d - rad).abs());
                        let glow = (1.0 - smoothstep(0.0, 10.0, (d - rad).abs())) * 0.25;
                        let fill = if d < rad { 0.10 } else { 0.0 };
                        let a = (ring * 0.92 + glow + fill) * alpha;
                        if a > 0.002 {
                            blend_px(&mut pixels[row + px as usize], cr, cg, cb, a);
                        }
                    }
                }
                if let Some(txt) = label {
                    unsafe { draw_pill_label(surface, pixels, lx + *r + 10.0, ly - 15.0, txt, it.color, alpha, false) };
                }
            }
            DrawShape::Rect { x, y, w, h, label } => {
                let lx = *x - ox;
                let ly = *y - oy;
                let x0 = (lx - 10.0).max(0.0) as i32;
                let y0 = (ly - 10.0).max(0.0) as i32;
                let x1 = (lx + *w + 10.0).min(surface.w as f32) as i32;
                let y1 = (ly + *h + 10.0).min(surface.h as f32) as i32;
                let cx = lx + *w * 0.5;
                let cy = ly + *h * 0.5;
                let corner = 10.0f32.min(*w * 0.3).min(*h * 0.3);
                for py in y0..y1 {
                    let fy = py as f32 + 0.5;
                    let row = (py * surface.w) as usize;
                    for px in x0..x1 {
                        let fx = px as f32 + 0.5;
                        let sd = sd_rounded_box(fx - cx, fy - cy, *w * 0.5, *h * 0.5, corner);
                        let ring = 1.0 - smoothstep(1.3, 3.0, sd.abs());
                        let fill = if sd < 0.0 { 0.10 } else { 0.0 };
                        let glow = (1.0 - smoothstep(0.0, 8.0, sd.abs())) * 0.22;
                        let a = (ring * 0.92 + glow + fill) * alpha;
                        if a > 0.002 {
                            blend_px(&mut pixels[row + px as usize], cr, cg, cb, a);
                        }
                    }
                }
                if let Some(txt) = label {
                    unsafe { draw_pill_label(surface, pixels, lx, ly - 36.0, txt, it.color, alpha, false) };
                }
            }
            DrawShape::Arrow { x1, y1, x2, y2, label } => {
                let lx1 = *x1 - ox;
                let ly1 = *y1 - oy;
                let lx2 = *x2 - ox;
                let ly2 = *y2 - oy;
                let min_x = lx1.min(lx2) - 24.0;
                let min_y = ly1.min(ly2) - 24.0;
                let max_x = lx1.max(lx2) + 24.0;
                let max_y = ly1.max(ly2) + 24.0;
                let dx = lx2 - lx1;
                let dy = ly2 - ly1;
                let len = (dx * dx + dy * dy).sqrt().max(1.0);
                let ux = dx / len;
                let uy = dy / len;
                let head_len = 16.0;
                let ax1 = lx2 - ux * head_len - uy * 9.0;
                let ay1 = ly2 - uy * head_len + ux * 9.0;
                let ax2 = lx2 - ux * head_len + uy * 9.0;
                let ay2 = ly2 - uy * head_len - ux * 9.0;
                let ix0 = min_x.max(0.0) as i32;
                let iy0 = min_y.max(0.0) as i32;
                let ix1 = max_x.min(surface.w as f32) as i32;
                let iy1 = max_y.min(surface.h as f32) as i32;
                for py in iy0..iy1 {
                    let fy = py as f32 + 0.5;
                    let row = (py * surface.w) as usize;
                    for px in ix0..ix1 {
                        let fx = px as f32 + 0.5;
                        let d_shaft = dist_seg(fx, fy, lx1, ly1, lx2, ly2);
                        let d_h1 = dist_seg(fx, fy, lx2, ly2, ax1, ay1);
                        let d_h2 = dist_seg(fx, fy, lx2, ly2, ax2, ay2);
                        let d = d_shaft.min(d_h1).min(d_h2);
                        let stroke = 1.0 - smoothstep(1.8, 3.6, d);
                        let glow = (1.0 - smoothstep(1.8, 9.0, d)) * 0.28;
                        let a = (stroke * 0.95 + glow) * alpha;
                        if a > 0.002 {
                            blend_px(&mut pixels[row + px as usize], cr, cg, cb, a);
                        }
                    }
                }
                if let Some(txt) = label {
                    unsafe {
                        draw_pill_label(
                            surface,
                            pixels,
                            (lx1 + lx2) * 0.5 + 10.0,
                            (ly1 + ly2) * 0.5 - 15.0,
                            txt,
                            it.color,
                            alpha,
                            false,
                        )
                    };
                }
            }
            DrawShape::Step { num, x, y, label } => {
                let lx = *x - ox;
                let ly = *y - oy;
                let rad = 16.0f32;
                let x0 = (lx - rad - 8.0).max(0.0) as i32;
                let y0 = (ly - rad - 8.0).max(0.0) as i32;
                let x1 = (lx + rad + 8.0).min(surface.w as f32) as i32;
                let y1 = (ly + rad + 8.0).min(surface.h as f32) as i32;
                unsafe {
                    let tbuf = std::slice::from_raw_parts_mut(surface.text_pixels, total);
                    for py in y0..y1 {
                        let row = (py * surface.w) as usize;
                        tbuf[row + x0 as usize..row + x1 as usize].fill(0);
                    }
                    SelectObject(surface.text_dc, surface.font_step.into());
                    let num_s = num.to_string();
                    let mut wide: Vec<u16> = num_s.encode_utf16().collect();
                    let mut rc = RECT {
                        left: (lx - rad) as i32,
                        top: (ly - rad) as i32,
                        right: (lx + rad) as i32,
                        bottom: (ly + rad) as i32,
                    };
                    let _ = DrawTextW(
                        surface.text_dc,
                        &mut wide,
                        &mut rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                    for py in y0..y1 {
                        let fy = py as f32 + 0.5;
                        let row = (py * surface.w) as usize;
                        for px in x0..x1 {
                            let fx = px as f32 + 0.5;
                            let d = ((fx - lx).powi(2) + (fy - ly).powi(2)).sqrt() - rad;
                            if d < 7.0 {
                                let dst = &mut pixels[row + px as usize];
                                if d > 0.0 {
                                    blend_px(dst, cr, cg, cb, (1.0 - d / 7.0).powi(2) * 0.35 * alpha);
                                }
                                let fill = (1.0 - smoothstep(-0.7, 0.7, d)) * 0.96 * alpha;
                                if fill > 0.002 {
                                    blend_px(dst, cr, cg, cb, fill);
                                }
                                let rim = (1.0 - smoothstep(0.0, 1.4, (d + 0.5).abs())) * 0.92 * alpha;
                                blend_px(dst, 255.0, 255.0, 255.0, rim);
                                let mask = (tbuf[row + px as usize] & 0xFF) as f32 / 255.0;
                                if mask > 0.01 && d < 0.0 {
                                    blend_px(dst, 255.0, 255.0, 255.0, mask * alpha);
                                }
                            }
                        }
                    }
                }
                if let Some(txt) = label {
                    unsafe { draw_pill_label(surface, pixels, lx + rad + 10.0, ly - 15.0, txt, it.color, alpha, false) };
                }
            }
            DrawShape::Label { x, y, text } => {
                unsafe { draw_pill_label(surface, pixels, *x - ox, *y - oy, text, it.color, alpha, false) };
            }
            DrawShape::Answer { text } => {
                unsafe {
                    draw_pill_label(
                        surface,
                        pixels,
                        (-ox + 40.0).max(24.0),
                        (-oy + 86.0).max(86.0),
                        text,
                        it.color,
                        alpha,
                        true,
                    )
                };
            }
        }
    }

    let dst = POINT {
        x: surface.ox,
        y: surface.oy,
    };
    let size = SIZE {
        cx: surface.w,
        cy: surface.h,
    };
    let src = POINT { x: 0, y: 0 };
    let blend_fn = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            Some(surface.screen_dc),
            Some(&dst),
            Some(&size),
            Some(surface.mem_dc),
            Some(&src),
            COLORREF(0),
            Some(&blend_fn),
            ULW_ALPHA,
        );
    }
}
