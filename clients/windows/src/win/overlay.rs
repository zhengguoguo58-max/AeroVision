//! High-refresh-rate (DWM VSync-locked, 60–240 Hz) iOS Dynamic Island floating capsule
//! at top-center of the primary screen.
//!
//! - Uses analytical floating-point Signed Distance Field (SDF) rasterization for
//!   sub-pixel anti-aliased capsule edges, top specular glass rim, radial breathing
//!   glow halo, and smooth Siri-style waveform / thinking indicators.
//! - Uses `PeekMessageW` + `DwmFlush()` while animating for zero-jitter, monitor-native
//!   high-FPS motion, and automatically sleeps on blocking `GetMessageW` (0% CPU) once
//!   settled in Idle.
//! - Uses `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//!   plus `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so AI models never see
//!   the Dynamic Island in WGC screen captures and clicks pass straight through.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY,
    FW_SEMIBOLD, GetDC, HBITMAP, HDC, HFONT, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, GetWindowRect,
    HTCLIENT, HTTRANSPARENT, MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXSCREEN,
    SW_HIDE, SW_SHOWNOACTIVATE, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP, WM_NCHITTEST, WM_QUIT, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::PCWSTR;

// Fixed max canvas with generous padding so dramatic liquid spring overshoot & glow never clip.
const CANVAS_W: i32 = 520;
const CANVAS_H: i32 = 88;

const COMPACT_W: f32 = 156.0;
const COMPACT_H: f32 = 34.0;
const MEDIUM_W: f32 = 336.0;
const MEDIUM_H: f32 = 44.0;
const EXPANDED_W: f32 = 436.0;
const EXPANDED_H: f32 = 52.0;
const CONFIRM_W: f32 = 468.0;
const CONFIRM_H: f32 = 56.0;
const TOP_MARGIN: f32 = 12.0;
const HIDDEN_Y: f32 = -68.0;

const WM_OVERLAY_UPDATE: u32 = WM_APP + 1;
const WM_OVERLAY_VISIBLE: u32 = WM_APP + 2;

/// User click actions emitted by the interactive Dynamic Island.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAction {
    Stop,
    Confirm(bool),
}

#[derive(Default, Clone, Copy)]
struct HitRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl HitRect {
    fn contains(self, x: i32, y: i32) -> bool {
        self.x1 > self.x0 && x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

#[derive(Default)]
struct OverlayInteractive {
    stop: HitRect,
    approve: HitRect,
    cancel: HitRect,
    actions: Vec<OverlayAction>,
    confirm_tx: Option<Sender<bool>>,
}

static INTERACTIVE: OnceLock<Mutex<OverlayInteractive>> = OnceLock::new();

fn interactive() -> &'static Mutex<OverlayInteractive> {
    INTERACTIVE.get_or_init(|| Mutex::new(OverlayInteractive::default()))
}

/// Apple Dark semantic accent colors for the Dynamic Island status indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillTone {
    Idle,
    Listening,
    Working,
    Speaking,
    Confirm,
    Error,
}

impl PillTone {
    fn rgb(self) -> (f32, f32, f32) {
        match self {
            PillTone::Idle => (10.0, 132.0, 255.0),      // Apple systemBlue dark (#0A84FF)
            PillTone::Listening => (48.0, 209.0, 88.0),  // Apple systemGreen dark (#30D158)
            PillTone::Working => (255, 159, 10).into_f32(),
            PillTone::Speaking => (191.0, 90.0, 242.0),  // Apple systemPurple dark (#BF5AF2)
            PillTone::Confirm => (255.0, 159.0, 10.0),   // Apple systemOrange dark (#FF9F0A)
            PillTone::Error => (255.0, 69.0, 58.0),      // Apple systemRed dark (#FF453A)
        }
    }

    fn target_size(self) -> (f32, f32) {
        match self {
            PillTone::Idle => (COMPACT_W, COMPACT_H),
            PillTone::Working => (MEDIUM_W, MEDIUM_H),
            PillTone::Listening | PillTone::Speaking | PillTone::Error => (EXPANDED_W, EXPANDED_H),
            PillTone::Confirm => (CONFIRM_W, CONFIRM_H),
        }
    }

    fn is_compact(self) -> bool {
        matches!(self, PillTone::Idle)
    }

    fn has_live_motion(self) -> bool {
        !self.is_compact()
    }
}

trait TupleF32 {
    fn into_f32(self) -> (f32, f32, f32);
}
impl TupleF32 for (u8, u8, u8) {
    fn into_f32(self) -> (f32, f32, f32) {
        (self.0 as f32, self.1 as f32, self.2 as f32)
    }
}

