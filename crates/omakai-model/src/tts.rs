//! OpenAI-compatible `/v1/audio/speech` streaming TTS client, tuned for Fish Audio
//! S2-Pro (`fishaudio/s2-pro`) served through CapyCTL / vLLM-Omni.

use anyhow::{Context, Result, anyhow, bail};
use omakai_core::config::TtsConfig;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Maximum synthesized audio payload accepted from the TTS server (25 MiB).
const MAX_TTS_BYTES: usize = omakai_core::audio::MAX_AUDIO_BYTES;

/// Client for an OpenAI-compatible `/v1/audio/speech` endpoint.
#[derive(Clone)]
pub struct TtsClient {
    url: String,
    model: String,
    voice: Option<String>,
    api_key: Option<String>,
    stream_format: Option<String>,
    sample_rate: u32,
    http: reqwest::Client,
}

impl TtsClient {
    /// Build a client from `[voice.tts]`. Returns `Ok(None)` when TTS is disabled.
    pub fn from_config(cfg: &TtsConfig) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let api_key = resolve_api_key_sync(cfg.api_key_file.as_deref(), &cfg.api_key_env)?;
        Self::build(cfg, api_key).map(Some)
    }

    /// Async version of [`Self::from_config`] that reads `api_key_file` via `tokio::fs`
    /// without blocking the async runtime.
    pub async fn from_config_async(cfg: &TtsConfig) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let api_key = resolve_api_key_async(cfg.api_key_file.as_deref(), &cfg.api_key_env).await?;
        Self::build(cfg, api_key).map(Some)
    }

    fn build(cfg: &TtsConfig, api_key: Option<String>) -> Result<Self> {
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            bail!("`[voice.tts] base_url` is empty. Set it in `~/.config/omakai/config.toml`.");
        }
        let model = cfg.model.trim();
        if model.is_empty() {
            bail!(
                "`[voice.tts] model` is empty. Set it in `~/.config/omakai/config.toml` (for example `fishaudio/s2-pro`)."
            );
        }
        let timeout = Duration::from_secs(cfg.timeout_secs.clamp(5, 300));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .build()
            .context("cannot build TTS HTTP client")?;
        Ok(Self {
            url: format!("{base}/audio/speech"),
            model: model.to_string(),
            voice: (!cfg.voice.trim().is_empty()).then(|| cfg.voice.trim().to_string()),
            api_key,
            stream_format: (!cfg.stream_format.trim().is_empty()).then(|| cfg.stream_format.trim().to_string()),
            sample_rate: cfg.sample_rate.max(8000),
            http,
        })
    }

    /// Synthesize `text` into playable WAV bytes.
    ///
    /// Sends `"response_format": "pcm"`, `"stream": true`, and `"stream_format": "audio"`
    /// (when configured) so `vLLM-Omni 0.35.0` serving `fishaudio/s2-pro` streams raw
    /// 44.1 kHz mono PCM16 bytes instead of SSE JSON, then wraps raw PCM with a standard
    /// 44-byte RIFF/WAVE header. Servers that return WAV directly pass through untouched;
    /// JSON/text error payloads are rejected explicitly and compressed audio formats
    /// (MP3/OGG/FLAC/M4A/WebM) are transcoded to WAV via `ffmpeg` rather than wrapped as raw PCM.
    pub async fn synthesize_wav(&self, text: &str) -> Result<Vec<u8>> {
        let cleaned = clean_for_speech(text);
        if cleaned.is_empty() {
            bail!("There is no text to synthesize.");
        }
        let mut body = json!({
            "model": self.model,
            "input": cleaned,
            "response_format": "pcm",
            "stream": true,
        });
        if let Some(ref voice) = self.voice {
            body["voice"] = Value::String(voice.clone());
        }
        if let Some(ref sf) = self.stream_format {
            body["stream_format"] = Value::String(sf.clone());
        }

        let mut req = self.http.post(&self.url).json(&body);
        if let Some(ref key) = self.api_key {
            req = req.bearer_auth(key);
        }
        let mut resp = req.send().await.map_err(|e| {
            anyhow!(
                "Cannot reach the TTS endpoint at {} ({e}). Check `[voice.tts]` in `~/.config/omakai/config.toml`.",
                self.url
            )
        })?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            let detail = extract_error_detail(&err_body);
            bail!("TTS endpoint returned HTTP {}: {detail}", status.as_u16());
        }
        if let Some(len) = resp.content_length()
            && len > MAX_TTS_BYTES as u64
        {
            bail!("TTS audio response exceeded the {} MiB limit.", MAX_TTS_BYTES / (1024 * 1024));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("TTS audio stream interrupted")? {
            if bytes.len().saturating_add(chunk.len()) > MAX_TTS_BYTES {
                bail!("TTS audio response exceeded the {} MiB limit.", MAX_TTS_BYTES / (1024 * 1024));
            }
            bytes.extend_from_slice(&chunk);
        }
        decode_tts_response(&content_type, bytes, self.sample_rate).await
    }

    /// Synthesize `text` and encode as OGG/Opus bytes suitable for Telegram `sendVoice`
    /// and WhatsApp voice messages.
    pub async fn synthesize_ogg_opus(&self, text: &str) -> Result<Vec<u8>> {
        let wav = self.synthesize_wav(text).await?;
        tokio::task::spawn_blocking(move || omakai_core::audio::wav_to_ogg_opus(&wav))
            .await
            .context("OGG/Opus encoding task failed")?
    }
}

