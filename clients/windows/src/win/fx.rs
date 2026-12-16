//! Skydive-style Companion Buddy + Bezier flight trail + Liquid Glass click ripples.
//!
//! Renders a high-refresh-rate (DWM VSync, 60–240 Hz) luminous teardrop Companion
//! cursor (`DropShape` SDF) that glides alongside the AI pointer, leaves a fading
//! comet trail, bursts with dual-ring Liquid Glass ripples on click, and shows a
//! compact floating action pill next to the pointer.
//!
//! Uses a compact 260x220 layered click-through window (`WDA_EXCLUDEFROMCAPTURE`)
//! repositioned around the active pointer so per-frame shading stays <0.2 ms and
//! sleeps at 0% CPU whenever idle.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Sender};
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PM_REMOVE, PeekMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SetWindowDisplayAffinity, ShowWindow,
    TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_QUIT,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const FX_W: i32 = 260;
const FX_H: i32 = 220;
const ANCHOR_X: i32 = 100;
const ANCHOR_Y: i32 = 100;
const WM_FX_EVENT: u32 = WM_APP + 10;

#[derive(Clone)]
enum FxEvent {
    Move { x: i32, y: i32 },
    Click { x: i32, y: i32, right: bool },
    Action { label: String },
    Tone { tone: u8 },
}

struct FxShared {
    pending: Vec<FxEvent>,
}

struct FxHandle {
    hwnd: isize,
    shared: Arc<Mutex<FxShared>>,
    _thread: Option<JoinHandle<()>>,
}

static GLOBAL_FX: OnceLock<Mutex<Option<FxHandle>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<FxHandle>> {
    GLOBAL_FX.get_or_init(|| Mutex::new(None))
}

