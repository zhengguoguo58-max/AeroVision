//! Input. Background mode: window messages posted to the bound target only
//! (the window under the point, or the target's focused window), checked
//! against the target's pid and start time; the pointer never moves.
//! Drive mode: SendInput records tagged with EVENT_TAG in dwExtraInfo,
//! refused while the user holds a modifier (keys the agent holds aside), kept
//! on the target's window in Private mode; what the agent holds is tracked
//! and released (`keys::drive`, `Input::release_all`).

use std::time::{Duration, Instant};

use freefall_client_core::backend::Input;
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GUITHREADINFO, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, IsWindow, PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_SHOWNORMAL, WindowFromPoint,
};
use windows::core::PCWSTR;

use super::{fx, probe};
use crate::background::{self, Msg};
use crate::keys::{self, EXTRA_INFO, Record};
use crate::winlist;

/// Holds what the agent holds down in drive mode, so the modifier guard
/// skips it and `release_all` lets go of it. Also remembers the last child
/// window clicked in background mode so a following `type` or `press` lands
/// on that control even when the app is unfocused or uses child UI threads.
#[derive(Default)]
pub struct WinInput {
    held: Held,
    last_focus: Option<(TargetBinding, isize)>,
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("input: {what}: {e}")
}

/// The window is the bound instance's (same pid, same start time).
fn owned_by(h: HWND, target: TargetBinding) -> bool {
    !h.0.is_null() && probe::pid_of(h) == target.pid && probe::start_time(target.pid) == Some(target.start_time)
}

/// Collects distinct UI thread IDs belonging to `top` and its child windows
/// (WinUI 3 apps such as Windows 11 Notepad host controls like RichEditD2DPT
/// on a separate UI thread from the top-level frame).
fn window_threads(top: HWND, target_pid: u32) -> Vec<u32> {
    struct State {
        target_pid: u32,
        threads: Vec<u32>,
    }
    unsafe extern "system" fn cb(h: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to State alive for the duration of EnumChildWindows.
        let state = unsafe { &mut *(lparam.0 as *mut State) };
        let mut pid = 0u32;
        // SAFETY: plain thread/pid query on a window handle.
        let tid = unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if tid != 0 && pid == state.target_pid && !state.threads.contains(&tid) {
            state.threads.push(tid);
        }
        BOOL(1)
    }
    let mut state = State {
        target_pid,
        threads: Vec::new(),
    };
    // SAFETY: plain query on top window.
    let top_tid = unsafe { GetWindowThreadProcessId(top, None) };
    if top_tid != 0 {
        state.threads.push(top_tid);
    }
    // SAFETY: state lives for the entire synchronous EnumChildWindows call.
    unsafe {
        let _ = EnumChildWindows(Some(top), Some(cb), LPARAM(&mut state as *mut State as isize));
    }
    state.threads
}

/// The target's control that takes keys: any thread's focus or caret window
/// under the target's topmost window, then the last child window clicked in
/// background mode (if still alive and owned by the target), then the thread's
/// active window, then the topmost window. Every candidate must belong to the
/// target.
fn focus_window(target: TargetBinding, last_focus: Option<(TargetBinding, isize)>) -> Result<HWND, String> {
    let windows = probe::windows();
    let top = winlist::paint_order(&windows, target)
        .last()
        .map(|(h, _)| probe::hwnd(*h))
        .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    let mut focus_candidates = Vec::new();
    let mut active_candidates = Vec::new();
    // SAFETY: plain queries on windows of the target.
    unsafe {
        for thread in window_threads(top, target.pid) {
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(thread, &mut gui).is_ok() {
                focus_candidates.push(gui.hwndFocus.0 as isize);
                focus_candidates.push(gui.hwndCaret.0 as isize);
                active_candidates.push(gui.hwndActive.0 as isize);
            }
        }
        if let Some((bound, raw)) = last_focus
            && bound == target
            && raw != 0
            && IsWindow(Some(probe::hwnd(raw))).as_bool()
        {
            focus_candidates.push(raw);
        }
        focus_candidates.extend(active_candidates);
        let h = probe::hwnd(winlist::first_window(&focus_candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

fn post(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    // SAFETY: PostMessageW copies the values; the window was checked to be the target's.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(err("post"))
}

fn background(
    events: &[PlannedEvent],
    target: TargetBinding,
    last_focus: &mut Option<(TargetBinding, isize)>,
) -> Result<&'static str, String> {
    let msgs = background::messages(events)?;
    let mut focus: Option<HWND> = None;
    for m in msgs {
        match m {
            Msg::Mouse { msg, x, y, wparam } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: plain queries; the result is checked before use.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                let mut client = screen;
                // SAFETY: valid window and out pointer.
                unsafe {
                    let _ = ScreenToClient(h, &mut client);
                }
                post(h, msg, wparam, background::point_lparam(client.x, client.y))?;
                *last_focus = Some((target, h.0 as isize));
                focus = Some(h);
            }
            Msg::Wheel { msg, x, y, delta } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: as above.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                post(
                    h,
                    msg,
                    ((delta as u16) as usize) << 16,
                    background::point_lparam(screen.x, screen.y),
                )?;
            }
            Msg::Key { msg, vk } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target, *last_focus)?),
                };
                // SAFETY: a pure mapping call.
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                let extended = keys::EXTENDED_VKS.contains(&vk);
                post(h, msg, vk as usize, background::key_lparam(msg, scan, extended))?;
            }
            Msg::Char { unit } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target, *last_focus)?),
                };
                post(h, background::WM_CHAR, unit as usize, 1)?;
            }
            Msg::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
        }
    }
    Ok("pid-events")
}

