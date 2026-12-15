//! Validation, magic-byte detection, WAV normalization, PCM/OGG helpers, path parsing,
//! and base64 encoding for native audio input (`input_audio`, e.g. Fish Audio
//! Realtime1-Mini Thinker) and streaming TTS output (`fishaudio/s2-pro`).

use crate::message::AudioPart;
use crate::proto::AudioInput;
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Maximum raw audio payload accepted (25 MiB).
pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;

/// Maximum number of audio clips attached to a single prompt turn.
pub const MAX_AUDIO_PER_TURN: usize = 2;

/// Default prompt text used when a user sends audio without an accompanying caption.
pub const DEFAULT_AUDIO_PROMPT: &str = "Listen carefully to the audio and respond.";

/// File extensions recognised when detecting a dropped local audio path.
pub const AUDIO_EXTENSIONS: &[&str] = &["wav", "ogg", "oga", "opus", "mp3", "m4a", "flac", "webm"];

/// Hard execution timeout for a single `ffmpeg` transcode.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum `stderr` bytes retained from `ffmpeg` (the rest is drained so the pipe never fills).
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Oversized WAV files above this byte threshold that use higher sample rates, multiple
/// channels, or non-PCM16 encodings are downsampled to 16 kHz mono PCM16 to avoid bloating SQLite.
const WAV_DOWNSAMPLE_THRESHOLD: usize = 512 * 1024;

/// Parsed metadata from a RIFF/WAVE header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavInfo {
    pub audio_format: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub byte_rate: u32,
    pub bits_per_sample: u16,
    pub data_bytes: u32,
}

impl WavInfo {
    /// Duration of the WAV audio payload in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.byte_rate == 0 {
            0.0
        } else {
            f64::from(self.data_bytes) / f64::from(self.byte_rate)
        }
    }
}

/// Parse RIFF/WAVE `fmt ` and `data` chunk metadata from a WAV buffer or header prefix.
pub fn parse_wav_info(bytes: &[u8]) -> Option<WavInfo> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u32, u16)> = None;
    let mut data_bytes: Option<u32> = None;

    while pos.saturating_add(8) <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]);
        let chunk_start = pos + 8;
        if id == b"fmt " {
            if size < 16 || chunk_start.saturating_add(16) > bytes.len() {
                return None;
            }
            let audio_format = u16::from_le_bytes([bytes[chunk_start], bytes[chunk_start + 1]]);
            let channels = u16::from_le_bytes([bytes[chunk_start + 2], bytes[chunk_start + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[chunk_start + 4],
                bytes[chunk_start + 5],
                bytes[chunk_start + 6],
                bytes[chunk_start + 7],
            ]);
            let byte_rate = u32::from_le_bytes([
                bytes[chunk_start + 8],
                bytes[chunk_start + 9],
                bytes[chunk_start + 10],
                bytes[chunk_start + 11],
            ]);
            let bits_per_sample = u16::from_le_bytes([bytes[chunk_start + 14], bytes[chunk_start + 15]]);
            if channels == 0 || sample_rate == 0 || byte_rate == 0 {
                return None;
            }
            fmt = Some((audio_format, channels, sample_rate, byte_rate, bits_per_sample));
        } else if id == b"data" {
            data_bytes = Some(size);
            if fmt.is_some() {
                break;
            }
        }
        let step = (size as usize).saturating_add((size as usize) & 1);
        pos = chunk_start.checked_add(step)?;
    }

    let (audio_format, channels, sample_rate, byte_rate, bits_per_sample) = fmt?;
    let data_bytes = data_bytes?;
    Some(WavInfo { audio_format, channels, sample_rate, byte_rate, bits_per_sample, data_bytes })
}

/// Detect a supported audio container format strictly from leading magic bytes.
/// Never trusts file extensions or caller-declared `Content-Type` headers.
pub fn detect_audio_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("wav");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return Some("ogg");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"fLaC" {
        return Some("flac");
    }
    if bytes.len() >= 3 && &bytes[..3] == b"ID3" {
        return Some("mp3");
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return Some("mp3");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if bytes.len() >= 4 && bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("webm");
    }
    None
}

