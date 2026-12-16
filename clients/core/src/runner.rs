//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.

use std::time::{Duration, Instant};

use crate::backend::{Backends, MicInput, PttEvent, VoiceOut};
use crate::fakes;
use crate::plan::Mapping;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, InkDrawEvent, LiveActivityEvent, Mode};
use crate::session::{Client, ClientConfig, UserMonitor};
use crate::transport::WsTransport;

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    pub voice: bool,
    pub speak: bool,
    pub live: bool,
    pub desktop: bool,
    pub overlay: bool,
    pub no_border: bool,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        voice: false,
        speak: false,
        live: false,
        desktop: false,
        overlay: false,
        no_border: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--voice" => {
                a.voice = true;
                a.speak = true;
            }
            "--speak" => a.speak = true,
            "--no-speak" => a.speak = false,
            "--live" => {
                a.live = true;
                a.speak = true;
            }
            "--desktop" => {
                a.desktop = true;
                a.overlay = true;
                a.voice = true;
                a.speak = true;
            }
            "--overlay" => a.overlay = true,
            "--no-overlay" => a.overlay = false,
            "--no-border" => a.no_border = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // Headless CLI refuses drive mode (no consent UI). Desktop mode unlocks it
    // only after an explicit OS consent dialog sets `VoiceHooks::drive_consent`.
    if a.mode == Mode::Drive && !a.desktop {
        return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
    }
    Ok(a)
}

pub const USAGE: &str =
    "usage: [--fake] [--desktop] [--overlay|--no-overlay] [--no-border] [--brain URL] [--text TEXT] [--voice] [--speak|--no-speak] [--live] [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    match run(client_name, &a, backends) {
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

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
}

/// Connect, send one request, answer the brain until the task ends or time is up.
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(
        client_name,
        a,
        backends,
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
        },
    )
}

/// Optional voice/audio/desktop seams attached to [`run_with_voice`].
pub struct VoiceHooks {
    /// Push-to-talk hotkey transitions (Ctrl+Space on Windows).
    pub ptt_events: Box<dyn FnMut() -> Vec<PttEvent>>,
    /// Live microphone capture (24 kHz mono PCM16).
    pub mic: Option<Box<dyn MicInput>>,
    /// Spoken output (offline TTS + Live `0x03` voice stream).
    pub voice: Option<Box<dyn VoiceOut>>,
    /// Desktop UI status callback `(state_kind, detail)` for the floating overlay.
    pub on_status: Option<Box<dyn FnMut(&str, &str)>>,
    /// Screen draw command hook `(draw_line, frame_mapping)` for Guide mode drawings.
    pub on_draw: Option<Box<dyn FnMut(&str, Mapping)>>,
    /// Screen `ink.draw` event hook `(event, latest_frame_mapping)`.
    pub on_ink: Option<Box<dyn FnMut(&InkDrawEvent, Option<Mapping>)>>,
    /// Interactive risk-confirmation handler (returns true if user approved).
    pub on_confirm: Option<Box<dyn FnMut(&str) -> bool>>,
    /// Returns true when the user clicks the Stop button on the floating island.
    pub poll_stop: Box<dyn FnMut() -> bool>,
    /// Desktop UI poll hook (returns true when user clicks Quit in the tray).
    pub poll_ui: Box<dyn FnMut() -> bool>,
    /// Explicit user consent for Drive mode (set only after OS consent dialog).
    pub drive_consent: bool,
}

impl Default for VoiceHooks {
    fn default() -> Self {
        Self {
            ptt_events: Box::new(Vec::new),
            mic: None,
            voice: None,
            on_status: None,
            on_draw: None,
            on_ink: None,
            on_confirm: None,
            poll_stop: Box::new(|| false),
            poll_ui: Box::new(|| false),
            drive_consent: false,
        }
    }
}

fn pcm16_rms(pcm: &[u8]) -> f32 {
    let samples = pcm.len() / 2;
    if samples == 0 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    for chunk in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64;
        sum += s * s;
    }
    (sum / samples as f64).sqrt() as f32
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    run_with_voice(client_name, a, backends, hooks, VoiceHooks::default())
}