#[derive(Clone)]
struct PillState {
    tone: PillTone,
    title: String,
    detail: String,
}

/// 1D damped harmonic oscillator matching iOS `CASpringAnimation` physics,
/// integrated with sub-stepping so spring stability is identical at 60 Hz, 144 Hz, and 240 Hz.
#[derive(Clone, Copy)]
struct SpringVal {
    pos: f32,
    vel: f32,
    target: f32,
}

impl SpringVal {
    fn new(initial: f32, target: f32) -> Self {
        Self {
            pos: initial,
            vel: 0.0,
            target,
        }
    }

    fn step(&mut self, dt: f32, stiffness: f32, damping: f32) {
        let dt = dt.clamp(0.0005, 0.033);
        // 2 sub-steps keep high-stiffness springs rock-solid at any frame rate.
        let h = dt * 0.5;
        for _ in 0..2 {
            let acc = (self.target - self.pos) * stiffness - self.vel * damping;
            self.vel += acc * h;
            self.pos += self.vel * h;
        }
    }

    fn is_settled(&self, eps_pos: f32, eps_vel: f32) -> bool {
        (self.target - self.pos).abs() <= eps_pos && self.vel.abs() <= eps_vel
    }

    fn snap(&mut self) {
        self.pos = self.target;
        self.vel = 0.0;
    }
}

struct AnimState {
    w: SpringVal,
    h: SpringVal,
    y: SpringVal,
    opacity: SpringVal,
    text_alpha: SpringVal,
    r: SpringVal,
    g: SpringVal,
    b: SpringVal,
    shake_x: SpringVal,
    want_visible: bool,
    last_tone: PillTone,
    started_at: Instant,
    last_tick: Instant,
    animating: bool,
}

impl AnimState {
    fn new(initial_tone: PillTone) -> Self {
        let (r, g, b) = initial_tone.rgb();
        let (tw, th) = initial_tone.target_size();
        let now = Instant::now();
        Self {
            w: SpringVal::new(tw * 0.58, tw),
            h: SpringVal::new(th * 0.72, th),
            y: SpringVal::new(HIDDEN_Y, TOP_MARGIN),
            opacity: SpringVal::new(0.0, 1.0),
            text_alpha: SpringVal::new(0.0, 1.0),
            r: SpringVal::new(r, r),
            g: SpringVal::new(g, g),
            b: SpringVal::new(b, b),
            shake_x: SpringVal::new(0.0, 0.0),
            want_visible: true,
            last_tone: initial_tone,
            started_at: now,
            last_tick: now,
            animating: true,
        }
    }

    fn apply_tone(&mut self, tone: PillTone) {
        let (tw, th) = tone.target_size();
        let (r, g, b) = tone.rgb();
        self.w.target = tw;
        self.h.target = th;
        self.r.target = r;
        self.g.target = g;
        self.b.target = b;

        if tone != self.last_tone {
            self.text_alpha.pos = 0.15;
            self.text_alpha.vel = 0.0;
            self.text_alpha.target = 1.0;

            if tone == PillTone::Error {
                self.shake_x.vel = 580.0;
            } else if !tone.is_compact() && self.last_tone.is_compact() {
                // Lush liquid-jelly pop impulse as the island blooms open.
                self.y.vel += 75.0;
                self.h.vel += 42.0;
            } else if tone.is_compact() && !self.last_tone.is_compact() {
                self.y.vel -= 38.0;
            }
            self.last_tone = tone;
        }
        self.animating = true;
    }

    fn set_visible(&mut self, visible: bool) {
        self.want_visible = visible;
        if visible {
            self.y.target = TOP_MARGIN;
            self.opacity.target = 1.0;
        } else {
            self.y.target = HIDDEN_Y;
            self.opacity.target = 0.0;
        }
        self.animating = true;
    }

    fn step(&mut self, dt: f32) {
        // Silky, rubbery iOS 26 Liquid Glass spring (damping ratio ~0.58 -> lush fluid bounce).
        self.w.step(dt, 195.0, 16.2);
        self.h.step(dt, 165.0, 15.0);
        self.y.step(dt, 190.0, 16.5);
        self.opacity.step(dt, 210.0, 26.0);
        self.text_alpha.step(dt, 170.0, 22.0);
        self.r.step(dt, 150.0, 22.0);
        self.g.step(dt, 150.0, 22.0);
        self.b.step(dt, 150.0, 22.0);
        self.shake_x.step(dt, 820.0, 15.5);
    }

