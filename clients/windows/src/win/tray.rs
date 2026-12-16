//! System tray icon (`Shell_NotifyIconW`) and Drive-mode explicit consent dialog (`MessageBoxW`).

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON,
    IDI_APPLICATION, IDYES, LR_DEFAULTCOLOR, LoadIconW, MB_DEFBUTTON2, MB_ICONWARNING, MB_TOPMOST, MB_YESNO,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_RBUTTONUP, WNDCLASSW, WINDOW_EX_STYLE, WS_OVERLAPPED,
};
use windows::core::PCWSTR;

const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
const CMD_TOGGLE_OVERLAY: usize = 1001;
const CMD_MODE_DRYRUN: usize = 1002;
const CMD_MODE_BACKGROUND: usize = 1003;
const CMD_MODE_DRIVE: usize = 1004;
const CMD_QUIT: usize = 1005;

static TRAY_TX: OnceLock<Mutex<Option<Sender<TrayEvent>>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleOverlay,
    SetMode(Mode),
    Quit,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Explicit Win32 confirmation dialog before enabling Drive mode (real pointer/keyboard injection).
/// Defaults to "No" (`MB_DEFBUTTON2`) so accidental Enter never grants Drive access.
pub fn confirm_drive_consent(target: Option<&str>) -> bool {
    let scope = match target {
        Some(app) => format!("target application '{app}' (Private mode)"),
        None => "your full desktop".into(),
    };
    let body = format!(
        "Enable AeroVision Drive mode for {scope}?\n\n\
         • AeroVision will move your real mouse pointer and send keyboard input.\n\
         • Press Esc twice within 1 second at any time to stop everything.\n\
         • Touching your mouse or keyboard immediately pauses the agent.\n\
         • Note: Esc twice cannot reach AeroVision while an administrator window has focus.\n\n\
         Allow Drive mode for this session?"
    );
    let title = to_wide("AeroVision — Allow Drive Mode?");
    let text = to_wide(&body);
    // SAFETY: NUL-terminated UTF-16 strings passed to MessageBoxW.
    let res = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST,
        )
    };
    res == IDYES
}

/// System tray icon running on its own Win32 message-loop thread.
pub struct Tray {
    hwnd: isize,
    rx: Receiver<TrayEvent>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    pub fn start(tooltip: &str) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let slot = TRAY_TX.get_or_init(|| Mutex::new(None));
        *slot.lock().map_err(|_| "tray: poisoned")? = Some(tx);

        let tip = tooltip.to_string();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
        let thread = std::thread::Builder::new()
            .name("freefall-tray".into())
            .spawn(move || tray_thread(tip, ready_tx))
            .map_err(|e| format!("tray thread: {e}"))?;

        let hwnd = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "tray icon did not start")??;

        Ok(Self {
            hwnd,
            rx,
            thread: Some(thread),
        })
    }

    pub fn drain(&self) -> Vec<TrayEvent> {
        self.rx.try_iter().collect()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(slot) = TRAY_TX.get()
            && let Ok(mut g) = slot.lock()
        {
            *g = None;
        }
        if self.hwnd != 0 {
            // SAFETY: asks tray thread to remove icon and exit cleanly.
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn emit(ev: TrayEvent) {
    if let Some(slot) = TRAY_TX.get()
        && let Ok(g) = slot.lock()
        && let Some(tx) = g.as_ref()
    {
        let _ = tx.send(ev);
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY_CALLBACK => {
            if (lparam.0 as u32) == WM_RBUTTONUP {
                unsafe { show_context_menu(hwnd) };
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                CMD_TOGGLE_OVERLAY => emit(TrayEvent::ToggleOverlay),
                CMD_MODE_DRYRUN => emit(TrayEvent::SetMode(Mode::DryRun)),
                CMD_MODE_BACKGROUND => emit(TrayEvent::SetMode(Mode::Background)),
                CMD_MODE_DRIVE => emit(TrayEvent::SetMode(Mode::Drive)),
                CMD_QUIT => emit(TrayEvent::Quit),
                _ => {}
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

unsafe fn show_context_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(to_wide("AeroVision (Hold Ctrl+Space)").as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_TOGGLE_OVERLAY,
            PCWSTR(to_wide("Show / Hide Status Pill").as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_MODE_DRYRUN, PCWSTR(to_wide("Mode: Dry-run (safe)").as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_MODE_BACKGROUND, PCWSTR(to_wide("Mode: Background").as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_MODE_DRIVE, PCWSTR(to_wide("Mode: Drive (consent required)").as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(to_wide("Quit AeroVision").as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

const APP_ICO_BYTES: &[u8] = include_bytes!("../../../windows-ui/Assets/freefall.ico");

/// Load the embedded AeroVision multi-frame `.ico` at the system small-icon size
/// so the notification area shows the real brand icon instead of `IDI_APPLICATION`.
unsafe fn load_tray_icon() -> (HICON, bool) {
    unsafe {
        let target_w = GetSystemMetrics(SM_CXSMICON).max(16);
        let target_h = GetSystemMetrics(SM_CYSMICON).max(16);
        if let Some(frame) = select_ico_frame(APP_ICO_BYTES, target_w as u32)
            && let Ok(hicon) = CreateIconFromResourceEx(frame, true, 0x0003_0000, target_w, target_h, LR_DEFAULTCOLOR)
            && !hicon.is_invalid()
        {
            return (hicon, true);
        }
        (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false)
    }
}

fn select_ico_frame(ico: &[u8], target: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let kind = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || kind != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let base = 6 + i * 16;
        let w = match ico[base] {
            0 => 256u32,
            v => v as u32,
        };
        let size = u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]]) as usize;
        let offset = u32::from_le_bytes([ico[base + 12], ico[base + 13], ico[base + 14], ico[base + 15]]) as usize;
        if size == 0 || offset.checked_add(size).is_none_or(|end| end > ico.len()) {
            continue;
        }
        // Prefer exact match, otherwise smallest frame >= target, otherwise largest available.
        let rank = if w == target {
            0
        } else if w > target {
            w - target
        } else {
            1000 + (target - w)
        };
        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, &ico[offset..offset + size]));
        }
    }
    best.map(|(_, slice)| slice)
}

fn tray_thread(tooltip: String, ready: Sender<Result<isize, String>>) {
    // SAFETY: Win32 message-only tray window + Shell_NotifyIconW on dedicated thread.
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class_name = to_wide("FreefallTrayMessageWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(to_wide("AeroVision Tray").as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("tray CreateWindowExW: {e}")));
                return;
            }
        };

        let (hicon, owned_icon) = load_tray_icon();
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: hicon,
            ..Default::default()
        };
        let tip_wide: Vec<u16> = tooltip.encode_utf16().take(127).collect();
        nid.szTip[..tip_wide.len()].copy_from_slice(&tip_wide);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if owned_icon {
            let _ = DestroyIcon(hicon);
        }
    }
}
