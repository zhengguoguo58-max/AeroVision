//! Pure audio conversion, resampling, WAV parsing and chunking for Windows
//! WASAPI capture/playback and WinRT SpeechSynthesizer output.
//!
//! Wire format (matching `MediaKind::AudioIn` / `VoiceOut` and macOS `Audio.swift`):
//! 24 kHz, mono, signed 16-bit little-endian PCM, emitted in 40 ms chunks (960 samples).

pub const TARGET_SAMPLE_RATE: u32 = 24_000;
pub const DEFAULT_CHUNK_MS: usize = 40;

/// Linearly resamples mono f32 samples from `in_rate` to `out_rate`.
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    /// Fractional input index carried across calls.
    pos: f64,
    prev: f32,
    has_prev: bool,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            pos: 0.0,
            prev: 0.0,
            has_prev: false,
        }
    }

    /// Push mono normalized `[-1.0, 1.0]` samples and return resampled mono `f32`.
    pub fn push(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.in_rate == self.out_rate {
            self.prev = *input.last().unwrap();
            self.has_prev = true;
            return input.to_vec();
        }
        let step = self.in_rate as f64 / self.out_rate as f64;
        let est = ((input.len() as f64) / step).ceil() as usize + 2;
        let mut out = Vec::with_capacity(est);
        let len = input.len() as f64;

        while self.pos < len {
            let idx = self.pos.floor() as isize;
            let frac = (self.pos - idx as f64) as f32;
            let s0 = if idx < 0 {
                if self.has_prev { self.prev } else { input[0] }
            } else {
                input[idx as usize]
            };
            let next = idx + 1;
            let s1 = if next < 0 {
                s0
            } else if (next as usize) < input.len() {
                input[next as usize]
            } else {
                // Wait for the next buffer so interpolation stays smooth.
                break;
            };
            out.push(s0 + (s1 - s0) * frac);
            self.pos += step;
        }
        self.pos -= len;
        self.prev = *input.last().unwrap();
        self.has_prev = true;
        out
    }

    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.prev = 0.0;
        self.has_prev = false;
    }
}

/// Downmix interleaved `f32` frames (`channels >= 1`) to mono `f32`.
pub fn downmix_f32(interleaved: &[f32], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    if ch == 1 {
        return interleaved.to_vec();
    }
    let frames = interleaved.len() / ch;
    let inv = 1.0 / ch as f32;
    let mut out = Vec::with_capacity(frames);
    for frame in interleaved.chunks_exact(ch) {
        let sum: f32 = frame.iter().copied().sum();
        out.push(sum * inv);
    }
    out
}

/// Downmix interleaved little-endian `i16` bytes (`channels >= 1`) to mono `f32`.
pub fn downmix_pcm16_le(bytes: &[u8], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    let stride = ch * 2;
    let inv = 1.0 / (ch as f32 * 32768.0);
    let mut out = Vec::with_capacity(bytes.len() / stride);
    for frame in bytes.chunks_exact(stride) {
        let mut sum = 0.0f32;
        for s in frame.chunks_exact(2) {
            sum += i16::from_le_bytes([s[0], s[1]]) as f32;
        }
        out.push(sum * inv);
    }
    out
}

/// Convert mono `f32` in `[-1.0, 1.0]` to clamped `i16`.
pub fn f32_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&v| {
            let clamped = v.clamp(-1.0, 1.0);
            (clamped * 32767.0).round() as i16
        })
        .collect()
}

/// Encode `i16` samples to little-endian PCM16 bytes.
pub fn encode_pcm16_le(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Decode little-endian PCM16 bytes to mono `f32` in `[-1.0, 1.0]`.
pub fn decode_pcm16_le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
        .collect()
}

/// Expand mono `f32` samples to interleaved `channels` (e.g. stereo) for WASAPI render.
pub fn upmix_f32(mono: &[f32], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    if ch == 1 {
        return mono.to_vec();
    }
    let mut out = Vec::with_capacity(mono.len() * ch);
    for &s in mono {
        for _ in 0..ch {
            out.push(s);
        }
    }
    out
}

/// Accumulates 24 kHz mono `i16` samples and emits fixed-size little-endian PCM16 chunks.
pub struct PcmChunker {
    samples_per_chunk: usize,
    pending: Vec<i16>,
}