    fn all_settled(&self) -> bool {
        self.w.is_settled(0.12, 0.5)
            && self.h.is_settled(0.10, 0.5)
            && self.y.is_settled(0.10, 0.5)
            && self.opacity.is_settled(0.004, 0.02)
            && self.text_alpha.is_settled(0.005, 0.02)
            && self.r.is_settled(0.4, 1.0)
            && self.g.is_settled(0.4, 1.0)
            && self.b.is_settled(0.4, 1.0)
            && self.shake_x.is_settled(0.10, 0.5)
    }

    fn snap_all(&mut self) {
        self.w.snap();
        self.h.snap();
        self.y.snap();
        self.opacity.snap();
        self.text_alpha.snap();
        self.r.snap();
        self.g.snap();
        self.b.snap();
        self.shake_x.snap();
    }

    fn elapsed_secs(&self) -> f32 {
        self.started_at.elapsed().as_secs_f32()
    }
}

/// Persistent off-screen DIB buffers (reused across frames for zero-allocation high-FPS rendering).
struct RenderSurface {
    screen_dc: HDC,
    canvas_dc: HDC,
    canvas_bmp: HBITMAP,
    canvas_pixels: *mut u32,
    text_dc: HDC,
    text_bmp: HBITMAP,
    text_pixels: *mut u32,
    font: HFONT,
    cached_text: String,
    cached_text_bounds: (i32, i32, i32, i32),
}

impl RenderSurface {
    unsafe fn new() -> Result<Self, String> {
        unsafe {
            let screen_dc = GetDC(None);
            let (canvas_dc, canvas_bmp, canvas_pixels) = create_dib(screen_dc, CANVAS_W, CANVAS_H)?;
            let (text_dc, text_bmp, text_pixels) = create_dib(screen_dc, CANVAS_W, CANVAS_H)?;

            let font = CreateFontW(
                -14,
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
                FONT_QUALITY(4), // ANTIALIASED_QUALITY (clean grayscale alpha, no ClearType RGB fringes)
                0,
                PCWSTR(to_wide("Segoe UI").as_ptr()),
            );
            SelectObject(text_dc, font.into());
            let _ = SetBkMode(text_dc, TRANSPARENT);
            let _ = SetTextColor(text_dc, COLORREF(0x00FF_FFFF));

            Ok(Self {
                screen_dc,
                canvas_dc,
                canvas_bmp,
                canvas_pixels,
                text_dc,
                text_bmp,
                text_pixels,
                font,
                cached_text: String::new(),
                cached_text_bounds: (0, 0, 0, 0),
            })
        }
    }

    unsafe fn render_text_mask(&mut self, text: &str, left: i32, top: i32, right: i32, bottom: i32) {
        let bounds = (left, top, right, bottom);
        if self.cached_text == text && self.cached_text_bounds == bounds {
            return;
        }
        self.cached_text.clear();
        self.cached_text.push_str(text);
        self.cached_text_bounds = bounds;

        unsafe {
            let total = (CANVAS_W * CANVAS_H) as usize;
            let pixels = std::slice::from_raw_parts_mut(self.text_pixels, total);
            pixels.fill(0);

            let mut wide = to_wide(text);
            let wide_len = wide.len().saturating_sub(1);
            let mut rect = RECT {
                left,
                top,
                right: right.max(left + 8),
                bottom: bottom.max(top + 8),
            };
            let _ = DrawTextW(
                self.text_dc,
                &mut wide[..wide_len],
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
    }
}

impl Drop for RenderSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.text_bmp.into());
            let _ = DeleteDC(self.text_dc);
            let _ = DeleteObject(self.canvas_bmp.into());
            let _ = DeleteDC(self.canvas_dc);
            let _ = ReleaseDC(None, self.screen_dc);
        }
    }
}

unsafe fn create_dib(screen_dc: HDC, w: i32, h: i32) -> Result<(HDC, HBITMAP, *mut u32), String> {
    unsafe {
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        SelectObject(mem_dc, hbmp.into());
        Ok((mem_dc, hbmp, bits_ptr as *mut u32))
    }
}