/// [`run_with`] plus optional microphone, TTS/voice playback, and push-to-talk hotkey.
pub fn run_with_voice(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    mut vhooks: VoiceHooks,
) -> Result<Vec<String>, String> {
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.drive_consent = vhooks.drive_consent;
    if let Some(name) = &a.private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(v) = vhooks.voice.take() {
        c.set_voice_out(v);
    }
    if let Some(cb) = vhooks.on_draw.take() {
        c.set_on_draw(cb);
    }
    if let Some(cb) = vhooks.on_confirm.take() {
        c.set_confirm_handler(cb);
    }
    let created = c.start(Duration::from_secs(5))?;
    let mut out = vec![format!("session {} with {}", created.session, created.brain)];
    c.capture_once()?;
    if a.live {
        c.start_live(None)?;
        if let Some(mic) = vhooks.mic.as_mut() {
            mic.start()?;
        }
    }
    if let Some(text) = &a.text {
        c.send_text(text)?;
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let mut last_frame = Instant::now();
    let mut last_action = None;
    let mut live_pill = LivePill::default();
    let stay_open = a.voice || a.live || a.desktop;
    let mut ended = a.text.is_none() && !stay_open;
    let mut ptt_active = false;
    let mut barge_in = BargeIn::default();
    let mut transcribing_since: Option<Instant> = None;
    let mut active_task_id: Option<String> = None;
    let mut said_in_active_task = false;
    let mut reported_done_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    while Instant::now() < deadline && !ended {
        if (vhooks.poll_ui)() {
            break;
        }
        if (vhooks.poll_stop)() {
            live_pill = LivePill::default();
            barge_in.pending.clear();
            let _ = c.interrupt_active();
            if let Some(cb) = vhooks.on_status.as_mut() {
                cb("idle", if a.live { "已暂停，随时继续说话" } else { "已停止" });
            }
            eprintln!("[live-state] listening");
        }
        c.poll_user()?;
        if c.stopped() {
            break;
        }
        if let Some(since) = transcribing_since
            && since.elapsed() >= Duration::from_secs(20)
        {
            transcribing_since = None;
        }
        if a.voice && !a.live {
            for ev in (vhooks.ptt_events)() {
                match ev {
                    PttEvent::Down if transcribing_since.is_some() => {
                        if let Some(cb) = vhooks.on_status.as_mut() {
                            cb("working", "Still transcribing, please wait...");
                        }
                        eprintln!("[transcribing in progress, ignoring Ctrl+Space]");
                    }
                    PttEvent::Down if !ptt_active => {
                        c.stop_speaking();
                        if let Some(mic) = vhooks.mic.as_mut() {
                            if let Err(e) = mic.start() {
                                eprintln!("mic error: {e}");
                            } else {
                                ptt_active = true;
                                if let Some(cb) = vhooks.on_status.as_mut() {
                                    cb("listening", "Release Ctrl+Space to send");
                                }
                                eprintln!("[listening... release Ctrl+Space to send]");
                            }
                        }
                    }
                    PttEvent::Up if ptt_active => {
                        ptt_active = false;
                        if let Some(mic) = vhooks.mic.as_mut() {
                            for chunk in mic.drain() {
                                c.send_audio(&chunk)?;
                            }
                            let tail = mic.stop();
                            if !tail.is_empty() {
                                c.send_audio(&tail)?;
                            }
                            c.end_audio()?;
                            transcribing_since = Some(Instant::now());
                            if let Some(cb) = vhooks.on_status.as_mut() {
                                cb("working", "Transcribing...");
                            }
                            eprintln!("[transcribing...]");
                        }
                    }
                    _ => {}
                }
            }
        }
        if (ptt_active || a.live)
            && let Some(mic) = vhooks.mic.as_mut()
        {
            let mut speaking = a.live && c.is_speaking();
            if !speaking {
                barge_in.pending.clear();
            }
            for chunk in mic.drain() {
                if speaking {
                    if let Some(onset) = barge_in.push(chunk) {
                        c.stop_speaking();
                        speaking = false;
                        for voice in onset {
                            c.send_audio(&voice)?;
                        }
                    }
                } else {
                    c.send_audio(&chunk)?;
                }
            }
        }
        let poll_ms = if ptt_active || a.live || transcribing_since.is_some() || active_task_id.is_some() {
            10
        } else {
            50
        };
        let event = c.pump(Duration::from_millis(poll_ms))?;
        if a.live
            && let Some(cb) = vhooks.on_status.as_mut()
        {
            if let Some(BrainEvent::LiveActivity(activity)) = &event {
                let (tone, detail) = live_pill.activity(activity);
                cb(tone, detail);
            } else if matches!(event, Some(BrainEvent::LiveState(_))) {
                live_pill = LivePill::default();
            } else if let Some((tone, detail)) = live_pill.audio(c.is_speaking()) {
                cb(tone, detail);
            }
        }
        match event {
            Some(BrainEvent::Commands(_)) if a.live => last_action = Some(Instant::now()),
            Some(BrainEvent::TaskUpdated(t)) => {
                transcribing_since = None;
                let tid = t.task_id.to_string();
                if stay_open && !t.title.is_empty() && t.state == "active" {
                    if active_task_id.as_deref() != Some(tid.as_str()) {
                        active_task_id = Some(tid.clone());
                        said_in_active_task = false;
                        if let Some(cb) = vhooks.on_status.as_mut() {
                            cb("working", &t.title);
                        }
                        eprintln!("[transcript] {}", t.title);
                    }
                }
                if matches!(t.state.as_str(), "done" | "stopped") {
                    if stay_open && active_task_id.as_deref() == Some(tid.as_str()) && reported_done_ids.insert(tid) {
                        let summary = t
                            .notes
                            .last()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && *s != "done" && *s != "stopped" && *s != "asked");
                        if let Some(text) = summary
                            && !said_in_active_task
                        {
                            if let Some(cb) = vhooks.on_status.as_mut() {
                                cb("speaking", text);
                            }
                            eprintln!("[done] {text}");
                            c.speak(text);
                        } else if let Some(cb) = vhooks.on_status.as_mut() {
                            cb("idle", "Hold Ctrl+Space to talk");
                        }
                        active_task_id = None;
                    }
                    if !stay_open {
                        ended = true;
                    }
                }
            }
            Some(BrainEvent::Say(s)) if stay_open => {
                transcribing_since = None;
                said_in_active_task = true;
                if let Some(cb) = vhooks.on_status.as_mut() {
                    cb("speaking", &s.text);
                }
                eprintln!("[say] {}", s.text);
            }
            Some(BrainEvent::LiveState(ls)) if stay_open => {
                if let Some(err) = ls.error.as_deref() {
                    if let Some(cb) = vhooks.on_status.as_mut() {
                        cb("error", err);
                    }
                    eprintln!("[error] live: {err}");
                } else if ls.on {
                    let detail = ls.provider.as_deref().unwrap_or("Gemini Live 实时流");
                    if let Some(cb) = vhooks.on_status.as_mut() {
                        cb("listening", detail);
                    }
                    eprintln!("[live-state] listening");
                } else {
                    if let Some(cb) = vhooks.on_status.as_mut() {
                        cb("idle", "Live 已断开");
                    }
                    eprintln!("[live-state] idle");
                }
            }
            Some(BrainEvent::LiveTranscript(lt)) if stay_open => {
                let t = lt.text.trim();
                if !t.is_empty() && lt.is_final {
                    if lt.role == "user" {
                        if !live_pill.busy()
                            && let Some(cb) = vhooks.on_status.as_mut()
                        {
                            cb("working", t);
                        }
                        eprintln!("[transcript] {t}");
                    } else {
                        if !live_pill.busy()
                            && let Some(cb) = vhooks.on_status.as_mut()
                        {
                            cb(if c.is_speaking() { "speaking" } else { "idle" }, "");
                        }
                        eprintln!("[say] {t}");
                    }
                }
            }
            Some(BrainEvent::InkDraw(ink)) if stay_open => {
                if let Some(cb) = vhooks.on_ink.as_mut() {
                    cb(&ink, c.latest_mapping());
                }
            }
            Some(BrainEvent::Error(e)) if stay_open => {
                transcribing_since = None;
                if let Some(cb) = vhooks.on_status.as_mut() {
                    cb("error", &e.message);
                }
                eprintln!("[error] {}: {}", e.code, e.message);
            }
            _ => {}
        }
        if c.stopped() {
            break; // Esc twice while a batch ran
        }
        // Refresh the local ring while a menu or screen is changing. The
        // provider's video rate remains independently capped by LiveAgent.
        // Avoid high-frequency screen grabs while audio is actively speaking so
        // capture latency cannot starve the audio render queue.
        let active = last_action.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        let interval = if active && !(a.live && c.is_speaking()) { 250 } else { 1000 };
        if last_frame.elapsed() >= Duration::from_millis(interval) {
            if a.live && c.is_speaking() {
                let _ = c.pump(Duration::from_millis(1))?;
            }
            c.capture_once()?;
            last_frame = Instant::now();
        }
    }
    // If TTS is still speaking after a one-shot task completes, let it finish
    // playing while continuing to poll Esc so the user can interrupt instantly.
    if ended && !c.stopped() && c.is_speaking() {
        let speech_deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < speech_deadline && c.is_speaking() && !c.stopped() {
            c.poll_user()?;
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if ptt_active || a.live {
        if let Some(mic) = vhooks.mic.as_mut() {
            let _ = mic.stop();
        }
        if a.live {
            let _ = c.stop_live();
        }
    }
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        out.push(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.clone().unwrap_or_default()
        ));
    }
    out.extend(c.said.iter().map(|s| format!("say: {s}")));
    if c.stopped() {
        out.push("stopped: Esc pressed twice".into());
    } else if !ended && !stay_open {
        out.push("timed out before the task ended".into());
    }
    if !released.is_empty() {
        out.push(format!("released: {}", released.join(", ")));
    }
    Ok(out)
}