/// Convert raw audio bytes into WAV bytes suitable for OpenAI `input_audio` (`format: "wav"`).
/// Small valid WAV clips pass through untouched without spawning `ffmpeg`; non-WAV inputs,
/// malformed WAVs, and oversized high-rate/multi-channel WAVs are normalized to 16 kHz mono PCM16.
pub fn normalize_wav_bytes(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        bail!("The audio clip is empty.");
    }
    if bytes.len() > MAX_AUDIO_BYTES {
        bail!(
            "The audio clip is too large ({:.1} MiB; limit is {} MiB).",
            bytes.len() as f64 / (1024.0 * 1024.0),
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }
    let fmt = detect_audio_format(bytes).ok_or_else(|| {
        anyhow!("Unsupported audio format. Send a WAV, OGG/Opus, MP3, M4A, FLAC, or WebM clip.")
    })?;
    if fmt == "wav" {
        match parse_wav_info(bytes) {
            Some(info) => {
                let needs_downsample = bytes.len() > WAV_DOWNSAMPLE_THRESHOLD
                    && (info.sample_rate > 16_000
                        || info.channels > 1
                        || info.bits_per_sample > 16
                        || info.audio_format != 1);
                if !needs_downsample {
                    return Ok(bytes.to_vec());
                }
            }
            None => {
                bail!("Invalid WAV audio header.");
            }
        }
    }
    transcode_with_ffmpeg(bytes, &["-f", "wav", "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .with_context(|| format!("Cannot convert {fmt} audio to WAV; install `ffmpeg` or send a WAV clip."))
}

/// Validate raw audio bytes (size cap and magic bytes), normalize to WAV if needed,
/// and encode as an [`AudioPart`] ready for OpenAI `input_audio`.
pub fn load_audio_bytes(bytes: &[u8]) -> Result<AudioPart> {
    let wav = normalize_wav_bytes(bytes)?;
    if wav.len() > MAX_AUDIO_BYTES {
        bail!(
            "Converted WAV audio exceeds the {} MiB limit.",
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }
    Ok(AudioPart { format: "wav".to_string(), data_base64: encode_base64(&wav) })
}

/// Read and validate an audio clip from a local file path.
pub fn load_audio_file(path: &Path) -> Result<AudioPart> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("Cannot read audio file `{}`.", path.display()))?;
    if !meta.is_file() {
        bail!("`{}` is not a regular file.", path.display());
    }
    if meta.len() > MAX_AUDIO_BYTES as u64 {
        bail!(
            "Audio file `{}` is too large ({:.1} MiB; limit is {} MiB).",
            path.display(),
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open audio file `{}`.", path.display()))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_AUDIO_BYTES));
    file.take(MAX_AUDIO_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Cannot read audio file `{}`.", path.display()))?;
    load_audio_bytes(&bytes).with_context(|| format!("Invalid audio `{}`", path.display()))
}

/// Resolve one wire [`AudioInput`] (either inline base64 or a local file path) into a
/// validated WAV [`AudioPart`].
pub fn resolve_audio_input(input: &AudioInput) -> Result<AudioPart> {
    resolve_audio_input_in(input, None)
}

/// Resolve one wire [`AudioInput`] into a validated WAV [`AudioPart`], resolving relative
/// local file paths against `base_dir` when provided.
pub fn resolve_audio_input_in(input: &AudioInput, base_dir: Option<&Path>) -> Result<AudioPart> {
    if let Some(b64) = input.data_base64.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let payload = strip_data_url_prefix(b64);
        let bytes = decode_base64_bounded(payload, MAX_AUDIO_BYTES)
            .context("The attached audio is not valid base64 or exceeds the 25 MiB limit.")?;
        return load_audio_bytes(&bytes);
    }
    if let Some(raw_path) = input.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mut path = normalize_audio_path(raw_path)
            .ok_or_else(|| anyhow!("Invalid audio path `{raw_path}`."))?;
        if path.is_relative()
            && let Some(dir) = base_dir
        {
            path = dir.join(path);
        }
        return load_audio_file(&path);
    }
    bail!("Audio attachment is missing both `path` and `data_base64`.");
}

/// Resolve up to [`MAX_AUDIO_PER_TURN`] audio inputs.
pub fn resolve_audio_inputs(inputs: &[AudioInput]) -> Result<Vec<AudioPart>> {
    resolve_audio_inputs_in(inputs, None)
}

/// Resolve up to [`MAX_AUDIO_PER_TURN`] audio inputs, resolving relative local file paths
/// against `base_dir` when provided.
pub fn resolve_audio_inputs_in(inputs: &[AudioInput], base_dir: Option<&Path>) -> Result<Vec<AudioPart>> {
    if inputs.len() > MAX_AUDIO_PER_TURN {
        bail!("Too many audio clips attached ({}; limit is {MAX_AUDIO_PER_TURN} per turn).", inputs.len());
    }
    inputs.iter().map(|input| resolve_audio_input_in(input, base_dir)).collect()
}

/// Wrap raw little-endian 16-bit signed PCM audio (e.g. `fishaudio/s2-pro` streaming
/// 44.1 kHz mono PCM16) in a standard 44-byte RIFF/WAVE header.
///
/// Any trailing partial frame (for example an odd trailing byte on mono PCM16) is
/// truncated so `data_len` is always an exact multiple of `block_align`.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let channels = channels.max(1);
    let sample_rate = sample_rate.max(8000);
    let block_align = channels.saturating_mul(2);
    let align = usize::from(block_align);
    let aligned_len = (pcm.len().min(u32::MAX as usize - 36) / align) * align;
    let data_len = aligned_len as u32;
    let riff_len = data_len.saturating_add(36);
    let byte_rate = sample_rate.saturating_mul(u32::from(channels)).saturating_mul(2);
    let mut wav = Vec::with_capacity(44 + aligned_len);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..aligned_len]);
    wav
}