/// Thread-safe handle to the top-center Dynamic Island overlay.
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

    /// Drain user button clicks (e.g. Stop) from the Dynamic Island.
    pub fn drain_actions(&self) -> Vec<OverlayAction> {
        interactive()
            .lock()
            .map(|mut g| std::mem::take(&mut g.actions))
            .unwrap_or_default()
    }

    /// Show an inline Confirm bubble (`✓` / `×`) in the Dynamic Island and wait for user click.
    pub fn request_confirm(&self, summary: &str, timeout: Duration) -> bool {
        let prev = self.state.lock().map(|g| g.clone()).ok();
        let (tx, rx): (Sender<bool>, Receiver<bool>) = mpsc::channel();
        if let Ok(mut g) = interactive().lock() {
            g.confirm_tx = Some(tx);
        }
        self.set_visible(true);
        self.set_status(PillTone::Confirm, "确认操作", summary);
        let approved = rx.recv_timeout(timeout).unwrap_or(false);
        if let Ok(mut g) = interactive().lock() {
            g.confirm_tx = None;
        }
        if let Some(p) = prev {
            self.set_status(p.tone, &p.title, &p.detail);
        } else {
            self.set_status(PillTone::Idle, "AeroVision", "");
        }
        approved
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
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
                let lx = sx - rc.left;
                let ly = sy - rc.top;
                if let Ok(g) = interactive().lock() {
                    if g.stop.contains(lx, ly) || g.approve.contains(lx, ly) || g.cancel.contains(lx, ly) {
                        return LRESULT(HTCLIENT as isize);
                    }
                }
            }
            LRESULT(HTTRANSPARENT as isize)
        }
        WM_LBUTTONUP => {
            let lx = (lparam.0 & 0xFFFF) as i16 as i32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if let Ok(mut g) = interactive().lock() {
                if g.approve.contains(lx, ly) {
                    if let Some(tx) = g.confirm_tx.take() {
                        let _ = tx.send(true);
                    } else {
                        g.actions.push(OverlayAction::Confirm(true));
                    }
                } else if g.cancel.contains(lx, ly) {
                    if let Some(tx) = g.confirm_tx.take() {
                        let _ = tx.send(false);
                    } else {
                        g.actions.push(OverlayAction::Confirm(false));
                    }
                } else if g.stop.contains(lx, ly) {
                    g.actions.push(OverlayAction::Stop);
                }
            }
            LRESULT(0)
        }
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
        let x = ((screen_w - CANVAS_W) / 2).max(0);

        let ex = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = match CreateWindowExW(
            ex,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(to_wide("AeroVision Dynamic Island").as_ptr()),
            WS_POPUP,
            x,
            HIDDEN_Y as i32,
            CANVAS_W,
            CANVAS_H,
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

        // Exclude this Dynamic Island from WGC screen captures so models never see it.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let mut surface = match RenderSurface::new() {
            Ok(s) => s,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };

        let mut current_state = state.lock().map(|s| s.clone()).unwrap_or(PillState {
            tone: PillTone::Idle,
            title: "AeroVision".into(),
            detail: String::new(),
        });
        let mut anim = AnimState::new(current_state.tone);
        paint_island(hwnd, &mut surface, screen_w, &current_state, &anim);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        let mut quit = false;

        while !quit {
            if anim.animating {
                // Drain all pending Win32 messages non-blockingly before rendering the next VSync frame.
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        quit = true;
                        break;
                    }
                    handle_message(hwnd, &msg, &state, &mut current_state, &mut anim);
                }
                if quit {
                    break;
                }

                // Lock 1:1 to Windows DWM VSync (60/120/144/165/240 Hz, zero timer jitter).
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(8));
                }

                let now = Instant::now();
                let dt = (now - anim.last_tick).as_secs_f32();
                anim.last_tick = now;
                anim.step(dt);

                let sw = GetSystemMetrics(SM_CXSCREEN);
                let settled = anim.all_settled();
                let needs_motion = anim.want_visible && current_state.tone.has_live_motion();

                if settled && !needs_motion {
                    anim.snap_all();
                    paint_island(hwnd, &mut surface, sw, &current_state, &anim);
                    if !anim.want_visible {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    anim.animating = false;
                } else {
                    paint_island(hwnd, &mut surface, sw, &current_state, &anim);
                }
            } else {
                // Idle & settled: block on GetMessageW with literally 0% CPU usage.
                if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                    break;
                }
                handle_message(hwnd, &msg, &state, &mut current_state, &mut anim);
                if anim.animating {
                    anim.last_tick = Instant::now();
                    let sw = GetSystemMetrics(SM_CXSCREEN);
                    paint_island(hwnd, &mut surface, sw, &current_state, &anim);
                }
            }
        }
    }
}

unsafe fn handle_message(
    hwnd: HWND,
    msg: &MSG,
    shared: &Arc<Mutex<PillState>>,
    current: &mut PillState,
    anim: &mut AnimState,
) {
    match msg.message {
        WM_OVERLAY_UPDATE => {
            if let Ok(s) = shared.lock() {
                *current = s.clone();
                anim.apply_tone(current.tone);
            }
        }
        WM_OVERLAY_VISIBLE => {
            let visible = msg.wParam.0 != 0;
            anim.set_visible(visible);
            if visible {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
        _ => unsafe {
            let _ = TranslateMessage(msg);
            DispatchMessageW(msg);
        },
    }
}

/// Signed distance to a centered rounded box (half-size `bx, by`, corner radius `rad`).
#[inline(always)]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, rad: f32) -> f32 {
    let qx = px.abs() - bx + rad;
    let qy = py.abs() - by + rad;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - rad
}

#[inline(always)]
fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline(always)]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

