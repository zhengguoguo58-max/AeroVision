//! Offline Windows TTS via WinRT `Windows.Media.SpeechSynthesis.SpeechSynthesizer`
//! paired with [`WasapiPlayer`] so both Live voice (`0x03`) and local spoken replies
//! share one output pipeline and silence instantaneously on Esc / Push-to-Talk.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use freefall_client_core::backend::VoiceOut;
use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::HSTRING;

use super::audio::WasapiPlayer;
use crate::audio::wav_to_pcm24k;

enum TtsMsg {
    Speak { text: String, epoch: u64 },
    Quit,
}

/// Combined spoken output: Live 24 kHz PCM16 playback + WinRT offline TTS.
pub struct WinVoiceOut {
    player: Arc<WasapiPlayer>,
    tts_tx: Sender<TtsMsg>,
    epoch: Arc<AtomicU64>,
    pending_tts: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl WinVoiceOut {
    pub fn start() -> Result<Self, String> {
        let player = Arc::new(WasapiPlayer::start()?);
        let player_bg = player.clone();
        let epoch = Arc::new(AtomicU64::new(0));
        let epoch_bg = epoch.clone();
        let pending_tts = Arc::new(AtomicUsize::new(0));
        let pending_bg = pending_tts.clone();
        let (tts_tx, tts_rx) = mpsc::channel::<TtsMsg>();

        let thread = std::thread::Builder::new()
            .name("freefall-winrt-tts".into())
            .spawn(move || {
                tts_thread(tts_rx, player_bg, epoch_bg, pending_bg);
            })
            .map_err(|e| format!("winrt tts thread: {e}"))?;

        Ok(Self {
            player,
            tts_tx,
            epoch,
            pending_tts,
            thread: Some(thread),
        })
    }
}

impl VoiceOut for WinVoiceOut {
    fn play_pcm(&mut self, pcm: &[u8]) {
        self.player.play_pcm(pcm);
    }

    fn flush(&mut self) {
        self.player.flush();
    }

    fn speak(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let e = self.epoch.load(Ordering::SeqCst);
        self.pending_tts.fetch_add(1, Ordering::SeqCst);
        if self
            .tts_tx
            .send(TtsMsg::Speak {
                text: trimmed.to_string(),
                epoch: e,
            })
            .is_err()
        {
            self.pending_tts.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn stop_speaking(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.pending_tts.store(0, Ordering::SeqCst);
        self.player.flush();
    }

    fn is_speaking(&self) -> bool {
        self.pending_tts.load(Ordering::SeqCst) > 0 || self.player.is_playing()
    }
}

impl Drop for WinVoiceOut {
    fn drop(&mut self) {
        self.stop_speaking();
        let _ = self.tts_tx.send(TtsMsg::Quit);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn tts_thread(
    rx: Receiver<TtsMsg>,
    player: Arc<WasapiPlayer>,
    epoch: Arc<AtomicU64>,
    pending_tts: Arc<AtomicUsize>,
) {
    // SAFETY: Initialize WinRT apartment on this dedicated worker thread.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let synth = match SpeechSynthesizer::new() {
        Ok(s) => s,
        Err(_) => {
            pending_tts.store(0, Ordering::SeqCst);
            return;
        }
    };

    while let Ok(msg) = rx.recv() {
        match msg {
            TtsMsg::Quit => break,
            TtsMsg::Speak { text, epoch: msg_epoch } => {
                if epoch.load(Ordering::SeqCst) == msg_epoch
                    && let Ok(wav) = synthesize_wav(&synth, &text)
                    && epoch.load(Ordering::SeqCst) == msg_epoch
                    && let Ok(pcm24k) = wav_to_pcm24k(&wav)
                {
                    // Stream in ~80 ms pieces so barge-in cuts cleanly between chunks.
                    for chunk in pcm24k.chunks(24_000 * 2 * 80 / 1000) {
                        if epoch.load(Ordering::SeqCst) != msg_epoch {
                            break;
                        }
                        player.play_pcm(chunk);
                    }
                }
                let _ = pending_tts.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
            }
        }
    }
}

fn synthesize_wav(synth: &SpeechSynthesizer, text: &str) -> Result<Vec<u8>, String> {
    let stream = synth
        .SynthesizeTextToStreamAsync(&HSTRING::from(text))
        .map_err(|e| format!("SynthesizeTextToStreamAsync: {e}"))?
        .join()
        .map_err(|e| format!("TTS synthesis failed: {e}"))?;
    let size = stream.Size().map_err(|e| format!("stream Size: {e}"))? as u32;
    if size == 0 {
        return Ok(Vec::new());
    }
    let reader = DataReader::CreateDataReader(&stream).map_err(|e| format!("DataReader: {e}"))?;
    let loaded = reader
        .LoadAsync(size)
        .map_err(|e| format!("LoadAsync: {e}"))?
        .join()
        .map_err(|e| format!("LoadAsync join: {e}"))?;
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf).map_err(|e| format!("ReadBytes: {e}"))?;
    Ok(buf)
}