/// Convert WAV audio bytes to OGG/Opus bytes suitable for Telegram `sendVoice` and
/// WhatsApp audio messages using `ffmpeg`.
pub fn wav_to_ogg_opus(wav: &[u8]) -> Result<Vec<u8>> {
    transcode_with_ffmpeg(wav, &["-c:a", "libopus", "-b:a", "48k", "-vbr", "on", "-f", "ogg"])
        .context("Cannot encode OGG/Opus voice message; ensure `ffmpeg` with libopus is installed.")
}

fn transcode_with_ffmpeg(input: &[u8], out_args: &[&str]) -> Result<Vec<u8>> {
    let mut args = vec!["-y", "-v", "error", "-i", "pipe:0"];
    args.extend_from_slice(out_args);
    args.push("pipe:1");
    transcode_with_binary("ffmpeg", &args, input, MAX_AUDIO_BYTES, FFMPEG_TIMEOUT)
}

fn transcode_with_binary(
    bin: &str,
    args: &[&str],
    input: &[u8],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run `{bin}`"))?;

    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("{bin} stdin unavailable"))?;
    let payload = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });

    // Continuously drain stderr on a dedicated thread (retaining at most MAX_STDERR_BYTES)
    // so the child process can never deadlock on a full stderr OS pipe buffer.
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("{bin} stderr unavailable"))?;
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = stderr;
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if kept.len() < MAX_STDERR_BYTES {
                        let take = (MAX_STDERR_BYTES - kept.len()).min(n);
                        kept.extend_from_slice(&buf[..take]);
                    }
                }
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    });

    // Read stdout up to `max_bytes + 1` on a dedicated thread, then immediately drop stdout
    // so an oversized stream is unblocked and killed without deadlocking.
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("{bin} stdout unavailable"))?;
    let (stdout_tx, stdout_rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(1);
    let stdout_limit = max_bytes.saturating_add(1) as u64;
    let _stdout_reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let res = stdout.take(stdout_limit).read_to_end(&mut out).map(|_| out);
        // `stdout` is dropped here before signaling, closing the read end promptly.
        let _ = stdout_tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    let out = match stdout_rx.recv_timeout(timeout) {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).with_context(|| format!("cannot read {bin} output"));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{bin} timed out after {}s", timeout.as_secs_f32());
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{bin} output reader terminated unexpectedly");
        }
    };

    if out.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        bail!(
            "transcoded audio exceeds {} MiB limit",
            max_bytes.div_ceil(1024 * 1024)
        );
    }

    let status = loop {
        match child.try_wait().with_context(|| format!("cannot wait for {bin}"))? {
            Some(status) => break status,
            None => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("{bin} timed out after {}s", timeout.as_secs_f32());
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
        }
    };

    let err_buf = stderr_reader.join().unwrap_or_default();
    let _ = writer.join();

    if !status.success() {
        let msg = err_buf.trim();
        if msg.is_empty() {
            bail!("{bin} exited with status {status}");
        }
        bail!("{bin} failed: {msg}");
    }
    if out.is_empty() {
        bail!("{bin} produced empty audio output");
    }
    Ok(out)
}

