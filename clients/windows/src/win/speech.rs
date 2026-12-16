//! Windows TTS paired with [`WasapiPlayer`] so both Live voice (`0x03`) and spoken
//! replies share one output pipeline and silence instantaneously on Esc / Push-to-Talk.
//!
//! Optimized for minimum time-to-first-audio:
//! - Persistent `edge_tts` worker (zero Python cold start, UTF-8 raw buffer I/O).
//! - Sentence-level chunking: the first short sentence synthesizes and begins playing
//!   immediately while subsequent sentences are synthesized right behind it.
//! - Built-in Windows Media Foundation (`IMFSourceReader`) MP3 -> 24 kHz PCM16 decode.
//! - Automatic fallback to offline WinRT `SpeechSynthesizer` when offline or when
//!   `FREEFALL_TTS_VOICE=offline`.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use freefall_client_core::backend::VoiceOut;
use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::DataReader;
use windows::Win32::Media::MediaFoundation::{
    MF_E_END_OF_STREAM, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_VERSION, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::HSTRING;

use super::audio::WasapiPlayer;
use crate::audio::wav_to_pcm24k;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DEFAULT_NEURAL_VOICE: &str = "zh-CN-XiaoxiaoNeural";
const DEFAULT_NEURAL_RATE: &str = "+15%";

/// Persistent tiny Python worker so `edge_tts` has zero per-utterance cold start.
/// Reads raw UTF-8 bytes from `sys.stdin.buffer` so it never hits Windows GBK decoding errors.
const EDGE_TTS_WORKER_PY: &str = r#"
import asyncio, json, sys, edge_tts
async def main():
    for raw in sys.stdin.buffer:
        line = raw.decode("utf-8", errors="replace").strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            comm = edge_tts.Communicate(req["text"], req["voice"], rate=req.get("rate", "+15%"))
            await comm.save(req["out"])
            print("OK", flush=True)
        except Exception as e:
            print(f"ERR:{e}", flush=True)
asyncio.run(main())
"#;

enum TtsMsg {
    Speak { text: String, epoch: u64 },
    Quit,
}

/// Combined spoken output: Live 24 kHz PCM16 playback + pipelined Neural/WinRT TTS.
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
            .name("freefall-tts".into())
            .spawn(move || {
                tts_thread(tts_rx, player_bg, epoch_bg, pending_bg);
            })
            .map_err(|e| format!("tts thread: {e}"))?;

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
        let chunks = split_sentences(trimmed);
        for part in chunks {
            self.pending_tts.fetch_add(1, Ordering::SeqCst);
            if self
                .tts_tx
                .send(TtsMsg::Speak {
                    text: part,
                    epoch: e,
                })
                .is_err()
            {
                self.pending_tts.fetch_sub(1, Ordering::SeqCst);
                break;
            }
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

/// Split a reply into natural sentence clauses so the first clause starts speaking
/// immediately while later clauses synthesize in the background.
fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut char_count = 0usize;
    let chars: Vec<char> = text.chars().collect();

    for (i, &ch) in chars.iter().enumerate() {
        cur.push(ch);
        char_count += 1;
        let is_hard_break = matches!(ch, '。' | '！' | '？' | '；' | '\n');
        let is_en_break = matches!(ch, '.' | '!' | '?')
            && chars.get(i + 1).is_none_or(|next| next.is_whitespace());
        let is_soft_first_break = out.is_empty() && matches!(ch, '，' | ',') && char_count >= 12;

        if (is_hard_break || is_en_break || is_soft_first_break) && char_count >= 4 {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            cur.clear();
            char_count = 0;
        }
    }
    let rest = cur.trim();
    if !rest.is_empty() {
        if rest.chars().count() <= 3 && !out.is_empty() {
            if let Some(last) = out.last_mut() {
                last.push_str(rest);
            }
        } else {
            out.push(rest.to_string());
        }
    }
    if out.is_empty() && !text.trim().is_empty() {
        out.push(text.trim().to_string());
    }
    out
}

struct EdgeWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    seq: u64,
}

impl EdgeWorker {
    fn spawn() -> Result<Self, String> {
        let mut child = Command::new("python")
            .args(["-X", "utf8", "-u", "-c", EDGE_TTS_WORKER_PY])
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("spawn edge_tts worker: {e}"))?;
        let stdin = child.stdin.take().ok_or("edge_tts stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("edge_tts stdout")?);
        Ok(Self {
            child,
            stdin,
            stdout,
            seq: 0,
        })
    }

    fn synthesize_mp3(&mut self, text: &str, voice: &str, rate: &str) -> Result<PathBuf, String> {
        self.seq += 1;
        let out = std::env::temp_dir().join(format!("freefall-tts-{}-{}.mp3", std::process::id(), self.seq));
        let req = format!(
            "{{\"text\":{},\"voice\":{},\"rate\":{},\"out\":{}}}\n",
            json_escape(text),
            json_escape(voice),
            json_escape(rate),
            json_escape(&out.to_string_lossy()),
        );
        self.stdin
            .write_all(req.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("edge_tts write: {e}"))?;

        let mut resp = String::new();
        let n = self
            .stdout
            .read_line(&mut resp)
            .map_err(|e| format!("edge_tts read: {e}"))?;
        if n == 0 {
            return Err("edge_tts worker exited".into());
        }
        if resp.trim() == "OK" && out.exists() {
            Ok(out)
        } else {
            let _ = std::fs::remove_file(&out);
            Err(format!("edge_tts failed: {}", resp.trim()))
        }
    }
}

