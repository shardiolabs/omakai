//! OpenAI-compatible `/v1/audio/speech` streaming TTS client, tuned for Fish Audio
//! S2-Pro (`fishaudio/s2-pro`) served through Shardio Keystone / vLLM-Omni.

use anyhow::{Context, Result, anyhow, bail};
use omakai_core::config::TtsConfig;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Maximum synthesized audio payload accepted from the TTS server (25 MiB).
const MAX_TTS_BYTES: usize = omakai_core::audio::MAX_AUDIO_BYTES;

/// Maximum local reference audio clip size accepted for zero-shot voice cloning (10 MiB).
const MAX_REF_AUDIO_BYTES: usize = 10 * 1024 * 1024;

/// Client for an OpenAI-compatible `/v1/audio/speech` endpoint.
#[derive(Clone)]
pub struct TtsClient {
    url: String,
    model: String,
    voice: Option<String>,
    ref_audio: Option<String>,
    ref_text: Option<String>,
    api_key: Option<String>,
    stream_format: Option<String>,
    sample_rate: u32,
    http: reqwest::Client,
}

impl TtsClient {
    /// Build a client from `[voice.tts]`. Returns `Ok(None)` when TTS is disabled.
    pub fn from_config(cfg: &TtsConfig) -> Result<Option<Self>> {
        Self::from_config_in(cfg, &omakai_proto::paths::home_dir())
    }