/// Normalize a user-supplied or drag-and-dropped local audio path string.
pub fn normalize_audio_path(raw: &str) -> Option<PathBuf> {
    let mut s = raw.trim();
    if s.is_empty() || s.contains('\n') || s.contains('\r') || s.contains('\0') {
        return None;
    }
    if (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    {
        s = &s[1..s.len() - 1];
    }
    if let Some(rest) = s.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        if !path_part.starts_with('/') {
            return None;
        }
        let decoded = percent_decode(path_part)?;
        return Some(PathBuf::from(decoded));
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return Some(crate::paths::home_dir().join(unescape_shell_path(rest)));
    }
    Some(PathBuf::from(unescape_shell_path(s)))
}

/// Detect whether `input` is a standalone dropped/pasted path to an existing local audio
/// file with a recognised extension and valid audio magic bytes.
pub fn detect_audio_path(input: &str) -> Option<PathBuf> {
    detect_audio_path_in(input, None)
}

/// Detect whether `input` is a standalone dropped/pasted path to an existing local audio
/// file, resolving relative paths against `base_dir` when provided.
pub fn detect_audio_path_in(input: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(trimmed);
    let looks_like_path = unquoted.starts_with('/')
        || unquoted.starts_with("./")
        || unquoted.starts_with("../")
        || unquoted.starts_with("~/")
        || unquoted.starts_with("file://");
    if !looks_like_path {
        return None;
    }
    let mut path = normalize_audio_path(trimmed)?;
    if path.is_relative()
        && let Some(dir) = base_dir
    {
        path = dir.join(path);
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_AUDIO_BYTES as u64 {
        return None;
    }
    let mut file = std::fs::File::open(&path).ok()?;
    let mut header = [0u8; 16];
    let n = file.read(&mut header).ok()?;
    detect_audio_format(&header[..n])?;
    Some(path)
}

fn strip_data_url_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
        && meta.ends_with(";base64")
    {
        return payload;
    }
    s
}

