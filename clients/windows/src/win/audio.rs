//! WASAPI microphone capture (`WasapiMic`) and live PCM16 playback (`WasapiPlayer`).
//!
//! Capture opens the default console input device in shared mode, downmixes and
//! resamples to 24 kHz mono PCM16 little-endian 40 ms chunks (`crate::audio`).
//! Playback opens the default console output device in shared mode, resamples
//! incoming 24 kHz mono PCM16 chunks to the device mix format, and supports
//! immediate `flush()` for barge-in / Esc interruption.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::backend::MicInput;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, EDataFlow, IAudioCaptureClient, IAudioClient,
    IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eCapture, eConsole, eRender,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::core::GUID;

const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `PKEY_Device_FriendlyName` (`{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

fn default_endpoint_name(flow: EDataFlow) -> Result<String, String> {
    // SAFETY: plain read-only COM property query on the default WASAPI endpoint.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
        let store = device
            .OpenPropertyStore(STGM_READ)
            .map_err(|e| format!("OpenPropertyStore: {e}"))?;
        let val = store
            .GetValue(&PKEY_DEVICE_FRIENDLY_NAME)
            .map_err(|e| format!("GetValue(FriendlyName): {e}"))?;
        Ok(val.to_string())
    }
}

/// Friendly name of the current Windows default microphone (eCapture / eConsole).
pub fn default_mic_name() -> Result<String, String> {
    default_endpoint_name(eCapture)
}

/// Friendly name of the current Windows default speaker (eRender / eConsole).
pub fn default_speaker_name() -> Result<String, String> {
    default_endpoint_name(eRender)
}

use crate::audio::{
    DEFAULT_CHUNK_MS, PcmChunker, Resampler, TARGET_SAMPLE_RATE, decode_pcm16_le, downmix_f32, downmix_pcm16_le,
    f32_to_i16, upmix_f32,
};

#[derive(Clone, Copy)]
enum SampleKind {
    Float32,
    Pcm16,
}

/// Inspect a WASAPI `WAVEFORMATEX` returned by `GetMixFormat`.
unsafe fn inspect_format(fmt: *const WAVEFORMATEX) -> Result<(u32, usize, SampleKind), String> {
    // SAFETY: caller passes a valid WAVEFORMATEX pointer from GetMixFormat.
    let wf = unsafe { &*fmt };
    let rate = wf.nSamplesPerSec;
    let channels = wf.nChannels as usize;
    let tag = wf.wFormatTag as u32;
    let bits = wf.wBitsPerSample;
    let kind = if tag == WAVE_FORMAT_IEEE_FLOAT {
        SampleKind::Float32
    } else if tag == WAVE_FORMAT_PCM && bits == 16 {
        SampleKind::Pcm16
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        // SAFETY: WAVE_FORMAT_EXTENSIBLE extends WAVEFORMATEX.
        let ext = unsafe { &*(fmt as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleKind::Float32
        } else if bits == 16 {
            SampleKind::Pcm16
        } else {
            return Err(format!("unsupported WASAPI extensible format ({bits} bits)"));
        }
    } else {
        return Err(format!("unsupported WASAPI format tag={tag} bits={bits}"));
    };
    Ok((rate, channels, kind))
}

struct MicWorker {
    stop: Arc<AtomicBool>,
    rx: Receiver<Vec<u8>>,
    tail: Arc<Mutex<Vec<u8>>>,
    thread: Option<JoinHandle<()>>,
}

/// Shared-mode WASAPI microphone streamer producing 24 kHz mono PCM16 chunks.
#[derive(Default)]
pub struct WasapiMic {
    worker: Option<MicWorker>,
}

impl WasapiMic {
    pub fn new() -> Self {
        Self { worker: None }
    }
}

impl MicInput for WasapiMic {
    fn start(&mut self) -> Result<(), String> {
        if self.worker.is_some() {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let tail = Arc::new(Mutex::new(Vec::new()));
        let tail_out = tail.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let thread = std::thread::Builder::new()
            .name("freefall-wasapi-mic".into())
            .spawn(move || {
                capture_thread(stop_flag, tx, tail_out, ready_tx);
            })
            .map_err(|e| format!("wasapi mic thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.worker = Some(MicWorker {
                    stop,
                    rx,
                    tail,
                    thread: Some(thread),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                Err("wasapi mic: timed out opening input device".into())
            }
        }
    }

    fn drain(&mut self) -> Vec<Vec<u8>> {
        match self.worker.as_ref() {
            Some(w) => w.rx.try_iter().collect(),
            None => Vec::new(),
        }
    }

    fn stop(&mut self) -> Vec<u8> {
        let Some(mut w) = self.worker.take() else {
            return Vec::new();
        };
        w.stop.store(true, Ordering::SeqCst);
        if let Some(h) = w.thread.take() {
            let _ = h.join();
        }
        let mut out = Vec::new();
        for chunk in w.rx.try_iter() {
            out.extend_from_slice(&chunk);
        }
        if let Ok(mut g) = w.tail.lock() {
            out.extend_from_slice(&g);
            g.clear();
        }
        out
    }
}

impl Drop for WasapiMic {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn capture_thread(
    stop: Arc<AtomicBool>,
    tx: Sender<Vec<u8>>,
    tail: Arc<Mutex<Vec<u8>>>,
    ready: Sender<Result<(), String>>,
) {
    // SAFETY: COM + WASAPI lifecycle stays completely on this dedicated MTA thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let setup = (|| -> Result<(IAudioClient, IAudioCaptureClient, u32, usize, SampleKind), String> {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .map_err(|e| format!("no default microphone: {e}"))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("IAudioClient: {e}"))?;
            let fmt_ptr = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
            let parsed = inspect_format(fmt_ptr);
            let hns_duration = 1_000_000i64; // 100 ms buffer
            let init_res = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, hns_duration, 0, fmt_ptr, None);
            CoTaskMemFree(Some(fmt_ptr as *const _));
            let (rate, channels, kind) = parsed?;
            init_res.map_err(|e| format!("IAudioClient::Initialize: {e}"))?;
            let cap: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| format!("IAudioCaptureClient: {e}"))?;
            client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;
            Ok((client, cap, rate, channels, kind))
        })();

        let (client, cap, rate, channels, kind) = match setup {
            Ok(v) => {
                let _ = ready.send(Ok(()));
                v
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };

        let mut resampler = Resampler::new(rate, TARGET_SAMPLE_RATE);
        let mut chunker = PcmChunker::new(DEFAULT_CHUNK_MS, TARGET_SAMPLE_RATE);

        while !stop.load(Ordering::Relaxed) {
            let mut packet_len = match cap.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if packet_len == 0 {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            while packet_len > 0 && !stop.load(Ordering::Relaxed) {
                let mut data_ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if cap
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                let n = frames as usize;
                let mono = if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    vec![0.0f32; n]
                } else {
                    match kind {
                        SampleKind::Float32 => {
                            let slice = std::slice::from_raw_parts(data_ptr as *const f32, n * channels);
                            downmix_f32(slice, channels)
                        }
                        SampleKind::Pcm16 => {
                            let slice = std::slice::from_raw_parts(data_ptr, n * channels * 2);
                            downmix_pcm16_le(slice, channels)
                        }
                    }
                };
                let _ = cap.ReleaseBuffer(frames);
                let resampled = resampler.push(&mono);
                let pcm16 = f32_to_i16(&resampled);
                for chunk in chunker.push(&pcm16) {
                    if tx.send(chunk).is_err() {
                        break;
                    }
                }
                packet_len = cap.GetNextPacketSize().unwrap_or(0);
            }
        }
        let _ = client.Stop();
        let rest = chunker.flush();
        if !rest.is_empty()
            && let Ok(mut g) = tail.lock()
        {
            *g = rest;
        }
    }
}

/// Shared-mode WASAPI player for 24 kHz mono PCM16 audio chunks with instant `flush()`.
pub struct WasapiPlayer {
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    flush_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiPlayer {
    pub fn start() -> Result<Self, String> {
        let queue = Arc::new(Mutex::new(VecDeque::<Vec<u8>>::new()));
        let flush_flag = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let playing = Arc::new(AtomicBool::new(false));

        let q = queue.clone();
        let f = flush_flag.clone();
        let s = stop_flag.clone();
        let p = playing.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let thread = std::thread::Builder::new()
            .name("freefall-wasapi-player".into())
            .spawn(move || {
                render_thread(q, f, s, p, ready_tx);
            })
            .map_err(|e| format!("wasapi player thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                queue,
                flush_flag,
                stop_flag,
                playing,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = thread.join();
                Err("wasapi player: timed out opening output device".into())
            }
        }
    }

    /// Queue 24 kHz mono PCM16 little-endian audio bytes.
    pub fn play_pcm(&self, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        self.playing.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.queue.lock() {
            g.push_back(pcm.to_vec());
        }
    }

    /// True while audio is queued or still draining through the WASAPI render buffer.
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }

    /// Drop all queued audio and reset the output buffer immediately (barge-in).
    pub fn flush(&self) {
        if let Ok(mut g) = self.queue.lock() {
            g.clear();
        }
        self.playing.store(false, Ordering::SeqCst);
        self.flush_flag.store(true, Ordering::SeqCst);
    }
}

impl Drop for WasapiPlayer {
    fn drop(&mut self) {
        self.flush();
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn render_thread(
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    flush_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
    ready: Sender<Result<(), String>>,
) {
    // SAFETY: COM + WASAPI lifecycle stays completely on this dedicated MTA thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let setup = (|| -> Result<(IAudioClient, IAudioRenderClient, u32, usize, SampleKind, u32), String> {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("no default speaker: {e}"))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("IAudioClient: {e}"))?;
            let fmt_ptr = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
            let parsed = inspect_format(fmt_ptr);
            let hns_duration = 3_000_000i64; // 300 ms shared-mode buffer to absorb network/UI jitter
            let init_res = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, hns_duration, 0, fmt_ptr, None);
            CoTaskMemFree(Some(fmt_ptr as *const _));
            let (rate, channels, kind) = parsed?;
            init_res.map_err(|e| format!("IAudioClient::Initialize: {e}"))?;
            let buf_frames = client.GetBufferSize().map_err(|e| format!("GetBufferSize: {e}"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("IAudioRenderClient: {e}"))?;
            client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;
            Ok((client, render, rate, channels, kind, buf_frames))
        })();

        let (client, render, rate, channels, kind, buf_frames) = match setup {
            Ok(v) => {
                let _ = ready.send(Ok(()));
                v
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };

        let mut resampler = Resampler::new(TARGET_SAMPLE_RATE, rate);
        let mut pending: VecDeque<f32> = VecDeque::new(); // mono samples at device rate
        let prebuffer_samples = ((rate as usize) * 80) / 1000; // 80 ms jitter pre-buffer on speech onset
        let prebuffer_max_wait = Duration::from_millis(120);
        let tail_hold = Duration::from_millis(350); // prevent brief underruns from leaking speaker echo to mic
        let mut primed = false;
        let mut buffering_since: Option<Instant> = None;
        let mut drained_at: Option<Instant> = None;

        while !stop_flag.load(Ordering::Relaxed) {
            if flush_flag.swap(false, Ordering::SeqCst) {
                pending.clear();
                resampler.reset();
                primed = false;
                buffering_since = None;
                drained_at = None;
                playing.store(false, Ordering::SeqCst);
                let _ = client.Stop();
                let _ = client.Reset();
                let _ = client.Start();
            }

            // Pull queued 24 kHz PCM16 chunks and resample to device rate.
            while pending.len() < (buf_frames as usize * 4) {
                let next = queue.lock().ok().and_then(|mut g| g.pop_front());
                match next {
                    Some(pcm) => {
                        let mono24 = decode_pcm16_le(&pcm);
                        let at_dev = resampler.push(&mono24);
                        pending.extend(at_dev);
                        drained_at = None;
                    }
                    None => break,
                }
            }

            if pending.is_empty() {
                let pad = client.GetCurrentPadding().unwrap_or(0);
                let q_empty = queue.lock().map(|g| g.is_empty()).unwrap_or(true);
                if pad == 0 && q_empty {
                    let since = *drained_at.get_or_insert_with(Instant::now);
                    if since.elapsed() >= tail_hold {
                        primed = false;
                        buffering_since = None;
                        playing.store(false, Ordering::SeqCst);
                    }
                } else {
                    drained_at = None;
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            playing.store(true, Ordering::SeqCst);
            drained_at = None;

            if !primed {
                let started = *buffering_since.get_or_insert_with(Instant::now);
                if pending.len() < prebuffer_samples && started.elapsed() < prebuffer_max_wait {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                primed = true;
                buffering_since = None;
            }

            let padding = match client.GetCurrentPadding() {
                Ok(p) => p,
                Err(_) => break,
            };
            let avail = buf_frames.saturating_sub(padding) as usize;
            let to_write = avail.min(pending.len());
            if to_write == 0 {
                std::thread::sleep(Duration::from_millis(3));
                continue;
            }

            if let Ok(ptr) = render.GetBuffer(to_write as u32) {
                let mono: Vec<f32> = pending.drain(..to_write).collect();
                match kind {
                    SampleKind::Float32 => {
                        let interleaved = upmix_f32(&mono, channels);
                        let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, to_write * channels);
                        dst.copy_from_slice(&interleaved);
                    }
                    SampleKind::Pcm16 => {
                        let interleaved = upmix_f32(&mono, channels);
                        let pcm16 = f32_to_i16(&interleaved);
                        let dst = std::slice::from_raw_parts_mut(ptr as *mut i16, to_write * channels);
                        dst.copy_from_slice(&pcm16);
                    }
                }
                let _ = render.ReleaseBuffer(to_write as u32, 0);
            }
        }
        let _ = client.Stop();
    }
}