fn input(r: &Record) -> Option<INPUT> {
    Some(match *r {
        Record::Mouse { dx, dy, data, flags } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Sleep { .. } => return None,
    })
}

/// One SendInput call; returns how many records Windows accepted.
fn send(records: &[Record]) -> usize {
    let inputs: Vec<INPUT> = records.iter().filter_map(input).collect();
    if inputs.is_empty() {
        return records.len();
    }
    // SAFETY: a slice of fully initialized INPUT records.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
}

/// The virtual screen and the foreground thread's keyboard layout.
fn screen_and_layout() -> (keys::VirtualScreen, HKL) {
    // SAFETY: system metrics and the foreground thread's layout are plain reads.
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        (screen, GetKeyboardLayout(thread))
    }
}

fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
    move |c| {
        let mut units = [0u16; 2];
        // SAFETY: VkKeyScanExW is a pure lookup in the layout.
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
    }
}

impl WinInput {
    fn drive(&mut self, events: &[PlannedEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        // SAFETY: GetAsyncKeyState only reads key state.
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;
        if let Some(target) = target {
            // Private mode: the pointer and the keys stay on the bound app,
            // as in background mode. Checked before anything is sent.
            let mut cursor = POINT::default();
            // SAFETY: plain reads; results are checked before use.
            let (cursor, front) = unsafe {
                let _ = GetCursorPos(&mut cursor);
                (cursor, GetForegroundWindow())
            };
            let on_target = |x: f64, y: f64| {
                // SAFETY: a plain query; the window is checked against the target.
                owned_by(
                    unsafe {
                        WindowFromPoint(POINT {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                        })
                    },
                    target,
                )
            };
            keys::require_on_target(
                events,
                (cursor.x as f64, cursor.y as f64),
                &on_target,
                owned_by(front, target),
            )?;
        }
        let (screen, layout) = screen_and_layout();
        // Smooth Skydive-style quadratic Bezier flight + Companion Buddy + click ripple.
        if let Some((tx, ty)) = first_pointer_xy(events) {
            let is_right = click_button_right(events);
            if is_right.is_some() {
                fx::notify_action(if is_right == Some(true) { "右键点击" } else { "点击" });
            } else {
                fx::notify_action("移动");
            }
            let mut cur = POINT::default();
            if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                let sx = cur.x as f64;
                let sy = cur.y as f64;
                let dx = tx - sx;
                let dy = ty - sy;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist >= 16.0 {
                    // Quadratic Bezier arc perpendicular to flight vector (matches macOS Flight.swift).
                    let arc = (dist * 0.10).min(54.0);
                    let side = if dx >= 0.0 { -1.0 } else { 1.0 };
                    let cx = (sx + tx) * 0.5 + (-dy / dist) * arc * side;
                    let cy = (sy + ty) * 0.5 + (dx / dist) * arc * side;
                    // Use elapsed time so scheduler delays drop intermediate
                    // samples instead of extending every remaining step.
                    let flight = flight_duration(dist);
                    let start = Instant::now();
                    loop {
                        let elapsed = start.elapsed();
                        if elapsed >= flight {
                            break;
                        }
                        let u = elapsed.as_secs_f64() / flight.as_secs_f64();
                        let ease = u * u * (3.0 - 2.0 * u);
                        let omt = 1.0 - ease;
                        let gx = omt * omt * sx + 2.0 * omt * ease * cx + ease * ease * tx;
                        let gy = omt * omt * sy + 2.0 * omt * ease * cy + ease * ease * ty;
                        fx::notify_move(gx.round() as i32, gy.round() as i32);
                        let _ = keys::drive(
                            &[PlannedEvent::MouseMove { x: gx, y: gy }],
                            screen,
                            &layout_fn(layout),
                            &mut self.held,
                            &mut send,
                            &mut |_| {},
                        );
                        std::thread::sleep(flight.saturating_sub(start.elapsed()).min(Duration::from_millis(8)));
                    }
                }
            }
            fx::notify_move(tx.round() as i32, ty.round() as i32);
            if let Some(right) = is_right {
                fx::notify_click(tx.round() as i32, ty.round() as i32, right);
            }
        } else {
            // Even for keyboard-only actions (type / press), pulse the Companion Buddy with a tag.
            fx::notify_action("键盘输入");
            let mut cur = POINT::default();
            if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                fx::notify_move(cur.x, cur.y);
            }
        }
        keys::drive(
            events,
            screen,
            &layout_fn(layout),
            &mut self.held,
            &mut send,
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
        )?;
        Ok("hid-events")
    }
}