/// Require four consecutive clearly voiced chunks (~160 ms) above speaker-echo
/// levels, while retaining the start of the word.
#[derive(Default)]
struct BargeIn {
    pending: Vec<Vec<u8>>,
}

impl BargeIn {
    fn push(&mut self, chunk: Vec<u8>) -> Option<Vec<Vec<u8>>> {
        if pcm16_rms(&chunk) < 2800.0 {
            self.pending.clear();
            return None;
        }
        self.pending.push(chunk);
        (self.pending.len() == 4).then(|| std::mem::take(&mut self.pending))
    }
}

type PillStatus = (&'static str, &'static str);

#[derive(Default)]
struct LivePill {
    user: bool,
    speaking: bool,
    task: Option<PillStatus>,
}

impl LivePill {
    fn busy(&self) -> bool {
        self.user || self.task.is_some() || self.speaking
    }

    fn status(&self) -> PillStatus {
        if self.user {
            ("listening", "")
        } else if let Some(status) = self.task {
            status
        } else if self.speaking {
            ("speaking", "")
        } else {
            ("idle", "")
        }
    }

    fn activity(&mut self, ev: &LiveActivityEvent) -> PillStatus {
        if ev.who == "user" {
            self.user = ev.active;
            if !self.busy() {
                return ("working", "正在理解");
            }
        } else if ev.interrupted {
            self.speaking = false;
        } else if let Some(phase) = ev.phase.as_deref() {
            self.task = match phase {
                "locating" => Some(("working", "正在定位")),
                "executing" => Some(("working", "正在操作")),
                "checking" => Some(("working", "正在核对")),
                _ => None,
            };
            if phase == "failed" && !self.busy() {
                return ("error", "未能完成");
            }
        }
        self.status()
    }