impl Drop for EdgeWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn configured_voice() -> String {
    std::env::var("FREEFALL_TTS_VOICE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_NEURAL_VOICE.to_string())
}

fn configured_rate() -> String {
    std::env::var("FREEFALL_TTS_RATE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_NEURAL_RATE.to_string())
}

fn tts_thread(
    rx: Receiver<TtsMsg>,
    player: Arc<WasapiPlayer>,
    epoch: Arc<AtomicU64>,
    pending_tts: Arc<AtomicUsize>,
) {
    // SAFETY: Initialize WinRT apartment + Media Foundation on this dedicated worker thread.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let mf_ready = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() };
    let offline_synth = SpeechSynthesizer::new().ok();

    let voice = configured_voice();
    let rate = configured_rate();
    let use_neural = mf_ready && !voice.eq_ignore_ascii_case("offline");
    let mut edge_worker = if use_neural { EdgeWorker::spawn().ok() } else { None };

    while let Ok(msg) = rx.recv() {
        match msg {
            TtsMsg::Quit => break,
            TtsMsg::Speak { text, epoch: msg_epoch } => {
                if epoch.load(Ordering::SeqCst) == msg_epoch {
                    let mut pcm24k: Option<Vec<u8>> = None;

                    // 1. Try Microsoft Edge Neural TTS (natural human voice) first.
                    if use_neural {
                        if edge_worker.is_none() {
                            edge_worker = EdgeWorker::spawn().ok();
                        }
                        if let Some(worker) = edge_worker.as_mut() {
                            match worker.synthesize_mp3(&text, &voice, &rate) {
                                Ok(mp3_path) => {
                                    if epoch.load(Ordering::SeqCst) == msg_epoch
                                        && let Ok(pcm) = decode_audio_file_to_pcm24k(&mp3_path)
                                    {
                                        pcm24k = Some(pcm);
                                    }
                                    let _ = std::fs::remove_file(&mp3_path);
                                }
                                Err(_) => {
                                    edge_worker = None;
                                }
                            }
                        }
                    }

                    // 2. Automatic fallback to WinRT offline SpeechSynthesizer.
                    if pcm24k.is_none()
                        && epoch.load(Ordering::SeqCst) == msg_epoch
                        && let Some(synth) = offline_synth.as_ref()
                        && let Ok(wav) = synthesize_wav(synth, &text)
                        && epoch.load(Ordering::SeqCst) == msg_epoch
                        && let Ok(pcm) = wav_to_pcm24k(&wav)
                    {
                        pcm24k = Some(pcm);
                    }

                    if let Some(pcm) = pcm24k {
                        // Stream in ~80 ms pieces so barge-in cuts cleanly between chunks.
                        for chunk in pcm.chunks(24_000 * 2 * 80 / 1000) {
                            if epoch.load(Ordering::SeqCst) != msg_epoch {
                                break;
                            }
                            player.play_pcm(chunk);
                        }
                    }
                }
                let _ = pending_tts.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
            }
        }
    }

    drop(edge_worker);
    if mf_ready {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Decode any Media Foundation-supported audio file (MP3, WAV, M4A) to 24 kHz 16-bit mono PCM.
fn decode_audio_file_to_pcm24k(path: &PathBuf) -> Result<Vec<u8>, String> {
    unsafe {
        let url = HSTRING::from(path.as_os_str());
        let reader = MFCreateSourceReaderFromURL(&url, None)
            .map_err(|e| format!("MFCreateSourceReaderFromURL: {e}"))?;

        let out_type = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("SetGUID major: {e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("SetGUID subtype: {e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)
            .map_err(|e| format!("SetUINT32 ch: {e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 24_000)
            .map_err(|e| format!("SetUINT32 sr: {e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("SetUINT32 bits: {e}"))?;

        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &out_type)
            .map_err(|e| format!("SetCurrentMediaType: {e}"))?;

        let mut pcm = Vec::with_capacity(48_000);
        loop {
            let mut flags: u32 = 0;
            let mut sample = None;
            let hr = reader.ReadSample(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            );
            if let Err(e) = hr {
                if e.code() == MF_E_END_OF_STREAM {
                    break;
                }
                return Err(format!("ReadSample: {e}"));
            }
            if let Some(s) = sample {
                let buf = s
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut len: u32 = 0;
                buf.Lock(&mut ptr, None, Some(&mut len))
                    .map_err(|e| format!("Buffer::Lock: {e}"))?;
                if !ptr.is_null() && len > 0 {
                    pcm.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
                }
                let _ = buf.Unlock();
            }
            // MF_SOURCE_READERF_ENDOFSTREAM = 0x2
            if (flags & 0x2) != 0 {
                break;
            }
        }
        Ok(pcm)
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