/// Render a sub-pixel anti-aliased SDF iOS Dynamic Island into our reusable DIB and push via
/// `UpdateLayeredWindow`.
unsafe fn paint_island(
    hwnd: HWND,
    surface: &mut RenderSurface,
    screen_w: i32,
    state: &PillState,
    anim: &AnimState,
) {
    let w = anim.w.pos.clamp(160.0, (CANVAS_W - 24) as f32);
    let h = anim.h.pos.clamp(28.0, (CANVAS_H - 16) as f32);
    let master_alpha = clamp01(anim.opacity.pos);
    let text_alpha = clamp01(anim.text_alpha.pos);
    let r_acc = anim.r.pos.clamp(0.0, 255.0);
    let g_acc = anim.g.pos.clamp(0.0, 255.0);
    let b_acc = anim.b.pos.clamp(0.0, 255.0);
    let t = anim.elapsed_secs();

    // Window origin places the fixed CANVAS_W x CANVAS_H centered horizontally.
    let win_x = ((screen_w - CANVAS_W) / 2 + anim.shake_x.pos.round() as i32).max(0);
    let win_y = (anim.y.pos - ((CANVAS_H as f32 - h) * 0.5)).round() as i32;

    let cx = CANVAS_W as f32 * 0.5;
    let cy = CANVAS_H as f32 * 0.5;
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    let radius = half_h; // perfect pill capsule

    let left_edge = cx - half_w;
    let right_edge = cx + half_w;

    // Dot center inside the left side of the capsule.
    let dot_cx = left_edge + 22.0;
    let dot_cy = cy;
    let pulse = match state.tone {
        PillTone::Listening => 0.5 + 0.5 * (t * 6.5).sin(),
        PillTone::Working => 0.5 + 0.5 * (t * 4.5).sin(),
        PillTone::Speaking => 0.5 + 0.5 * (t * 7.5).sin(),
        PillTone::Confirm => 0.5 + 0.5 * (t * 5.0).sin(),
        PillTone::Error => 0.5 + 0.5 * (t * 8.5).sin(),
        PillTone::Idle => 0.0,
    };
    let halo_strength = if state.tone.is_compact() {
        0.18
    } else {
        0.38 + 0.30 * pulse
    };
    let halo_radius = if state.tone.is_compact() {
        9.0
    } else {
        11.0 + 3.5 * pulse
    };

    // Precompute interactive buttons & right-side live visualizer geometry.
    let viz_fade = smoothstep(285.0, 345.0, w);
    let show_confirm = state.tone == PillTone::Confirm && master_alpha > 0.3;
    let show_stop = matches!(state.tone, PillTone::Listening | PillTone::Working | PillTone::Speaking)
        && viz_fade > 0.2
        && master_alpha > 0.3;
    let show_bars = matches!(state.tone, PillTone::Listening | PillTone::Speaking) && viz_fade > 0.01;
    let show_dots = matches!(state.tone, PillTone::Working) && viz_fade > 0.01;

    let stop_cx = right_edge - 22.0;
    let approve_cx = right_edge - 56.0;
    let cancel_cx = right_edge - 22.0;
    let btn_r = 12.5f32;
    if let Ok(mut g) = interactive().lock() {
        g.stop = if show_stop {
            HitRect {
                x0: (stop_cx - btn_r - 2.0) as i32,
                y0: (cy - btn_r - 2.0) as i32,
                x1: (stop_cx + btn_r + 2.0) as i32,
                y1: (cy + btn_r + 2.0) as i32,
            }
        } else {
            HitRect::default()
        };
        g.approve = if show_confirm {
            HitRect {
                x0: (approve_cx - btn_r - 2.0) as i32,
                y0: (cy - btn_r - 2.0) as i32,
                x1: (approve_cx + btn_r + 2.0) as i32,
                y1: (cy + btn_r + 2.0) as i32,
            }
        } else {
            HitRect::default()
        };
        g.cancel = if show_confirm {
            HitRect {
                x0: (cancel_cx - btn_r - 2.0) as i32,
                y0: (cy - btn_r - 2.0) as i32,
                x1: (cancel_cx + btn_r + 2.0) as i32,
                y1: (cy + btn_r + 2.0) as i32,
            }
        } else {
            HitRect::default()
        };
    }

    let mut bar_half_h = [0.0f32; 5];
    let mut bar_cx = [0.0f32; 5];
    if show_bars {
        let speed = if state.tone == PillTone::Listening { 9.5 } else { 7.2 };
        let start_x = right_edge - 74.0;
        for i in 0..5 {
            let phase = t * speed + (i as f32) * 1.15;
            let wave = 0.5 + 0.34 * phase.sin() + 0.16 * (t * (speed * 1.65) - (i as f32) * 0.85).cos();
            let env = match i {
                0 | 4 => 0.62,
                1 | 3 => 0.88,
                _ => 1.0,
            };
            bar_half_h[i] = 2.4 + clamp01(wave) * 7.8 * env;
            bar_cx[i] = start_x + (i as f32) * 6.0;
        }
    }
    let mut dot3_cx = [0.0f32; 3];
    let mut dot3_cy = [0.0f32; 3];
    let mut dot3_alpha = [0.0f32; 3];
    if show_dots {
        let start_x = right_edge - 68.0;
        for i in 0..3 {
            let wave = (t * 6.5 - (i as f32) * 0.95).sin();
            dot3_cx[i] = start_x + (i as f32) * 9.0;
            dot3_cy[i] = cy + wave * 3.0;
            dot3_alpha[i] = 0.55 + 0.45 * (0.5 + 0.5 * wave);
        }
    }

    // Prepare crisp anti-aliased text mask (ultra-minimal in Idle compact pill).
    let text = if state.tone.is_compact() {
        state.title.clone()
    } else if state.detail.is_empty() {
        state.title.clone()
    } else {
        format!("{}  ·  {}", state.title, state.detail)
    };
    let text: String = text.chars().take(42).collect();
    let text_left = (left_edge + 39.0).round() as i32;
    let text_right = if show_confirm {
        (right_edge - 80.0).round() as i32
    } else if show_bars || show_dots {
        (right_edge - 86.0).round() as i32
    } else {
        (right_edge - 18.0).round() as i32
    };
    let text_top = (cy - half_h + 1.0).round() as i32;
    let text_bottom = (cy + half_h - 1.0).round() as i32;
    unsafe {
        surface.render_text_mask(&text, text_left, text_top, text_right, text_bottom);
    }

    // Bounding box of pixels to shade (skips untouched transparent margins for maximum speed).
    let min_x = (left_edge - 4.0).floor().clamp(0.0, (CANVAS_W - 1) as f32) as i32;
    let max_x = (right_edge + 4.0).ceil().clamp(0.0, (CANVAS_W - 1) as f32) as i32;
    let min_y = (cy - half_h - 4.0).floor().clamp(0.0, (CANVAS_H - 1) as f32) as i32;
    let max_y = (cy + half_h + 6.0).ceil().clamp(0.0, (CANVAS_H - 1) as f32) as i32;

    unsafe {
        let total = (CANVAS_W * CANVAS_H) as usize;
        let pixels = std::slice::from_raw_parts_mut(surface.canvas_pixels, total);
        let text_px = std::slice::from_raw_parts(surface.text_pixels, total);
        pixels.fill(0);

        for py_i in min_y..=max_y {
            let py = py_i as f32 + 0.5;
            let row_off = (py_i * CANVAS_W) as usize;
            let dy_c = py - cy;
            // Subtle top-to-bottom specular sheen across the capsule height (-1 at top, +1 at bottom).
            let v_norm = (dy_c / half_h).clamp(-1.0, 1.0);

            for px_i in min_x..=max_x {
                let px = px_i as f32 + 0.5;
                let dx_c = px - cx;

                let d_cap = sd_rounded_box(dx_c, dy_c, half_w, half_h, radius);
                // Soft ambient drop shadow just outside the bottom of the capsule.
                if d_cap > 1.2 {
                    let d_sh = sd_rounded_box(dx_c, dy_c - 2.0, half_w, half_h, radius);
                    if d_sh < 4.5 {
                        let sh_a = (1.0 - smoothstep(0.0, 4.5, d_sh)) * 0.24 * master_alpha;
                        let a_u = (sh_a * 255.0) as u32;
                        if a_u > 0 {
                            pixels[row_off + px_i as usize] = a_u << 24;
                        }
                    }
                    continue;
                }

                // 1. Sub-pixel anti-aliased Liquid Glass capsule coverage (1px feather).
                let cov = clamp01(0.5 - d_cap);
                if cov <= 0.001 {
                    continue;
                }

                // Crystal Liquid Glass body (#10141E) + luminous curved top lens specular reflection.
                let top_lens = (1.0 - smoothstep(-1.0, -0.08, v_norm)) * 34.0;
                let h_norm = (dx_c / half_w).abs().clamp(0.0, 1.0);
                let center_gloss = (1.0 - smoothstep(0.20, 0.95, h_norm)) * (1.0 - smoothstep(-1.0, -0.30, v_norm)) * 28.0;
                let mut cr = 16.0 + top_lens + center_gloss;
                let mut cg = 20.0 + top_lens + center_gloss;
                let mut cb = 30.0 + (top_lens + center_gloss) * 1.12;

                // Subtle internal semantic caustic glow refracting inside the left glass edge when active.
                if !state.tone.is_compact() {
                    let caustic_sq = (px - dot_cx).powi(2) + (py - dot_cy).powi(2);
                    if caustic_sq < 5600.0 {
                        let caustic = (1.0 - smoothstep(6.0, 74.0, caustic_sq.sqrt())) * (0.18 + 0.10 * pulse);
                        cr += (r_acc - cr) * caustic;
                        cg += (g_acc - cg) * caustic;
                        cb += (b_acc - cb) * caustic;
                    }
                }

                // Thick-edge Fresnel Liquid Glass specular rim (bright top crystal edge + subtle bottom refraction).
                let border_band = 1.0 - smoothstep(0.0, 1.45, (d_cap + 0.72).abs());
                let mut rim_alpha_boost = 0.0f32;
                if border_band > 0.001 {
                    let top_arc = 1.0 - smoothstep(-1.0, 0.22, v_norm);
                    let bottom_bounce = smoothstep(0.58, 1.0, v_norm) * 0.24;
                    let rim_boost = 0.24 + 0.56 * top_arc + bottom_bounce;
                    let rim_a = border_band * rim_boost;
                    cr += (255.0 - cr) * rim_a;
                    cg += (255.0 - cg) * rim_a;
                    cb += (255.0 - cb) * rim_a;
                    rim_alpha_boost = border_band * 0.24;
                }

                // 2. Semantic dot + soft Gaussian radial breathing halo.
                let mut fg_alpha_boost = 0.0f32;
                let d_dot_sq = (px - dot_cx).powi(2) + (py - dot_cy).powi(2);
                if d_dot_sq < (halo_radius * halo_radius) {
                    let d_dot = d_dot_sq.sqrt();
                    let halo = (1.0 - smoothstep(3.5, halo_radius, d_dot)) * halo_strength;
                    if halo > 0.001 {
                        cr += (r_acc - cr) * halo;
                        cg += (g_acc - cg) * halo;
                        cb += (b_acc - cb) * halo;
                    }
                    let core = clamp01(5.1 - d_dot);
                    if core > 0.001 {
                        cr += (r_acc - cr) * core;
                        cg += (g_acc - cg) * core;
                        cb += (b_acc - cb) * core;
                        fg_alpha_boost = fg_alpha_boost.max(core * 0.22);
                    }
                }

                // 3. Right-side live visualizer (sub-pixel anti-aliased SDF bars / dots).
                if show_bars && px > right_edge - 84.0 && px < right_edge - 38.0 {
                    for i in 0..5 {
                        let d_bar = sd_rounded_box(px - bar_cx[i], py - cy, 1.5, bar_half_h[i], 1.5);
                        let bc = clamp01(0.65 - d_bar) * viz_fade;
                        if bc > 0.001 {
                            cr += (r_acc - cr) * bc;
                            cg += (g_acc - cg) * bc;
                            cb += (b_acc - cb) * bc;
                            fg_alpha_boost = fg_alpha_boost.max(bc * 0.20);
                        }
                    }
                } else if show_dots && px > right_edge - 78.0 && px < right_edge - 38.0 {
                    for i in 0..3 {
                        let dd = ((px - dot3_cx[i]).powi(2) + (py - dot3_cy[i]).powi(2)).sqrt();
                        let dc = clamp01(2.7 - dd) * dot3_alpha[i] * viz_fade;
                        if dc > 0.001 {
                            cr += (r_acc - cr) * dc;
                            cg += (g_acc - cg) * dc;
                            cb += (b_acc - cb) * dc;
                            fg_alpha_boost = fg_alpha_boost.max(dc * 0.20);
                        }
                    }
                }

                // 3b. Interactive Stop (■) or Confirm (✓ / ×) buttons on the right edge.
                if show_stop && px > right_edge - 40.0 {
                    let db = ((px - stop_cx).powi(2) + (py - cy).powi(2)).sqrt();
                    let circle_a = clamp01(btn_r - db) * viz_fade;
                    if circle_a > 0.001 {
                        cr += (255.0 - cr) * (circle_a * 0.24);
                        cg += (69.0 - cg) * (circle_a * 0.24);
                        cb += (58.0 - cb) * (circle_a * 0.24);
                        fg_alpha_boost = fg_alpha_boost.max(circle_a * 0.22);
                    }
                    let sq = sd_rounded_box(px - stop_cx, py - cy, 3.8, 3.8, 1.2);
                    let sq_a = clamp01(0.6 - sq) * viz_fade;
                    if sq_a > 0.001 {
                        cr += (255.0 - cr) * sq_a;
                        cg += (95.0 - cg) * sq_a;
                        cb += (86.0 - cb) * sq_a;
                        fg_alpha_boost = fg_alpha_boost.max(sq_a * 0.28);
                    }
                } else if show_confirm && px > right_edge - 76.0 {
                    // Green Approve button (✓)
                    let da = ((px - approve_cx).powi(2) + (py - cy).powi(2)).sqrt();
                    let ca = clamp01(btn_r - da);
                    if ca > 0.001 {
                        cr += (48.0 - cr) * (ca * 0.85);
                        cg += (209.0 - cg) * (ca * 0.85);
                        cb += (88.0 - cb) * (ca * 0.85);
                        fg_alpha_boost = fg_alpha_boost.max(ca * 0.28);
                        // Checkmark two segments
                        let lx = px - approve_cx;
                        let ly = py - cy;
                        let s1 = ((lx + 4.2) * 0.707 + (ly - 0.2) * 0.707).clamp(0.0, 4.2);
                        let d1 = ((lx + 4.2 - s1 * 0.707).powi(2) + (ly - 0.2 - s1 * 0.707).powi(2)).sqrt();
                        let s2 = ((lx + 1.2) * 0.707 - (ly - 3.2) * 0.707).clamp(0.0, 7.6);
                        let d2 = ((lx + 1.2 - s2 * 0.707).powi(2) + (ly - 3.2 + s2 * 0.707).powi(2)).sqrt();
                        let chk = clamp01(1.35 - d1.min(d2));
                        if chk > 0.001 {
                            cr += (255.0 - cr) * chk;
                            cg += (255.0 - cg) * chk;
                            cb += (255.0 - cb) * chk;
                        }
                    }
                    // Red/Gray Cancel button (×)
                    let dc = ((px - cancel_cx).powi(2) + (py - cy).powi(2)).sqrt();
                    let cc = clamp01(btn_r - dc);
                    if cc > 0.001 {
                        cr += (255.0 - cr) * (cc * 0.28);
                        cg += (69.0 - cg) * (cc * 0.28);
                        cb += (58.0 - cb) * (cc * 0.28);
                        fg_alpha_boost = fg_alpha_boost.max(cc * 0.24);
                        let lx = px - cancel_cx;
                        let ly = py - cy;
                        let in_x = lx.abs() <= 4.2 && ly.abs() <= 4.2;
                        if in_x {
                            let d_cross = ((lx - ly).abs() * 0.707).min((lx + ly).abs() * 0.707);
                            let xa = clamp01(1.3 - d_cross);
                            if xa > 0.001 {
                                cr += (255.0 - cr) * xa;
                                cg += (255.0 - cg) * xa;
                                cb += (255.0 - cb) * xa;
                            }
                        }
                    }
                }

                // 4. Composite anti-aliased white text mask cleanly on top (boosts local opacity for legibility).
                let tp = text_px[row_off + px_i as usize];
                if tp != 0 {
                    let ta = (((tp >> 16) & 0xFF) as f32 / 255.0) * text_alpha;
                    if ta > 0.001 {
                        cr += (255.0 - cr) * ta;
                        cg += (255.0 - cg) * ta;
                        cb += (255.0 - cb) * ta;
                        fg_alpha_boost = fg_alpha_boost.max(ta * 0.22);
                    }
                }

                // Final premultiplied BGRA output (translucent 68% crystal Liquid Glass body, crisp rim & text).
                let glass_a = (0.68 + rim_alpha_boost + fg_alpha_boost).min(0.98);
                let out_a = cov * glass_a * master_alpha;
                let a_u = (out_a * 255.0).round() as u32;
                let r_u = (cr.min(255.0) * out_a).round() as u32;
                let g_u = (cg.min(255.0) * out_a).round() as u32;
                let b_u = (cb.min(255.0) * out_a).round() as u32;
                pixels[row_off + px_i as usize] = (a_u << 24) | (r_u << 16) | (g_u << 8) | b_u;
            }
        }

        let dst = POINT { x: win_x, y: win_y };
        let sz = SIZE {
            cx: CANVAS_W,
            cy: CANVAS_H,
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
            Some(surface.screen_dc),
            Some(&dst),
            Some(&sz),
            Some(surface.canvas_dc),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
}