async fn decode_tts_response(content_type: &str, bytes: Vec<u8>, sample_rate: u32) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        bail!("TTS endpoint returned empty audio.");
    }
    if content_type.contains("text/event-stream") || bytes.starts_with(b"event:") || bytes.starts_with(b"data:") {
        bail!(
            "TTS endpoint returned SSE events instead of raw audio. Set `stream_format = \"audio\"` under `[voice.tts]` in `~/.config/omakai/config.toml`."
        );
    }

    // Never wrap JSON, HTML, or plain-text error responses in a PCM16 WAV header.
    let first_non_ws = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
    if content_type.starts_with("application/json")
        || content_type.starts_with("text/")
        || matches!(first_non_ws, Some(b'{' | b'[' | b'<'))
    {
        let body_text = String::from_utf8_lossy(&bytes);
        let detail = extract_error_detail(&body_text);
        let label = if content_type.is_empty() { "non-audio body" } else { content_type };
        bail!("TTS endpoint returned {label} instead of audio: {detail}");
    }

    match omakai_core::audio::detect_audio_format(&bytes) {
        Some("wav") => {
            if omakai_core::audio::parse_wav_info(&bytes).is_none() {
                bail!("TTS endpoint returned an invalid WAV response.");
            }
            Ok(bytes)
        }
        Some(other) => {
            // Compressed container (MP3/OGG/FLAC/M4A/WebM): transcode cleanly via ffmpeg
            // instead of wrapping compressed bytes as raw PCM16 static.
            tokio::task::spawn_blocking(move || omakai_core::audio::normalize_wav_bytes(&bytes))
                .await
                .context("TTS audio transcode task failed")?
                .with_context(|| {
                    format!(
                        "TTS endpoint returned {other} audio instead of raw PCM/WAV and could not be converted to WAV."
                    )
                })
        }
        None => {
            if is_compressed_audio_content_type(content_type) {
                bail!(
                    "TTS endpoint declared `{content_type}` instead of raw PCM16/WAV audio and the payload could not be decoded."
                );
            }
            Ok(omakai_core::audio::pcm16_to_wav(&bytes, sample_rate, 1))
        }
    }
}

fn is_compressed_audio_content_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "audio/mpeg"
            | "audio/mp3"
            | "audio/ogg"
            | "audio/opus"
            | "application/ogg"
            | "audio/flac"
            | "audio/mp4"
            | "audio/m4a"
            | "audio/x-m4a"
            | "audio/aac"
            | "audio/webm"
    )
}