impl PcmChunker {
    pub fn new(chunk_ms: usize, sample_rate: u32) -> Self {
        let ms = chunk_ms.clamp(20, 40);
        Self {
            samples_per_chunk: (sample_rate as usize * ms) / 1000,
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, samples: &[i16]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(samples);
        let mut chunks = Vec::new();
        while self.pending.len() >= self.samples_per_chunk {
            let chunk: Vec<i16> = self.pending.drain(..self.samples_per_chunk).collect();
            chunks.push(encode_pcm16_le(&chunk));
        }
        chunks
    }

    pub fn flush(&mut self) -> Vec<u8> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let tail = encode_pcm16_le(&self.pending);
        self.pending.clear();
        tail
    }
}

/// Normalized audio level in `0.0..=1.0` (dBFS -50..0 mapped linearly).
pub fn audio_level(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|&s| {
            let f = s as f64 / 32768.0;
            f * f
        })
        .sum();
    let rms = (sum / samples.len() as f64).sqrt();
    if rms <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// Parsed RIFF/WAVE PCM stream (produced by WinRT `SpeechSynthesizer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavPcm<'a> {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data: &'a [u8],
}

/// Parse a standard uncompressed PCM (format tag 1) RIFF/WAVE buffer.
pub fn parse_wav(bytes: &[u8]) -> Result<WavPcm<'_>, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE stream".into());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(bytes.len());
        if id == b"fmt " && end - pos >= 16 {
            let tag = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
            let rate = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
            let bits = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
            fmt = Some((tag, channels, rate, bits));
        } else if id == b"data" {
            data = Some(&bytes[pos..end]);
            break;
        }
        pos = end + (size & 1);
    }

    let (tag, channels, sample_rate, bits_per_sample) = fmt.ok_or("WAV missing fmt chunk")?;
    if tag != 1 || bits_per_sample != 16 {
        return Err(format!("unsupported WAV format tag={tag} bits={bits_per_sample}"));
    }
    let data = data.ok_or("WAV missing data chunk")?;
    Ok(WavPcm {
        sample_rate,
        channels,
        bits_per_sample,
        data,
    })
}

/// Convert a WinRT TTS WAV buffer to 24 kHz mono PCM16 little-endian bytes.
pub fn wav_to_pcm24k(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let wav = parse_wav(bytes)?;
    let mono = downmix_pcm16_le(wav.data, wav.channels as usize);
    let mut rs = Resampler::new(wav.sample_rate, TARGET_SAMPLE_RATE);
    let resampled = rs.push(&mono);
    Ok(encode_pcm16_le(&f32_to_i16(&resampled)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_48k_to_24k_halves_sample_count() {
        let mut rs = Resampler::new(48_000, 24_000);
        let input: Vec<f32> = (0..480).map(|i| (i as f32 / 480.0).sin()).collect();
        let out = rs.push(&input);
        assert!((238..=241).contains(&out.len()), "got {} samples", out.len());
    }

    #[test]
    fn chunker_emits_40ms_chunks_at_24k() {
        let mut c = PcmChunker::new(40, TARGET_SAMPLE_RATE);
        let samples = vec![1000i16; 2000]; // 960 * 2 + 80
        let chunks = c.push(&samples);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 960 * 2);
        assert_eq!(chunks[1].len(), 960 * 2);
        let tail = c.flush();
        assert_eq!(tail.len(), 80 * 2);
        assert!(c.flush().is_empty());
    }

    #[test]
    fn downmix_stereo_and_upmix_roundtrip() {
        let stereo = vec![0.5f32, -0.5, 1.0, 0.0];
        assert_eq!(downmix_f32(&stereo, 2), vec![0.0, 0.5]);
        assert_eq!(upmix_f32(&[0.25, -0.25], 2), vec![0.25, 0.25, -0.25, -0.25]);
    }

    #[test]
    fn parses_pcm16_wav_and_converts_to_24k() {
        // Minimal 16 kHz mono 16-bit WAV with 160 samples (10 ms)
        let pcm = vec![0u8; 320];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);

        let parsed = parse_wav(&wav).unwrap();
        assert_eq!((parsed.sample_rate, parsed.channels, parsed.data.len()), (16_000, 1, 320));
        let out24k = wav_to_pcm24k(&wav).unwrap();
        // 10 ms at 24 kHz = ~240 samples = ~480 bytes
        assert!((470..=482).contains(&out24k.len()), "got {} bytes", out24k.len());
    }

    #[test]
    fn audio_level_silence_is_zero_and_loud_is_high() {
        assert_eq!(audio_level(&[0; 100]), 0.0);
        assert!(audio_level(&[16384; 100]) > 0.8);
    }
}