    /// Build a client from `[voice.tts]`, expanding leading `~/` paths against `home`.
    pub fn from_config_in(cfg: &TtsConfig, home: &Path) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let api_key = resolve_api_key_in_sync(cfg.api_key_file.as_deref(), &cfg.api_key_env, home)?;
        let ref_audio = resolve_ref_audio_opt_in_sync(&cfg.ref_audio, home)?;
        Self::build(cfg, api_key, ref_audio).map(Some)
    }

    /// Async version of [`Self::from_config`] that reads `api_key_file` and `ref_audio`
    /// via `tokio::fs` without blocking the async runtime.
    pub async fn from_config_async(cfg: &TtsConfig) -> Result<Option<Self>> {
        Self::from_config_in_async(cfg, &omakai_proto::paths::home_dir()).await
    }

    /// Async version of [`Self::from_config_in`] that expands leading `~/` paths against `home`.
    pub async fn from_config_in_async(cfg: &TtsConfig, home: &Path) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let api_key = resolve_api_key_in_async(cfg.api_key_file.as_deref(), &cfg.api_key_env, home).await?;
        let ref_audio = resolve_ref_audio_opt_in_async(&cfg.ref_audio, home).await?;
        Self::build(cfg, api_key, ref_audio).map(Some)
    }

    /// Configured model identifier sent to `/audio/speech`.
    pub fn model(&self) -> &str {
        &self.model
    }

    fn build(cfg: &TtsConfig, api_key: Option<String>, ref_audio: Option<String>) -> Result<Self> {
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
        let url = if base.ends_with("/audio/speech") {
            base.to_string()
        } else {
            format!("{base}/audio/speech")
        };
        let timeout = Duration::from_secs(cfg.timeout_secs.clamp(5, 300));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .build()
            .context("cannot build TTS HTTP client")?;
        let ref_text = if ref_audio.is_some() {
            (!cfg.ref_text.trim().is_empty()).then(|| cfg.ref_text.trim().to_string())
        } else {
            None
        };
        Ok(Self {
            url,
            model: model.to_string(),
            voice: (!cfg.voice.trim().is_empty()).then(|| cfg.voice.trim().to_string()),
            ref_audio,
            ref_text,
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
        if let Some(ref ref_audio) = self.ref_audio {
            body["ref_audio"] = Value::String(ref_audio.clone());
            if let Some(ref ref_text) = self.ref_text {
                body["ref_text"] = Value::String(ref_text.clone());
            }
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
pub fn clean_for_speech(text: &str) -> String {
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

/// Extract a Bearer API key from a Shardio Keystone JSON file (`{"api_key": "..."}`),
/// a YAML `api_key: ...` line, or a raw key file.
pub fn parse_api_key_contents(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("api_key").and_then(Value::as_str).map(str::trim).map(str::to_string))
            .filter(|s| !s.is_empty());
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.trim().strip_prefix("api_key:") {
            let key = rest.trim().trim_matches(['"', '\'']);
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    Some(trimmed.to_string())
}

/// Load a reference audio clip for zero-shot voice cloning from a `data:`/`http://`/`https://` URI
/// or a local audio file (expanding leading `~/` against the user's home directory).
pub fn load_ref_audio_sync(spec: &str) -> Result<String> {
    load_ref_audio_in_sync(spec, &omakai_proto::paths::home_dir())
}

/// Async version of [`load_ref_audio_sync`] using `tokio::fs`.
pub async fn load_ref_audio_async(spec: &str) -> Result<String> {
    load_ref_audio_in_async(spec, &omakai_proto::paths::home_dir()).await
}

/// Async version of [`load_ref_audio_sync`] expanding leading `~/` against `home`.
pub async fn load_ref_audio_in_async(spec: &str, home: &Path) -> Result<String> {
    let spec = spec.trim();
    if spec.starts_with("data:") || spec.starts_with("http://") || spec.starts_with("https://") {
        return Ok(spec.to_string());
    }
    let path = omakai_proto::paths::expand_tilde_in(Path::new(spec), home);
    let meta = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("cannot read TTS reference audio `{}`", path.display()))?;
    if !meta.is_file() {
        bail!("TTS reference audio `{}` is not a regular file", path.display());
    }
    if meta.len() > MAX_REF_AUDIO_BYTES as u64 {
        bail!(
            "reference audio file is too large ({} bytes, max {} MiB)",
            meta.len(),
            MAX_REF_AUDIO_BYTES / (1024 * 1024)
        );
    }
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("cannot read TTS reference audio `{}`", path.display()))?;
    encode_ref_audio_bytes(&bytes)
}

fn load_ref_audio_in_sync(spec: &str, home: &Path) -> Result<String> {
    let spec = spec.trim();
    if spec.starts_with("data:") || spec.starts_with("http://") || spec.starts_with("https://") {
        return Ok(spec.to_string());
    }
    let path = omakai_proto::paths::expand_tilde_in(Path::new(spec), home);
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("cannot read TTS reference audio `{}`", path.display()))?;
    if !meta.is_file() {
        bail!("TTS reference audio `{}` is not a regular file", path.display());
    }
    if meta.len() > MAX_REF_AUDIO_BYTES as u64 {
        bail!(
            "reference audio file is too large ({} bytes, max {} MiB)",
            meta.len(),
            MAX_REF_AUDIO_BYTES / (1024 * 1024)
        );
    }
    let bytes = std::fs::read(&path)
        .with_context(|| format!("cannot read TTS reference audio `{}`", path.display()))?;
    encode_ref_audio_bytes(&bytes)
}

fn encode_ref_audio_bytes(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() {
        bail!("reference audio file is empty");
    }
    if bytes.len() > MAX_REF_AUDIO_BYTES {
        bail!(
            "reference audio file is too large ({} bytes, max {} MiB)",
            bytes.len(),
            MAX_REF_AUDIO_BYTES / (1024 * 1024)
        );
    }
    let mime = if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WAVE" {
        "audio/wav"
    } else if bytes.starts_with(b"OggS") {
        "audio/ogg"
    } else if bytes.starts_with(b"fLaC") {
        "audio/flac"
    } else {
        "audio/mpeg"
    };
    Ok(format!("data:{mime};base64,{}", omakai_core::image::encode_base64(bytes)))
}

fn resolve_ref_audio_opt_in_sync(spec: &str, home: &Path) -> Result<Option<String>> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    load_ref_audio_in_sync(spec, home).map(Some)
}

async fn resolve_ref_audio_opt_in_async(spec: &str, home: &Path) -> Result<Option<String>> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    load_ref_audio_in_async(spec, home).await.map(Some)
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