/// Strip fenced code blocks and collapse excess whitespace so spoken replies stay natural.
fn clean_for_speech(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(trimmed.trim_start_matches('#').trim());
    }
    // Cap spoken replies so TTS latency stays fast and bounded.
    out.chars().take(1200).collect()
}

fn extract_error_detail(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
                .or_else(|| v.get("detail").and_then(Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.trim().chars().take(200).collect())
}

fn parse_api_key_contents(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed)
        && let Some(k) = v.get("api_key").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(k.to_string());
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.trim().strip_prefix("api_key:") {
            let key = rest.trim().trim_matches(['"', '\'']);
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn env_api_key(env_name: &str) -> Option<String> {
    let env_name = env_name.trim();
    if env_name.is_empty() {
        return None;
    }
    std::env::var(env_name)
        .ok()
        .map(|val| val.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn resolve_api_key_sync(file: Option<&Path>, env_name: &str) -> Result<Option<String>> {
    if let Some(path) = file {
        let expanded = omakai_proto::paths::expand_tilde(path);
        let raw = std::fs::read_to_string(&expanded)
            .with_context(|| format!("cannot read TTS API key file `{}`", expanded.display()))?;
        if let Some(key) = parse_api_key_contents(&raw) {
            return Ok(Some(key));
        }
    }
    Ok(env_api_key(env_name))
}

async fn resolve_api_key_async(file: Option<&Path>, env_name: &str) -> Result<Option<String>> {
    if let Some(path) = file {
        let expanded = omakai_proto::paths::expand_tilde(path);
        let raw = tokio::fs::read_to_string(&expanded)
            .await
            .with_context(|| format!("cannot read TTS API key file `{}`", expanded.display()))?;
        if let Some(key) = parse_api_key_contents(&raw) {
            return Ok(Some(key));
        }
    }
    Ok(env_api_key(env_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn decode_tts_response_rejects_json_text_and_unconvertible_mp3_and_aligns_odd_pcm() {
        // JSON error body on HTTP 200 must never be wrapped in a WAV header.
        let json_err = decode_tts_response("application/json", br#"{"error":"bad voice"}"#.to_vec(), 44100)
            .await
            .unwrap_err();
        assert!(json_err.to_string().contains("bad voice"), "{json_err:#}");

        // JSON body even without Content-Type must be rejected.
        let json_no_ct = decode_tts_response("", br#"  {"detail":"overloaded"}"#.to_vec(), 44100)
            .await
            .unwrap_err();
        assert!(json_no_ct.to_string().contains("overloaded"), "{json_no_ct:#}");

        // HTML / text response must be rejected.
        assert!(decode_tts_response("text/html", b"<html>502</html>".to_vec(), 44100).await.is_err());

        // Compressed MP3 header with invalid/truncated payload must NOT be wrapped as raw PCM16 WAV.
        let mp3_err = decode_tts_response("audio/mpeg", b"ID3\x04\x00\x00\x00\x00\x00\x00not_pcm".to_vec(), 44100)
            .await
            .unwrap_err();
        assert!(mp3_err.to_string().contains("mp3") || mp3_err.to_string().contains("WAV"), "{mp3_err:#}");

        // Odd-length raw PCM16 produces valid even-byte WAV framing.
        let wav = decode_tts_response("audio/pcm", vec![0x11u8; 17], 44100).await.unwrap();
        assert_eq!(wav.len(), 44 + 16);
        let info = omakai_core::audio::parse_wav_info(&wav).unwrap();
        assert_eq!(info.data_bytes, 16);

        // Valid WAV passes through untouched.
        let direct = omakai_core::audio::pcm16_to_wav(&[1, 2, 3, 4], 24000, 1);
        let passthrough = decode_tts_response("audio/wav", direct.clone(), 44100).await.unwrap();
        assert_eq!(passthrough, direct);
    }
}