fn flight_duration(distance: f64) -> Duration {
    Duration::from_millis((38.0 + 3.5 * distance.sqrt()).min(160.0).round() as u64)
}

#[cfg(test)]
#[test]
fn flight_scales_with_distance_and_caps_long_moves() {
    assert!(flight_duration(40.0) < Duration::from_millis(70));
    assert!(flight_duration(40.0) < flight_duration(500.0));
    assert_eq!(flight_duration(5000.0), Duration::from_millis(160));
}

fn first_pointer_xy(events: &[PlannedEvent]) -> Option<(f64, f64)> {
    for ev in events {
        if let PlannedEvent::MouseMove { x, y } = *ev {
            return Some((x, y));
        }
    }
    None
}

fn click_button_right(events: &[PlannedEvent]) -> Option<bool> {
    for ev in events {
        if let PlannedEvent::MouseDown { button } = ev {
            return Some(matches!(button, freefall_client_core::lines::Button::Right));
        }
    }
    None
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        match mode {
            Mode::Background => background(events, target.ok_or("no_target_app")?, &mut self.last_focus),
            Mode::Drive => self.drive(events, target),
            Mode::DryRun | Mode::Guide => Err("bad_command: nothing is posted in this mode".into()),
        }
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let (screen, layout) = screen_and_layout();
        let records = keys::release_records(&self.held, screen, &layout_fn(layout));
        // Forget them either way: retrying a blocked release would only repeat.
        self.held.clear();
        if send(&records) < records.len() {
            return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
        }
        Ok(names)
    }

    fn open(&mut self, target: &str) -> Result<&'static str, String> {
        let raw = target.trim();
        if raw.is_empty() || raw.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
            return Err("bad_command: empty or invalid open target".into());
        }
        let mapped = match raw.to_lowercase().as_str() {
            "notepad" | "notepad.exe" | "记事本" | "記事本" => "notepad.exe",
            "calculator" | "calc" | "calc.exe" | "计算器" | "計算機" => "calc.exe",
            "paint" | "mspaint" | "mspaint.exe" | "画图" => "mspaint.exe",
            "edge" | "msedge" | "microsoft edge" | "浏览器" => "msedge.exe",
            "chrome" | "google chrome" => "chrome.exe",
            "explorer" | "file explorer" | "资源管理器" | "文件资源管理器" => "explorer.exe",
            "terminal" | "windows terminal" | "wt" | "终端" => "wt.exe",
            "settings" | "设置" | "設定" => "ms-settings:",
            _ => raw,
        };
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = mapped.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: ShellExecuteW launches the target without invoking a command shell.
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            return Err(format!("open failed for '{mapped}' (code {})", res.0 as isize));
        }
        // Visual Liquid Glass ripple at screen center when launching an app.
        let cx = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) } / 2;
        let cy = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) } / 2;
        fx::notify_click(cx, cy, false);
        // Give the launched window a moment to appear and take foreground focus.
        std::thread::sleep(Duration::from_millis(450));
        Ok("shell-execute")
    }
}
