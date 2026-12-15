//! Transparent, click-through, capture-excluded floating status pill overlay.
//!
//! Uses `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! plus `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so the AI model
//! never sees Freefall's own UI in WGC screen captures, and user mouse clicks pass
//! straight through to underlying windows.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, Ellipse, FONT_CHARSET,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_SEMIBOLD, GetDC, PS_SOLID, ReleaseDC, RoundRect,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, PostMessageW,
    PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SetWindowDisplayAffinity,
    ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE,
    WM_DESTROY, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows::core::PCWSTR;

const PILL_W: i32 = 460;
const PILL_H: i32 = 56;
const WM_OVERLAY_UPDATE: u32 = WM_APP + 1;
const WM_OVERLAY_VISIBLE: u32 = WM_APP + 2;

/// Status accent color for the floating pill's indicator dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillTone {
    Idle,
    Listening,
    Working,
    Speaking,
    Error,
}

impl PillTone {
    fn rgb(self) -> (u8, u8, u8) {
        match self {
            PillTone::Idle => (138, 180, 248),      // soft blue
            PillTone::Listening => (52, 211, 153),  // emerald green
            PillTone::Working => (251, 191, 36),    // amber
            PillTone::Speaking => (167, 139, 250),  // violet
            PillTone::Error => (248, 113, 113),     // coral red
        }
    }
}

#[derive(Clone)]
struct PillState {
    tone: PillTone,
    title: String,
    detail: String,
}

/// Thread-safe handle to the transparent floating status pill.
pub struct Overlay {
    hwnd: isize,
    state: Arc<Mutex<PillState>>,
    thread: Option<JoinHandle<()>>,
}

impl Overlay {
    pub fn start(title: &str, detail: &str) -> Result<Self, String> {
        let state = Arc::new(Mutex::new(PillState {
            tone: PillTone::Idle,
            title: title.to_string(),
            detail: detail.to_string(),
        }));
        let state_bg = state.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

        let thread = std::thread::Builder::new()
            .name("freefall-overlay".into())
            .spawn(move || overlay_thread(state_bg, ready_tx))
            .map_err(|e| format!("overlay thread: {e}"))?;

        let hwnd = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "overlay window did not start")??;

        Ok(Self {
            hwnd,
            state,
            thread: Some(thread),
        })
    }

    pub fn set_status(&self, tone: PillTone, title: &str, detail: &str) {
        if let Ok(mut g) = self.state.lock() {
            g.tone = tone;
            g.title = title.to_string();
            g.detail = detail.to_string();
        }
        // SAFETY: posting custom message to our live overlay window.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_OVERLAY_UPDATE, WPARAM(0), LPARAM(0));
        }
    }

    pub fn set_visible(&self, visible: bool) {
        // SAFETY: posting custom message to our live overlay window.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_OVERLAY_VISIBLE,
                WPARAM(usize::from(visible)),
                LPARAM(0),
            );
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            // SAFETY: asks the overlay thread to destroy its window and exit the loop.
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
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