pub fn start() {
    let Ok(mut guard) = slot().lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    let shared = Arc::new(Mutex::new(FxShared { pending: Vec::new() }));
    let shared_bg = shared.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

    let Ok(thread) = std::thread::Builder::new()
        .name("freefall-buddy".into())
        .spawn(move || fx_thread(shared_bg, ready_tx))
    else {
        return;
    };

    if let Ok(Ok(hwnd)) = ready_rx.recv_timeout(Duration::from_secs(3)) {
        *guard = Some(FxHandle {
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

pub fn notify_move(x: i32, y: i32) {
    post_event(FxEvent::Move { x, y });
}

pub fn notify_click(x: i32, y: i32, right: bool) {
    post_event(FxEvent::Click { x, y, right });
}

pub fn notify_action(label: &str) {
    post_event(FxEvent::Action {
        label: label.chars().take(24).collect(),
    });
}

pub fn notify_tone(tone: u8) {
    post_event(FxEvent::Tone { tone });
}

fn post_event(ev: FxEvent) {
    let Ok(guard) = slot().lock() else {
        return;
    };
    let Some(h) = guard.as_ref() else {
        return;
    };
    if let Ok(mut s) = h.shared.lock() {
        if s.pending.len() < 48 {
            s.pending.push(ev);
        }
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(h.hwnd as *mut _)), WM_FX_EVENT, WPARAM(0), LPARAM(0));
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

struct FxSurface {
    screen_dc: HDC,
    mem_dc: HDC,
    bmp: HBITMAP,
    pixels: *mut u32,
    text_dc: HDC,
    text_bmp: HBITMAP,
    text_pixels: *mut u32,
    font: HFONT,
}

impl FxSurface {
    unsafe fn new() -> Result<Self, String> {
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let text_dc = CreateCompatibleDC(Some(screen_dc));
            let (bmp, pixels) = create_dib(mem_dc, FX_W, FX_H)?;
            let (text_bmp, text_pixels) = create_dib(text_dc, FX_W, FX_H)?;
            SelectObject(mem_dc, bmp.into());
            SelectObject(text_dc, text_bmp.into());
            SetBkMode(text_dc, TRANSPARENT);
            SetTextColor(text_dc, COLORREF(0x00FF_FFFF));
            let face = to_wide("Segoe UI");
            let mut face_buf = [0u16; 32];
            for (i, &c) in face.iter().take(31).enumerate() {
                face_buf[i] = c;
            }
            let font = CreateFontW(
                -12,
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
            SelectObject(text_dc, font.into());
            Ok(Self {
                screen_dc,
                mem_dc,
                bmp,
                pixels,
                text_dc,
                text_bmp,
                text_pixels,
                font,
            })
        }
    }

    unsafe fn render_tag_mask(&self, text: &str, left: i32, top: i32, right: i32, bottom: i32) {
        unsafe {
            let total = (FX_W * FX_H) as usize;
            std::ptr::write_bytes(self.text_pixels, 0, total);
            if text.is_empty() {
                return;
            }
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            let mut rc = RECT {
                left,
                top,
                right,
                bottom,
            };
            let _ = DrawTextW(
                self.text_dc,
                &mut wide,
                &mut rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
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
            .map_err(|e| format!("fx CreateDIBSection: {e}"))?;
        if bits.is_null() {
            return Err("fx DIB null".into());
        }
        Ok((bmp, bits as *mut u32))
    }
}

impl Drop for FxSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.text_bmp.into());
            let _ = DeleteDC(self.text_dc);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

#[derive(Clone, Copy)]
struct Ripple {
    x: i32,
    y: i32,
    right: bool,
    started: Instant,
}

#[derive(Clone, Copy)]
struct TrailPt {
    x: f32,
    y: f32,
    t: Instant,
}

struct FxState {
    x: i32,
    y: i32,
    halo_alpha: f32,
    last_move: Instant,
    ripples: Vec<Ripple>,
    trail: VecDeque<TrailPt>,
    action_label: String,
    action_until: Instant,
    tone: u8,
    visible: bool,
    epoch: Instant,
}

impl FxState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            x: 0,
            y: 0,
            halo_alpha: 0.0,
            last_move: now - Duration::from_secs(10),
            ripples: Vec::new(),
            trail: VecDeque::with_capacity(14),
            action_label: String::new(),
            action_until: now - Duration::from_secs(1),
            tone: 2,
            visible: false,
            epoch: now,
        }
    }

    fn apply(&mut self, ev: FxEvent) {
        let now = Instant::now();
        match ev {
            FxEvent::Move { x, y } => {
                self.x = x;
                self.y = y;
                self.halo_alpha = 1.0;
                self.last_move = now;
                self.trail.push_back(TrailPt {
                    x: x as f32,
                    y: y as f32,
                    t: now,
                });
                while self.trail.len() > 12 {
                    self.trail.pop_front();
                }
            }
            FxEvent::Click { x, y, right } => {
                self.x = x;
                self.y = y;
                self.halo_alpha = 1.0;
                self.last_move = now;
                self.ripples.push(Ripple {
                    x,
                    y,
                    right,
                    started: now,
                });
                if self.ripples.len() > 4 {
                    self.ripples.remove(0);
                }
            }
            FxEvent::Action { label } => {
                self.action_label = label;
                self.action_until = now + Duration::from_millis(1800);
                self.halo_alpha = 1.0;
                self.last_move = now;
            }
            FxEvent::Tone { tone } => {
                self.tone = tone;
            }
        }
    }

    fn prune(&mut self) -> bool {
        let now = Instant::now();
        self.ripples.retain(|r| now.duration_since(r.started).as_secs_f32() < 0.72);
        self.trail.retain(|p| now.duration_since(p.t).as_secs_f32() < 0.28);
        let since_move = now.duration_since(self.last_move).as_secs_f32();
        if since_move < 0.55 {
            self.halo_alpha = 1.0;
        } else if since_move < 1.35 {
            self.halo_alpha = (1.0 - (since_move - 0.55) / 0.80).clamp(0.0, 1.0);
        } else {
            self.halo_alpha = 0.0;
        }
        if now >= self.action_until {
            self.action_label.clear();
        }
        self.halo_alpha > 0.005 || !self.ripples.is_empty() || !self.trail.is_empty()
    }

    fn accent_rgb(&self) -> (f32, f32, f32) {
        match self.tone {
            1 => (48.0, 209.0, 88.0),   // Listening Green
            3 => (191.0, 90.0, 242.0),  // Speaking Purple
            4 => (255.0, 69.0, 58.0),   // Error Red
            _ => (10.0, 132.0, 255.0),  // Skydive / Apple Blue
        }
    }
}

fn fx_thread(shared: Arc<Mutex<FxShared>>, ready: Sender<Result<isize, String>>) {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls_name = to_wide("FreefallCompanionBuddyFx");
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
            0,
            0,
            FX_W,
            FX_H,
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

        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let surface = match FxSurface::new() {
            Ok(s) => s,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };

        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut state = FxState::new();
        let mut msg = MSG::default();

        loop {
            let active = state.prune();
            if active {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return;
                    }
                    if msg.message == WM_FX_EVENT {
                        drain_events(&shared, &mut state);
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                drain_events(&shared, &mut state);

                if !state.visible {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    state.visible = true;
                }
                paint_buddy(hwnd, &surface, &state);
                let _ = DwmFlush();
            } else {
                if state.visible {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    state.visible = false;
                }
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break;
                }
                if msg.message == WM_FX_EVENT {
                    drain_events(&shared, &mut state);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn drain_events(shared: &Arc<Mutex<FxShared>>, state: &mut FxState) {
    if let Ok(mut guard) = shared.lock() {
        for ev in guard.pending.drain(..) {
            state.apply(ev);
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
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Teardrop / Skydive Companion SDF: pointed tip at `(0, 0)`, rounded body toward `(+14, +14)`.
#[inline]
fn sd_buddy_drop(dx: f32, dy: f32, scale: f32) -> f32 {
    // Rotate -45 deg so tip is at (0, 0) and body extends along +x' axis.
    let inv = 0.70710677;
    let u = (dx + dy) * inv / scale;
    let v = (-dx + dy) * inv / scale;
    // Circle body centered at u = 18.0, radius 10.5 joined smoothly with tip at (0, 0).
    let d_circle = ((u - 18.0).powi(2) + v * v).sqrt() - 10.5;
    // Wedge from (0, 0) tangent to circle
    let k = u.clamp(0.0, 18.0);
    let half_w = (k / 18.0) * 10.2;
    let d_wedge = if u < 0.0 {
        (u * u + v * v).sqrt()
    } else if u <= 18.0 {
        v.abs() - half_w
    } else {
        d_circle
    };
    d_circle.min(d_wedge) * scale
}

unsafe fn paint_buddy(hwnd: HWND, surface: &FxSurface, state: &FxState) {
    let now = Instant::now();
    let t_sec = now.duration_since(state.epoch).as_secs_f32();
    let breath = 0.5 + 0.5 * (t_sec * 3.4).sin();
    let (ar, ag, ab) = state.accent_rgb();

    // Window origin puts anchor (ANCHOR_X, ANCHOR_Y) directly at screen (state.x, state.y).
    let win_x = state.x - ANCHOR_X;
    let win_y = state.y - ANCHOR_Y;

    let has_tag = !state.action_label.is_empty() && state.halo_alpha > 0.05;
    let tag_w = if has_tag {
        (state.action_label.chars().count() as i32 * 12 + 24).clamp(58, 146)
    } else {
        0
    };
    let tag_h = 24;
    let tag_x = ANCHOR_X + 28;
    let tag_y = ANCHOR_Y + 26;

    if has_tag {
        unsafe {
            surface.render_tag_mask(
                &state.action_label,
                tag_x + 10,
                tag_y,
                tag_x + tag_w - 8,
                tag_y + tag_h,
            );
        }
    }

    let pixels = unsafe { std::slice::from_raw_parts_mut(surface.pixels, (FX_W * FX_H) as usize) };
    let text_mask = unsafe { std::slice::from_raw_parts(surface.text_pixels, (FX_W * FX_H) as usize) };

    // Recent click pop boost
    let click_boost = state
        .ripples
        .last()
        .map(|r| {
            let age = now.duration_since(r.started).as_secs_f32();
            if age < 0.22 { 1.0 + 0.16 * (1.0 - age / 0.22) } else { 1.0 }
        })
        .unwrap_or(1.0);
    let buddy_scale = (0.94 + 0.04 * breath) * click_boost;

    // Precompute trail points in local window coordinates.
    let mut trail_local: [(f32, f32, f32); 12] = [(0.0, 0.0, 0.0); 12];
    let mut trail_n = 0usize;
    for pt in &state.trail {
        let age = now.duration_since(pt.t).as_secs_f32();
        let a = clamp01(1.0 - age / 0.28);
        if a > 0.02 && trail_n < 12 {
            trail_local[trail_n] = (pt.x - win_x as f32, pt.y - win_y as f32, a * state.halo_alpha);
            trail_n += 1;
        }
    }

    for py in 0..FX_H {
        let fy = py as f32 + 0.5;
        let row = (py * FX_W) as usize;
        for px in 0..FX_W {
            let fx = px as f32 + 0.5;
            let mut r_acc = 0.0f32;
            let mut g_acc = 0.0f32;
            let mut b_acc = 0.0f32;
            let mut a_acc = 0.0f32;

            let mut blend = |sr: f32, sg: f32, sb: f32, sa: f32| {
                let sa = clamp01(sa);
                if sa <= 0.001 {
                    return;
                }
                let inv = 1.0 - sa;
                r_acc = sr * sa + r_acc * inv;
                g_acc = sg * sa + g_acc * inv;
                b_acc = sb * sa + b_acc * inv;
                a_acc = sa + a_acc * inv;
            };

            // 1. Comet trail along Bezier flight path
            for &(tx, ty, ta) in &trail_local[..trail_n] {
                let d2 = (fx - tx) * (fx - tx) + (fy - ty) * (fy - ty);
                let rad = 3.5 + 4.5 * ta;
                if d2 < (rad + 4.0) * (rad + 4.0) {
                    let d = d2.sqrt();
                    let a = (1.0 - smoothstep(0.0, rad, d)) * 0.34 * ta;
                    blend(ar * 0.6 + 102.0, ag * 0.6 + 102.0, 255.0, a);
                }
            }

            // 2. Dual-ring Liquid Glass click ripples
            for rip in &state.ripples {
                let age = now.duration_since(rip.started).as_secs_f32();
                if age >= 0.72 {
                    continue;
                }
                let u = age / 0.72;
                let ease = 1.0 - (1.0 - u).powi(3);
                let rx = (rip.x - win_x) as f32;
                let ry = (rip.y - win_y) as f32;
                let d = ((fx - rx).powi(2) + (fy - ry).powi(2)).sqrt();
                let (cr, cg, cb) = if rip.right { (191.0, 90.0, 242.0) } else { (ar, ag, ab) };

                // Outer luminous ring
                let radius1 = 6.0 + 54.0 * ease;
                let ring1 = 1.0 - smoothstep(1.2, 4.2, (d - radius1).abs());
                let fade1 = (1.0 - u).powf(1.3);
                if ring1 > 0.002 {
                    blend(cr * 0.45 + 140.0, cg * 0.45 + 140.0, cb * 0.45 + 140.0, ring1 * fade1 * 0.85);
                }
                // Inner softer echo ring
                let u2 = clamp01((age - 0.08) / 0.62);
                if u2 > 0.0 && u2 < 1.0 {
                    let ease2 = 1.0 - (1.0 - u2).powi(3);
                    let radius2 = 4.0 + 36.0 * ease2;
                    let ring2 = 1.0 - smoothstep(0.9, 3.0, (d - radius2).abs());
                    let fade2 = (1.0 - u2).powf(1.5);
                    blend(cr, cg, cb, ring2 * fade2 * 0.60);
                }
            }

            // 3. Skydive Companion Buddy teardrop cursor (tip at ANCHOR_X, ANCHOR_Y)
            if state.halo_alpha > 0.01 {
                let dx = fx - ANCHOR_X as f32;
                let dy = fy - ANCHOR_Y as f32;
                if dx > -16.0 && dx < 46.0 && dy > -16.0 && dy < 46.0 {
                    let sd = sd_buddy_drop(dx, dy, buddy_scale);
                    // Soft ambient glow behind buddy
                    if sd > 0.0 && sd < 14.0 {
                        let glow = (1.0 - sd / 14.0).powi(2) * 0.36 * state.halo_alpha;
                        blend(ar, ag, ab, glow);
                    }
                    // Buddy body fill (luminous gradient)
                    let fill_a = (1.0 - smoothstep(-0.7, 0.7, sd)) * 0.94 * state.halo_alpha;
                    if fill_a > 0.002 {
                        let grad = clamp01((dx + dy) / 30.0);
                        let br = ar * (1.0 - 0.15 * grad) + 45.0 * (1.0 - grad);
                        let bg = ag * (1.0 - 0.05 * grad) + 75.0 * (1.0 - grad);
                        let bb = (ab + 35.0 * (1.0 - grad)).min(255.0);
                        blend(br, bg, bb, fill_a);

                        // Top-left specular highlight ellipse
                        let hx = dx - 10.5 * buddy_scale;
                        let hy = dy - 10.5 * buddy_scale;
                        let hd = (hx * hx * 0.12 + hy * hy * 0.25).sqrt();
                        let spec = (1.0 - smoothstep(0.0, 2.2, hd)) * 0.42 * fill_a;
                        blend(255.0, 255.0, 255.0, spec);
                    }
                    // Crisp white outer rim
                    let rim = (1.0 - smoothstep(0.0, 1.55, (sd + 0.35).abs())) * 0.95 * state.halo_alpha;
                    if rim > 0.002 {
                        blend(255.0, 255.0, 255.0, rim);
                    }
                }
            }

            // 4. Compact Liquid Glass action tag beside Buddy
            if has_tag {
                let cx = tag_x as f32 + tag_w as f32 * 0.5;
                let cy = tag_y as f32 + tag_h as f32 * 0.5;
                let sd_tag = sd_rounded_box(fx - cx, fy - cy, tag_w as f32 * 0.5, tag_h as f32 * 0.5, 11.5);
                if sd_tag < 6.0 {
                    let ta = state.halo_alpha;
                    if sd_tag > 0.0 {
                        let sh = (1.0 - sd_tag / 6.0).powi(2) * 0.32 * ta;
                        blend(0.0, 0.0, 0.0, sh);
                    }
                    let bg_a = (1.0 - smoothstep(-0.7, 0.7, sd_tag)) * 0.86 * ta;
                    if bg_a > 0.002 {
                        blend(18.0, 22.0, 30.0, bg_a);
                        // Glass border highlight
                        let rim_t = (1.0 - smoothstep(0.0, 1.2, (sd_tag + 0.5).abs())) * 0.28 * ta;
                        blend(255.0, 255.0, 255.0, rim_t);
                    }
                    let mask = (text_mask[row + px as usize] & 0xFF) as f32 / 255.0;
                    if mask > 0.01 && sd_tag < 0.0 {
                        blend(245.0, 248.0, 255.0, mask * 0.96 * ta);
                    }
                }
            }

            let out_a = clamp01(a_acc);
            let a8 = (out_a * 255.0 + 0.5) as u32;
            let r8 = (r_acc.clamp(0.0, 255.0) * out_a + 0.5) as u32;
            let g8 = (g_acc.clamp(0.0, 255.0) * out_a + 0.5) as u32;
            let b8 = (b_acc.clamp(0.0, 255.0) * out_a + 0.5) as u32;
            pixels[row + px as usize] = (a8 << 24) | (r8.min(a8) << 16) | (g8.min(a8) << 8) | b8.min(a8);
        }
    }

    let dst = POINT { x: win_x, y: win_y };
    let size = SIZE { cx: FX_W, cy: FX_H };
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