fn unescape_shell_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                if matches!(next, ' ' | '\'' | '"' | '(' | ')' | '[' | ']' | '&' | ';' | '\\') {
                    out.push(next);
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let b = (hi << 4) | lo;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard RFC 4648 base64 encoder (no line breaks).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Bounded RFC 4648 base64 decoder.
pub fn decode_base64_bounded(input: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let max_chars = max_bytes.div_ceil(3).saturating_mul(4).saturating_add(1024);
    if input.len() > max_chars.saturating_mul(2) {
        bail!("Base64 payload exceeds maximum size.");
    }
    let mut out = Vec::with_capacity((input.len() / 4 * 3).min(max_bytes));
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;
    for b in input.bytes() {
        if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
            continue;
        }
        if pad > 0 && b != b'=' {
            bail!("Unexpected character after base64 padding.");
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                if pad > 2 {
                    bail!("Invalid base64 padding.");
                }
                0
            }
            _ => bail!("Invalid base64 character."),
        };
        buf[count] = val;
        count += 1;
        if count == 4 {
            let triple = ((buf[0] as u32) << 18)
                | ((buf[1] as u32) << 12)
                | ((buf[2] as u32) << 6)
                | (buf[3] as u32);
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => bail!("Invalid base64 padding."),
            };
            if out.len() + emit > max_bytes {
                bail!("Decoded audio exceeds maximum size.");
            }
            out.push(((triple >> 16) & 0xFF) as u8);
            if emit >= 2 {
                out.push(((triple >> 8) & 0xFF) as u8);
            }
            if emit == 3 {
                out.push((triple & 0xFF) as u8);
            }
            count = 0;
            if pad > 0 {
                pad = 3;
            }
        }
    }
    if count != 0 {
        bail!("Truncated base64 input.");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_audio_magic_bytes_and_wraps_pcm16_as_wav() {
        let wav = pcm16_to_wav(&[0u8; 32], 44100, 1);
        assert_eq!(wav.len(), 76);
        assert_eq!(detect_audio_format(&wav), Some("wav"));
        let info = parse_wav_info(&wav).unwrap();
        assert_eq!((info.audio_format, info.channels, info.sample_rate, info.bits_per_sample, info.data_bytes), (1, 1, 44100, 16, 32));
        assert_eq!(detect_audio_format(b"OggS\x00\x02"), Some("ogg"));
        assert_eq!(detect_audio_format(b"fLaC\x00\x00"), Some("flac"));
        assert_eq!(detect_audio_format(b"ID3\x04\x00"), Some("mp3"));
        assert_eq!(detect_audio_format(b"\x00\x00\x00\x20ftypM4A "), Some("m4a"));
        assert_eq!(detect_audio_format(&[0x1A, 0x45, 0xDF, 0xA3, 0x9F]), Some("webm"));
        assert_eq!(detect_audio_format(b"<html>not audio</html>"), None);
    }

    #[test]
    fn pcm16_to_wav_truncates_odd_trailing_byte_for_valid_frame_alignment() {
        let wav = pcm16_to_wav(&[1u8; 17], 44100, 1);
        assert_eq!(wav.len(), 44 + 16);
        let info = parse_wav_info(&wav).unwrap();
        assert_eq!(info.data_bytes, 16);
        assert_eq!(u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]), 36 + 16);
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 16);

        // Stereo (block_align = 4) rounds down to a multiple of 4.
        let stereo = pcm16_to_wav(&[2u8; 19], 16000, 2);
        assert_eq!(stereo.len(), 44 + 16);
        assert_eq!(parse_wav_info(&stereo).unwrap().data_bytes, 16);
    }

    #[test]
    fn rejects_invalid_wav_header_with_riff_wave_prefix() {
        let bogus = b"RIFF\x20\x00\x00\x00WAVEnot_a_valid_wav_chunk";
        assert_eq!(detect_audio_format(bogus), Some("wav"));
        assert!(parse_wav_info(bogus).is_none());
        assert!(normalize_wav_bytes(bogus).is_err());
    }

    #[test]
    fn resolves_wav_base64_and_file_inputs_and_relative_cwd() {
        let wav = pcm16_to_wav(&[1, 2, 3, 4], 16000, 1);
        let b64 = encode_base64(&wav);
        let part = resolve_audio_input(&AudioInput {
            path: None,
            data_base64: Some(format!("data:audio/wav;base64,{b64}")),
            format: Some("ogg".into()),
        })
        .unwrap();
        assert_eq!(part.format, "wav");
        assert_eq!(part.data_base64, b64);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("voice note.wav");
        std::fs::write(&file, &wav).unwrap();
        let uri = format!("file://{}", file.to_string_lossy().replace(' ', "%20"));
        assert_eq!(detect_audio_path(&uri), Some(file.clone()));
        assert_eq!(detect_audio_path(&format!("'{}'", file.display())), Some(file.clone()));

        // Relative paths resolve against `base_dir` rather than process cwd.
        assert_eq!(detect_audio_path_in("./voice note.wav", Some(dir.path())), Some(dir.path().join("./voice note.wav")));
        let resolved = resolve_audio_inputs_in(
            &[AudioInput { path: Some("voice note.wav".into()), data_base64: None, format: None }],
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].format, "wav");

        let fake = dir.path().join("fake.wav");
        std::fs::write(&fake, b"plain text").unwrap();
        assert_eq!(detect_audio_path(&fake.to_string_lossy()), None);
        assert!(load_audio_file(&fake).is_err());
    }

    #[test]
    fn transcode_kills_oversized_stdout_promptly_without_deadlock() {
        let started = Instant::now();
        // Continuously writes zero bytes to stdout; exceeds 1024-byte cap immediately.
        let err = transcode_with_binary(
            "sh",
            &["-c", "while true; do printf '0123456789abcdef0123456789abcdef'; done"],
            b"",
            1024,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2), "oversized stdout took too long: {:?}", started.elapsed());
    }

    #[test]
    fn transcode_drains_large_stderr_over_128kib_without_deadlock() {
        // Writes > 128 KiB to stderr (exceeding the 64 KiB Linux pipe buffer) before writing stdout.
        let started = Instant::now();
        let out = transcode_with_binary(
            "sh",
            &["-c", "dd if=/dev/zero bs=1024 count=192 2>/dev/null | tr '\\0' 'E' >&2; printf 'OK'"],
            b"",
            4096,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out, b"OK");
        assert!(started.elapsed() < Duration::from_secs(3), "large stderr took too long: {:?}", started.elapsed());
    }

    #[test]
    fn transcode_kills_hanging_process_at_timeout() {
        let started = Instant::now();
        let err = transcode_with_binary(
            "sh",
            &["-c", "exec sleep 30"],
            b"",
            4096,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2), "timeout took too long: {:?}", started.elapsed());
    }
}