    fn audio(&mut self, playing: bool) -> Option<PillStatus> {
        if self.speaking == playing {
            return None;
        }
        self.speaking = playing;
        Some(self.status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn barge_in_rejects_pops_and_retains_the_entire_voiced_onset() {
        let frame = |sample: i16| sample.to_le_bytes().repeat(320);
        let mut gate = BargeIn::default();
        assert!(gate.push(frame(4000)).is_none());
        assert!(gate.push(frame(2000)).is_none()); // below echo threshold resets gate
        assert!(gate.push(frame(3000)).is_none());
        assert!(gate.push(frame(-3200)).is_none());
        assert!(gate.push(frame(3500)).is_none());
        let onset = gate.push(frame(4000)).unwrap();
        assert_eq!(onset, vec![frame(3000), frame(-3200), frame(3500), frame(4000)]);
        assert!(gate.pending.is_empty());
    }

    #[test]
    fn user_activity_takes_priority_over_tool_and_playback() {
        let mut pill = LivePill::default();
        let mut update = |data: &str| {
            let text = format!(r#"{{"type":"live.activity","id":"x","ts":0,"data":{data}}}"#);
            let BrainEvent::LiveActivity(ev) = BrainEvent::parse(&text).unwrap() else {
                panic!()
            };
            pill.activity(&ev)
        };
        assert_eq!(update(r#"{"who":"agent","active":true,"phase":"locating"}"#).1, "正在定位");
        assert_eq!(update(r#"{"who":"user","active":true}"#).0, "listening");
        assert_eq!(update(r#"{"who":"agent","active":true,"phase":"executing"}"#).0, "listening");
        assert_eq!(update(r#"{"who":"user","active":false}"#).1, "正在操作");
        assert_eq!(update(r#"{"who":"agent","active":false,"phase":"cancelled"}"#).0, "idle");
        assert_eq!(pill.audio(true), Some(("speaking", "")));
        assert_eq!(pill.audio(true), None);
        assert_eq!(pill.audio(false), Some(("idle", "")));
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }
}
