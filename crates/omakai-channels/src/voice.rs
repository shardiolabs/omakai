//! Local speech-to-text for incoming channel voice notes and audio messages.
//!
//! Writes downloaded audio bytes to a private (`0600`) temporary file, runs a local
//! transcriber (`superwhisper transcribe <file>` by default, with no shell), and deletes
//! the temporary file immediately afterwards.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Hard cap on downloaded incoming voice/audio attachments (10 MiB).
pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
/// Maximum time a single voice-note transcription may take.
pub const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(30);

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Map a MIME type or remote file path to a safe audio file extension.
pub fn ext_from_mime_or_path(mime: Option<&str>, path: Option<&str>) -> &'static str {
    let base_mime = mime.unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match base_mime.as_str() {
        "audio/ogg" | "audio/opus" | "application/ogg" => return "ogg",
        "audio/mpeg" | "audio/mp3" => return "mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => return "m4a",
        "audio/wav" | "audio/x-wav" | "audio/wave" => return "wav",
        "audio/webm" => return "webm",
        "audio/aac" => return "aac",
        "audio/flac" => return "flac",
        _ => {}
    }
    if let Some(ext) = path.and_then(|p| Path::new(p).extension()).and_then(|e| e.to_str()) {
        match ext.to_ascii_lowercase().as_str() {
            "ogg" | "oga" | "opus" => return "ogg",
            "mp3" => return "mp3",
            "m4a" | "mp4" => return "m4a",
            "wav" => return "wav",
            "webm" => return "webm",
            "aac" => return "aac",
            "flac" => return "flac",
            _ => {}
        }
    }
    "ogg"
}

/// Format a transcribed voice note for the conversation, preserving any attached caption.
pub fn format_voice_inbound(transcript: &str, caption: Option<&str>) -> String {
    let body = transcript.trim();
    match caption.map(str::trim).filter(|c| !c.is_empty()) {
        Some(cap) => format!("[Voice note] {body}\n{cap}"),
        None => format!("[Voice note] {body}"),
    }
}

/// Check whether `media_url` may receive the WhatsApp Bearer token for downloading incoming audio.
/// Allows the exact origin of `api_base` (for tests or a configured proxy) or HTTPS Meta media hosts.
pub fn allowed_media_download_url(media_url: &str, api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(media_url) else { return false };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if let Ok(base) = reqwest::Url::parse(api_base)
        && url.scheme() == base.scheme()
        && url.host_str() == base.host_str()
        && url.port_or_known_default() == base.port_or_known_default()
    {
        return true;
    }
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let host = host.to_ascii_lowercase();
    const META_SUFFIXES: [&str; 4] = ["whatsapp.com", "whatsapp.net", "fbsbx.com", "fbcdn.net"];
    META_SUFFIXES.iter().any(|suf| host == *suf || host.ends_with(&format!(".{suf}")))
}

/// Read an HTTP response body up to `MAX_AUDIO_BYTES`, rejecting larger payloads before buffering.
pub async fn read_bounded_bytes(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > MAX_AUDIO_BYTES
    {
        return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("could not read audio bytes: {e}"))? {
        if buf.len().saturating_add(chunk.len()) > MAX_AUDIO_BYTES {
            return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err("voice note was empty".into());
    }
    Ok(buf)
}

/// Transcribe raw audio bytes using `bin` (defaults to `superwhisper` on `PATH`).
pub async fn transcribe_bytes(bin: Option<&Path>, bytes: &[u8], ext: &str) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("voice note was empty".into());
    }
    if bytes.len() > MAX_AUDIO_BYTES {
        return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
    }
    let safe_ext = if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        ext.to_ascii_lowercase()
    } else {
        "ogg".into()
    };
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("omakai-voice-{}-{stamp}-{seq}.{safe_ext}", std::process::id()));
    write_private_temp(&path, bytes).map_err(|e| format!("could not stage audio file: {e}"))?;
    let _guard = TempFileGuard(path.clone());

    let program = bin.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("superwhisper"));
    let child = tokio::process::Command::new(&program)
        .arg("transcribe")
        .arg(&path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "Voice notes need superwhisper installed to transcribe audio. Send text instead.".to_string()
            } else {
                format!("could not run audio transcriber: {e}")
            }
        })?;
    let output = tokio::time::timeout(TRANSCRIBE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "Voice note transcription timed out. Send a shorter clip or text instead.".to_string())?
        .map_err(|e| format!("audio transcriber failed: {e}"))?;
    if !output.status.success() {
        return Err("Voice note could not be transcribed. Try again or send text instead.".into());
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let transcript = extract_transcript(&raw);
    if transcript.is_empty() {
        return Err("Voice note had no recognizable speech.".into());
    }
    Ok(transcript)
}

fn extract_transcript(raw: &str) -> String {
    if raw.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(t) = v.get("text").or_else(|| v.get("transcript")).and_then(|s| s.as_str())
    {
        return t.trim().to_string();
    }
    raw.trim().to_string()
}

fn write_private_temp(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_media_urls_restrict_token_destination() {
        assert!(allowed_media_download_url("https://lookaside.fbsbx.com/whatsapp_business/attachments/?mid=1", "https://api.whatsapp.com/agent/v1"));
        assert!(allowed_media_download_url("https://mmg.whatsapp.net/v/t62.7117-24/1", "https://api.whatsapp.com/agent/v1"));
        assert!(allowed_media_download_url("http://127.0.0.1:41234/media-file/1", "http://127.0.0.1:41234"));
        assert!(!allowed_media_download_url("http://lookaside.fbsbx.com/a", "https://api.whatsapp.com/agent/v1"));
        assert!(!allowed_media_download_url("https://evil.example/steal", "https://api.whatsapp.com/agent/v1"));
        assert!(!allowed_media_download_url("https://user:pass@lookaside.fbsbx.com/a", "https://api.whatsapp.com/agent/v1"));
    }

    #[test]
    fn extract_transcript_handles_plain_and_json_output() {
        assert_eq!(extract_transcript("  hello world \n"), "hello world");
        assert_eq!(extract_transcript(r#"{"text": "check disk usage"}"#), "check disk usage");
    }

    #[test]
    fn ext_detection_covers_voice_mimes_and_paths() {
        assert_eq!(ext_from_mime_or_path(Some("audio/ogg; codecs=opus"), None), "ogg");
        assert_eq!(ext_from_mime_or_path(Some("audio/mp4"), None), "m4a");
        assert_eq!(ext_from_mime_or_path(None, Some("voice/file_12.oga")), "ogg");
        assert_eq!(ext_from_mime_or_path(None, Some("audio/clip.mp3")), "mp3");
        assert_eq!(ext_from_mime_or_path(None, None), "ogg");
    }
}
