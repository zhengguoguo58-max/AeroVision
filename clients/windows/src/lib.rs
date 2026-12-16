//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - capture: Windows.Graphics.Capture. Full screen (the default): one
//!   monitor item. Private mode (opt-in): one item per top-level window of
//!   the bound process (pid plus creation time), composited on black; no
//!   window, no frame ([`frame`], [`winlist`], `win::capture`).
//! - accessibility: UI Automation, one cache request on the target's own
//!   windows; password fields are never read ([`uia`], `win::ax`).
//! - input: UIA patterns (Invoke, Toggle, Select, Value, SetFocus) for
//!   element lines and posted window messages for raw lines in background
//!   mode, never moving the pointer ([`background`]); SendInput tagged with
//!   EVENT_TAG only in drive mode, refused while a modifier is held ([`keys`]).
//! - user monitor: low-level keyboard and mouse hooks; Esc twice stops
//!   everything, user input takes over ([`hooks`], `win::monitor`).
//!
//! Everything that decides something is OS-neutral and tested on any OS.
//! The `win` module only calls the Windows APIs and is compiled on Windows
//! (checked from a Mac with `make check-windows`).

pub mod audio;
pub mod background;
pub mod frame;
pub mod hooks;
pub mod keys;
pub mod uia;
pub mod winlist;

#[cfg(windows)]
pub mod win;

use freefall_client_core::fakes;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks, VoiceHooks};

pub const CLIENT_NAME: &str = "freefall-windows/0.1";

/// Shown before the first frame: what is shared, with whom, and how to stop.
pub fn disclosure(a: &Args) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. \
         Windows draws a yellow border around what is shared. Press Esc twice to stop everything. \
         Esc twice may not reach Freefall while a window running as administrator has focus; \
         click another window first, or close this terminal to stop.",
        a.brain
    )
}

/// The binary: `--fake` runs the fake backends on any OS; otherwise the real
/// Windows backends (Windows only).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = maybe_handle_keys_cli(&args) {
        return code;
    }
    let a = match runner::parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let result = if a.fake {
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run(CLIENT_NAME, &a, backends)
    } else {
        eprintln!("{}", disclosure(&a));
        real(&a)
    };
    match result {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

#[cfg(windows)]
fn maybe_handle_keys_cli(args: &[String]) -> Option<i32> {
    match args.first().map(String::as_str) {
        Some("--list-keys") => {
            for &acct in win::cred::KNOWN_ACCOUNTS {
                let status = if win::cred::has(acct) { "saved" } else { "missing" };
                println!("{acct:<28} {status}");
            }
            Some(0)
        }
        Some("--set-key") => {
            let Some(acct) = args.get(1) else {
                eprintln!("usage: --set-key <ENV_VAR_NAME>  (reads secret from stdin)");
                return Some(2);
            };
            eprint!("Enter secret for {acct} (will be stored in Windows Credential Manager): ");
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                eprintln!("error: failed to read secret from stdin");
                return Some(1);
            }
            let secret = line.trim();
            if secret.is_empty() {
                eprintln!("error: empty secret");
                return Some(2);
            }
            match win::cred::save(acct, secret) {
                Ok(()) => {
                    println!("Saved {acct} in Windows Credential Manager.");
                    Some(0)
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    Some(1)
                }
            }
        }
        Some("--delete-key") => {
            let Some(acct) = args.get(1) else {
                eprintln!("usage: --delete-key <ENV_VAR_NAME>");
                return Some(2);
            };
            match win::cred::delete(acct) {
                Ok(()) => {
                    println!("Removed {acct} from Windows Credential Manager.");
                    Some(0)
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    Some(1)
                }
            }
        }
        _ => None,
    }
}

#[cfg(not(windows))]
fn maybe_handle_keys_cli(_args: &[String]) -> Option<i32> {
    None
}

