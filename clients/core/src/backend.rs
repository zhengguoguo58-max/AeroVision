//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
}

pub trait Capture {
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Full-screen mode accessibility tree (foreground window + desktop icons + taskbar),
    /// skipping password fields and the client's own windows. Defaults to empty on platforms
    /// that have not implemented full-screen AX yet.
    fn screen_tree(&mut self, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        Ok(Vec::new())
    }
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post events. Background mode delivers to `target` only (no pointer
    /// takeover); drive mode posts system input. Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String>;
    /// Keys and buttons the agent holds down now (`plan::Held::names`). A
    /// backend that posts system input tracks them, leaves them out of its
    /// "user holds a modifier" check, and lets go of them in `release_all`.
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    /// Let go of everything the agent holds; returns what was released. The
    /// session calls it on Esc twice, user takeover, a failed post, `release
    /// all` and exit. A backend whose post fails part way through also
    /// releases before returning the error.
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Launch a desktop app, folder, or URL (`open` command in Drive/Background mode).
    fn open(&mut self, _target: &str) -> Result<&'static str, String> {
        Err("bad_command: this client cannot open apps or folders yet".into())
    }
}

/// Push-to-talk hotkey transitions from the OS input monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttEvent {
    Down,
    Up,
}

/// Live microphone capture producing 24 kHz mono 16-bit little-endian PCM chunks.
pub trait MicInput {
    fn start(&mut self) -> Result<(), String>;
    /// Stop capturing and return any remaining buffered PCM16 tail.
    fn stop(&mut self) -> Vec<u8>;
    /// Drain ready PCM16 chunks (20-40 ms each) without blocking.
    fn drain(&mut self) -> Vec<Vec<u8>>;
}

/// Spoken output: live PCM16 24 kHz mono playback (`0x03`) and offline TTS (`say`).
pub trait VoiceOut {
    /// Queue a 24 kHz mono PCM16 little-endian audio chunk for playback.
    fn play_pcm(&mut self, pcm: &[u8]);
    /// Drop any queued playback audio immediately (barge-in / Esc).
    fn flush(&mut self);
    /// Speak a text line using the local TTS engine.
    fn speak(&mut self, text: &str);
    /// Silence both TTS and queued PCM playback immediately.
    fn stop_speaking(&mut self);
    /// True while TTS synthesis or PCM playback is still active.
    fn is_speaking(&self) -> bool {
        false
    }
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
}