fn overlay_thread(state: Arc<Mutex<PillState>>, ready: Sender<Result<isize, String>>) {
    // SAFETY: Win32 window creation and message pump run exclusively on this thread.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class_name = to_wide("FreefallOverlayPillWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let x = ((screen_w - PILL_W) / 2).max(0);
        let y = (screen_h - PILL_H - 68).max(0);

        let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = match CreateWindowExW(
            ex,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(to_wide("Freefall Overlay").as_ptr()),
            WS_POPUP,
            x,
            y,
            PILL_W,
            PILL_H,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("CreateWindowExW: {e}")));
                return;
            }
        };

        // Exclude this overlay from Windows.Graphics.Capture so models never see it.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        if let Ok(s) = state.lock() {
            paint_pill(hwnd, x, y, &s);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            match msg.message {
                WM_OVERLAY_UPDATE => {
                    if let Ok(s) = state.lock() {
                        paint_pill(hwnd, x, y, &s);
                    }
                }
                WM_OVERLAY_VISIBLE => {
                    let cmd = if msg.wParam.0 != 0 { SW_SHOWNOACTIVATE } else { SW_HIDE };
                    let _ = ShowWindow(hwnd, cmd);
                }
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

/// Render a premultiplied 32-bit BGRA rounded dark translucent pill and push it
/// via `UpdateLayeredWindow`.
unsafe fn paint_pill(hwnd: HWND, x: i32, y: i32, state: &PillState) {
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: PILL_W,
                biHeight: -PILL_H, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        let old_bmp = SelectObject(mem_dc, hbmp.into());

        // Clear to fully transparent.
        let total = (PILL_W * PILL_H) as usize;
        let pixels = std::slice::from_raw_parts_mut(bits_ptr as *mut u32, total);
        pixels.fill(0);

        // Draw dark rounded pill background (GDI leaves alpha=0; we fix alpha below).
        let bg_brush = CreateSolidBrush(COLORREF(0x0024_1D1A)); // dark slate BGR
        let border_pen = CreatePen(PS_SOLID, 1, COLORREF(0x0052_463E));
        let old_brush = SelectObject(mem_dc, bg_brush.into());
        let old_pen = SelectObject(mem_dc, border_pen.into());
        let _ = RoundRect(mem_dc, 1, 1, PILL_W - 1, PILL_H - 1, 28, 28);

        // Draw accent indicator dot.
        let (r, g, b) = state.tone.rgb();
        let dot_color = COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32);
        let dot_brush = CreateSolidBrush(dot_color);
        let dot_pen = CreatePen(PS_SOLID, 1, dot_color);
        SelectObject(mem_dc, dot_brush.into());
        SelectObject(mem_dc, dot_pen.into());
        let _ = Ellipse(mem_dc, 18, 22, 30, 34);

        // Draw title + detail text.
        let _ = SetBkMode(mem_dc, TRANSPARENT);
        let font = CreateFontW(
            -15,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(5), // CLEARTYPE_QUALITY
            0,
            PCWSTR(to_wide("Segoe UI").as_ptr()),
        );
        let old_font = SelectObject(mem_dc, font.into());
        let _ = SetTextColor(mem_dc, COLORREF(0x00FA_F8F5));

        let mut text = if state.detail.is_empty() {
            state.title.clone()
        } else {
            format!("{}  ·  {}", state.title, state.detail)
        };
        if text.len() > 72 {
            text.truncate(72);
        }
        let mut wide = to_wide(&text);
        let mut rect = RECT {
            left: 42,
            top: 4,
            right: PILL_W - 18,
            bottom: PILL_H - 4,
        };
        let wide_len = wide.len().saturating_sub(1);
        let _ = DrawTextW(
            mem_dc,
            &mut wide[..wide_len],
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        // Fix GDI's zeroed alpha channel on non-empty pixels (premultiplied alpha 0xDE ~ 87%).
        for px in pixels.iter_mut() {
            if *px != 0 {
                let pb = (*px & 0xFF) as u32;
                let pg = ((*px >> 8) & 0xFF) as u32;
                let pr = ((*px >> 16) & 0xFF) as u32;
                let a: u32 = 228;
                let r_p = (pr * a) / 255;
                let g_p = (pg * a) / 255;
                let b_p = (pb * a) / 255;
                *px = (a << 24) | (r_p << 16) | (g_p << 8) | b_p;
            }
        }

        let dst = POINT { x, y };
        let sz = SIZE {
            cx: PILL_W,
            cy: PILL_H,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst),
            Some(&sz),
            Some(mem_dc),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old_font);
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_brush);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(font.into());
        let _ = DeleteObject(dot_pen.into());
        let _ = DeleteObject(dot_brush.into());
        let _ = DeleteObject(border_pen.into());
        let _ = DeleteObject(bg_brush.into());
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}