#[cfg(windows)]
fn real(a: &Args) -> Result<Vec<String>, String> {
    win::init()?;
    win::capture::set_border_required(!a.no_border);
    let mut drive_consent = false;
    if a.mode == freefall_client_core::protocol::Mode::Drive {
        if !win::tray::confirm_drive_consent(a.private.as_deref()) {
            return Err("drive mode declined by user".into());
        }
        drive_consent = true;
    }

    // In desktop mode, auto-start the local Python Brain inside a kill-on-close
    // Win32 Job Object with keys read from Windows Credential Manager.
    let _brain = if a.desktop {
        let keys = win::cred::saved_env_keys();
        Some(win::brain::ensure(&a.brain, None, &[], &keys)?)
    } else {
        None
    };

    let target = a.private.as_deref().map(win::find_target).transpose()?;
    let backends = win::backends(target)?;
    let mut monitor = win::monitor::Monitor::start()?;
    let ptt_rx = monitor.take_ptt_rx();
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: target.unwrap_or(FAKE_TARGET),
        // The session owns the monitor; the hooks come off when it ends.
        user_events: Box::new(move || monitor.drain()),
    };
    let mic: Option<Box<dyn freefall_client_core::backend::MicInput>> = if a.voice || a.live {
        Some(Box::new(win::audio::WasapiMic::new()))
    } else {
        None
    };
    let voice: Option<Box<dyn freefall_client_core::backend::VoiceOut>> = if a.speak || a.live {
        match win::speech::WinVoiceOut::start() {
            Ok(v) => Some(Box::new(v)),
            Err(e) => {
                eprintln!("warning: spoken output unavailable ({e}); continuing silently");
                None
            }
        }
    } else {
        None
    };

    let overlay = if a.overlay {
        match win::overlay::Overlay::start("AeroVision", "Hold Ctrl+Space to talk") {
            Ok(o) => Some(std::sync::Arc::new(o)),
            Err(e) => {
                eprintln!("warning: overlay unavailable ({e})");
                None
            }
        }
    } else {
        None
    };
    let tray = if a.desktop {
        match win::tray::Tray::start("AeroVision — Hold Ctrl+Space to talk") {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("warning: tray icon unavailable ({e})");
                None
            }
        }
    } else {
        None
    };

    let on_status: Option<Box<dyn FnMut(&str, &str)>> = overlay.as_ref().map(|ov| {
        let ov = ov.clone();
        Box::new(move |kind: &str, detail: &str| {
            let (tone, title, fx_tone) = match kind {
                "listening" => (win::overlay::PillTone::Listening, "Listening", 1u8),
                "working" => (win::overlay::PillTone::Working, "AeroVision", 2u8),
                "speaking" => (win::overlay::PillTone::Speaking, "Speaking", 3u8),
                "error" => (win::overlay::PillTone::Error, "Notice", 4u8),
                _ => (win::overlay::PillTone::Idle, "AeroVision", 0u8),
            };
            win::fx::notify_tone(fx_tone);
            ov.set_status(tone, title, detail);
        }) as Box<dyn FnMut(&str, &str)>
    });

    let on_draw: Option<Box<dyn FnMut(&str, freefall_client_core::plan::Mapping)>> = if a.overlay {
        Some(Box::new(|line: &str, m: freefall_client_core::plan::Mapping| {
            let sx = (m.region[2] / m.frame[0].max(1) as f64) as f32;
            let sy = (m.region[3] / m.frame[1].max(1) as f64) as f32;
            win::draw::handle_draw_line(line, sx, sy, m.region[0] as f32, m.region[1] as f32);
        }))
    } else {
        None
    };

    let on_ink: Option<
        Box<dyn FnMut(&freefall_client_core::protocol::InkDrawEvent, Option<freefall_client_core::plan::Mapping>)>,
    > = if a.overlay {
        Some(Box::new(
            |ink: &freefall_client_core::protocol::InkDrawEvent,
             mapping: Option<freefall_client_core::plan::Mapping>| {
                let (sx, sy, ox, oy) = mapping
                    .map(|m| {
                        (
                            (m.region[2] / m.frame[0].max(1) as f64) as f32,
                            (m.region[3] / m.frame[1].max(1) as f64) as f32,
                            m.region[0] as f32,
                            m.region[1] as f32,
                        )
                    })
                    .unwrap_or((1.0, 1.0, 0.0, 0.0));
                let ttl = ink.ttl_ms.unwrap_or(1400);
                let color = ink.color.as_deref();
                let p = &ink.params;
                let f = |k: &str| p.get(k).and_then(|v| v.as_f64()).map(|v| v as f32);
                match ink.shape.as_str() {
                    "clear" => win::draw::clear(),
                    "circle" => {
                        if let (Some(x), Some(y)) = (f("x"), f("y")) {
                            let w = f("w").unwrap_or(32.0);
                            let h = f("h").unwrap_or(32.0);
                            let cx = ox + (x + w * 0.5) * sx;
                            let cy = oy + (y + h * 0.5) * sy;
                            let r = (w.max(h) * 0.5 * ((sx + sy) * 0.5)).max(14.0);
                            win::draw::add_shape(
                                win::draw::DrawShape::Circle {
                                    x: cx,
                                    y: cy,
                                    r,
                                    label: None,
                                },
                                color,
                                ttl,
                            );
                        }
                    }
                    "rect" | "box" | "highlight" => {
                        if let (Some(x), Some(y), Some(w), Some(h)) = (f("x"), f("y"), f("w"), f("h")) {
                            win::draw::add_shape(
                                win::draw::DrawShape::Rect {
                                    x: ox + x * sx,
                                    y: oy + y * sy,
                                    w: (w * sx).max(12.0),
                                    h: (h * sy).max(12.0),
                                    label: None,
                                },
                                color,
                                ttl,
                            );
                        }
                    }
                    _ => {}
                }
            },
        ))
    } else {
        None
    };

    let on_confirm: Option<Box<dyn FnMut(&str) -> bool>> = overlay.as_ref().map(|ov| {
        let ov = ov.clone();
        Box::new(move |summary: &str| ov.request_confirm(summary, std::time::Duration::from_secs(20)))
            as Box<dyn FnMut(&str) -> bool>
    });

    let ov_stop = overlay.clone();
    let poll_stop: Box<dyn FnMut() -> bool> = Box::new(move || {
        let Some(ref ov) = ov_stop else { return false };
        let mut stopped = false;
        for act in ov.drain_actions() {
            if act == win::overlay::OverlayAction::Stop {
                win::draw::clear();
                stopped = true;
            }
        }
        stopped
    });

    let mut overlay_visible = true;
    let ov_toggle = overlay.clone();
    let poll_ui: Box<dyn FnMut() -> bool> = Box::new(move || {
        let Some(ref t) = tray else { return false };
        for ev in t.drain() {
            match ev {
                win::tray::TrayEvent::ToggleOverlay => {
                    overlay_visible = !overlay_visible;
                    if let Some(ref ov) = ov_toggle {
                        ov.set_visible(overlay_visible);
                    }
                }
                win::tray::TrayEvent::Quit => return true,
                win::tray::TrayEvent::SetMode(_) => {}
            }
        }
        false
    });

    let vhooks = VoiceHooks {
        ptt_events: Box::new(move || {
            ptt_rx
                .as_ref()
                .map(|rx| rx.try_iter().collect())
                .unwrap_or_default()
        }),
        mic,
        voice,
        on_status,
        on_draw,
        on_ink,
        on_confirm,
        poll_stop,
        poll_ui,
        drive_consent,
    };
    if a.voice || a.live {
        match win::audio::default_mic_name() {
            Ok(name) => eprintln!("Microphone: {name}"),
            Err(e) => eprintln!("Microphone: unavailable ({e})"),
        }
    }
    if a.speak || a.live {
        match win::audio::default_speaker_name() {
            Ok(name) => eprintln!("Speaker: {name}"),
            Err(e) => eprintln!("Speaker: unavailable ({e})"),
        }
    }
    if a.overlay {
        win::fx::start();
        win::draw::start();
    }
    if a.voice && !a.live {
        eprintln!("Push-to-talk ready: hold Ctrl+Space to speak, release to send.");
    }
    let res = runner::run_with_voice(CLIENT_NAME, a, backends, hooks, vhooks);
    win::draw::stop();
    win::fx::stop();
    res
}

#[cfg(not(windows))]
fn real(_: &Args) -> Result<Vec<String>, String> {
    let _ = RunHooks {
        target: FAKE_TARGET,
        user_events: Box::new(Vec::new),
    };
    Err("the real Windows backends run on Windows only; use --fake here".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disclosure_names_what_is_shared() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        assert!(disclosure(&full).contains("full screen"));
        assert!(disclosure(&full).contains("Esc twice"));
        assert!(
            disclosure(&full).contains("running as administrator has focus"),
            "the hooks' known gap is said"
        );
        let private = runner::parse_args(&["--private".to_string(), "notepad".to_string()]).unwrap();
        assert!(disclosure(&private).contains("only the windows of notepad"));
    }

    #[test]
    fn real_backends_say_where_they_run() {
        #[cfg(not(windows))]
        assert!(
            real(&runner::parse_args(&[]).unwrap())
                .unwrap_err()
                .contains("Windows only")
        );
    }
}