fn clean_key_file_path(file: Option<&Path>) -> Option<&Path> {
    let path = file?;
    match path.to_str() {
        Some(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| Path::new(trimmed))
        }
        None => (!path.as_os_str().is_empty()).then_some(path),
    }
}

fn resolve_api_key_in_sync(file: Option<&Path>, env_name: &str, home: &Path) -> Result<Option<String>> {
    if let Some(path) = clean_key_file_path(file) {
        let expanded = omakai_proto::paths::expand_tilde_in(path, home);
        let raw = std::fs::read_to_string(&expanded)
            .with_context(|| format!("cannot read TTS API key file `{}`", expanded.display()))?;
        let key = parse_api_key_contents(&raw)
            .ok_or_else(|| anyhow!("TTS API key file `{}` is empty or missing an `api_key` field.", expanded.display()))?;
        return Ok(Some(key));
    }
    Ok(env_api_key(env_name))
}

async fn resolve_api_key_in_async(file: Option<&Path>, env_name: &str, home: &Path) -> Result<Option<String>> {
    if let Some(path) = clean_key_file_path(file) {
        let expanded = omakai_proto::paths::expand_tilde_in(path, home);
        let raw = tokio::fs::read_to_string(&expanded)
            .await
            .with_context(|| format!("cannot read TTS API key file `{}`", expanded.display()))?;
        let key = parse_api_key_contents(&raw)
            .ok_or_else(|| anyhow!("TTS API key file `{}` is empty or missing an `api_key` field.", expanded.display()))?;
        return Ok(Some(key));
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

    #[test]
    fn parse_api_key_contents_supports_keystone_json_yaml_and_raw() {
        assert_eq!(
            parse_api_key_contents(r#"{"api_key": "ks-json-123", "user": "local"}"#).as_deref(),
            Some("ks-json-123")
        );
        assert_eq!(parse_api_key_contents(r#"{"api_key": "   "}"#), None);
        assert_eq!(parse_api_key_contents(r#"{"token": "wrong-field"}"#), None);
        assert_eq!(parse_api_key_contents("{not-json"), None);
        assert_eq!(parse_api_key_contents("api_key: \"ks-yaml-456\"\n").as_deref(), Some("ks-yaml-456"));
        assert_eq!(parse_api_key_contents("api_key: 'ks-yaml-789'\n").as_deref(), Some("ks-yaml-789"));
        assert_eq!(parse_api_key_contents("  raw-bearer-token  \n").as_deref(), Some("raw-bearer-token"));
        assert_eq!(parse_api_key_contents("   \n\t "), None);
    }

    #[tokio::test]
    async fn load_ref_audio_handles_uris_and_tilde_expanded_local_files() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            load_ref_audio_in_async("data:audio/ogg;base64,AA==", home.path()).await.unwrap(),
            "data:audio/ogg;base64,AA=="
        );
        assert_eq!(
            load_ref_audio_in_async("https://example.invalid/ref.wav", home.path()).await.unwrap(),
            "https://example.invalid/ref.wav"
        );
        assert_eq!(
            load_ref_audio_in_async("http://127.0.0.1:9000/ref.mp3", home.path()).await.unwrap(),
            "http://127.0.0.1:9000/ref.mp3"
        );

        let voices = home.path().join("voices");
        std::fs::create_dir_all(&voices).unwrap();
        let wav_bytes = omakai_core::audio::pcm16_to_wav(&[1, 2, 3, 4], 16000, 1);
        std::fs::write(voices.join("clone.wav"), &wav_bytes).unwrap();
        let data_uri = load_ref_audio_in_async("~/voices/clone.wav", home.path()).await.unwrap();
        assert_eq!(
            data_uri,
            format!("data:audio/wav;base64,{}", omakai_core::image::encode_base64(&wav_bytes))
        );

        let mp3_bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00frame";
        std::fs::write(voices.join("clone.mp3"), mp3_bytes).unwrap();
        let mp3_uri = load_ref_audio_in_async("~/voices/clone.mp3", home.path()).await.unwrap();
        assert_eq!(
            mp3_uri,
            format!("data:audio/mpeg;base64,{}", omakai_core::image::encode_base64(mp3_bytes))
        );

        std::fs::write(voices.join("empty.wav"), b"").unwrap();
        assert!(load_ref_audio_in_async("~/voices/empty.wav", home.path()).await.is_err());
    }

    #[tokio::test]
    async fn tts_client_sends_ref_audio_ref_text_keystone_key_and_supports_audio_speech_base_url() {
        use std::path::PathBuf;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let home = tempfile::tempdir().unwrap();
        let cred_dir = home.path().join(".local/state/keystone/identity");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(cred_dir.join("credentials"), r#"{"api_key":"ks-tts-secret"}"#).unwrap();

        let voices_dir = home.path().join("voices");
        std::fs::create_dir_all(&voices_dir).unwrap();
        let ref_wav = omakai_core::audio::pcm16_to_wav(&[9, 8, 7, 6], 16000, 1);
        std::fs::write(voices_dir.join("ref.wav"), &ref_wav).unwrap();
        let expected_data_uri = format!("data:audio/wav;base64,{}", omakai_core::image::encode_base64(&ref_wav));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut buf = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&req_bytes[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().ok();
                            }
                        }
                    }
                    if let (Some(end), Some(len)) = (header_end, content_len)
                        && req_bytes.len() >= end + len
                    {
                        break;
                    }
                }
                captured_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req_bytes).into_owned());
                let pcm = [0u8; 16];
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    pcm.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&pcm).await.unwrap();
            }
        });

        // 1. base_url ending in /v1 + ~/ api_key_file (Keystone JSON) + ~/ ref_audio + ref_text
        let cfg = TtsConfig {
            enabled: true,
            base_url: format!("http://{addr}/v1"),
            model: "fishaudio/s2-pro".into(),
            api_key_file: Some(PathBuf::from("~/.local/state/keystone/identity/credentials")),
            ref_audio: "~/voices/ref.wav".into(),
            ref_text: "Reference clip transcript.".into(),
            ..Default::default()
        };
        let client = TtsClient::from_config_in_async(&cfg, home.path()).await.unwrap().unwrap();
        let wav = client.synthesize_wav("Hello cloned voice.").await.unwrap();
        assert_eq!(omakai_core::audio::detect_audio_format(&wav), Some("wav"));

        // 2. base_url already ending in /audio/speech does not duplicate /audio/speech
        let cfg_direct = TtsConfig {
            enabled: true,
            base_url: format!("http://{addr}/v1/audio/speech"),
            model: "fishaudio/s2-pro".into(),
            ref_audio: "data:audio/wav;base64,AA==".into(),
            ref_text: "Inline transcript.".into(),
            ..Default::default()
        };
        let client_direct = TtsClient::from_config_in_async(&cfg_direct, home.path()).await.unwrap().unwrap();
        let wav2 = client_direct.synthesize_wav("Second reply.").await.unwrap();
        assert_eq!(omakai_core::audio::detect_audio_format(&wav2), Some("wav"));

        srv.await.unwrap();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);

        let (hdr1, body1) = reqs[0].split_once("\r\n\r\n").unwrap();
        assert!(hdr1.starts_with("POST /v1/audio/speech HTTP/1.1"), "{hdr1}");
        assert!(
            hdr1.lines().any(|l| l.eq_ignore_ascii_case("authorization: Bearer ks-tts-secret")),
            "{hdr1}"
        );
        let json1: Value = serde_json::from_str(body1).unwrap();
        assert_eq!(json1["ref_audio"], expected_data_uri);
        assert_eq!(json1["ref_text"], "Reference clip transcript.");
        assert_eq!(json1["stream_format"], "audio");

        let (hdr2, body2) = reqs[1].split_once("\r\n\r\n").unwrap();
        assert!(hdr2.starts_with("POST /v1/audio/speech HTTP/1.1"), "{hdr2}");
        assert!(!hdr2.contains("/audio/speech/audio/speech"), "{hdr2}");
        let json2: Value = serde_json::from_str(body2).unwrap();
        assert_eq!(json2["ref_audio"], "data:audio/wav;base64,AA==");
        assert_eq!(json2["ref_text"], "Inline transcript.");
    }
}
