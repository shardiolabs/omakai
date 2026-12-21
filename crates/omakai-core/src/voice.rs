//! Local speech-to-text for voice notes and audio messages across all Omakai surfaces
//! (chat channels, TUI, CLI, daemon, and loopback web UI).
//!
//! Writes raw audio bytes to a private (`0600`) temporary file (or reads an existing local
//! audio file), invokes a local transcriber (`superwhisper transcribe <file>` by default,
//! polling `superwhisper read` when it returns an async `session_id`), and deletes any
//! staged temporary file immediately afterwards.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Hard cap on voice/audio payloads (10 MiB).
pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
/// Maximum time a single voice-note transcription may take.
pub const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Prefix applied to transcribed voice prompts so the model knows the message was spoken.
pub const VOICE_PREFIX: &str = "[Voice note]";

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
static TRANSCRIBE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether `ext` (case-insensitive, without leading dot) is a supported audio extension.
pub fn is_audio_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ogg" | "oga" | "opus" | "mp3" | "m4a" | "mp4" | "wav" | "webm" | "aac" | "flac"
    )
}

/// Map a MIME type or remote/local file path to a safe audio file extension.
pub fn ext_from_mime_or_path(mime: Option<&str>, path: Option<&str>) -> &'static str {
    let base_mime = mime.unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match base_mime.as_str() {
        "audio/ogg" | "audio/opus" | "application/ogg" => return "ogg",
        "audio/mpeg" | "audio/mp3" => return "mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => return "m4a",
        "audio/wav" | "audio/x-wav" | "audio/wave" => return "wav",
        "audio/webm" | "video/webm" => return "webm",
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
        Some(cap) => format!("{VOICE_PREFIX} {body}\n{cap}"),
        None => format!("{VOICE_PREFIX} {body}"),
    }
}

/// Strip the `[Voice note] ` prefix when present and return the underlying spoken text.
/// Returns `None` if `text` is not a single-line voice note without an extra caption.
pub fn strip_voice_prefix(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix(VOICE_PREFIX)?;
    let rest = rest.trim_start();
    if rest.is_empty() || rest.contains('\n') {
        return None;
    }
    Some(rest)
}

/// If a spoken voice transcript is a standalone control word (e.g. `"Yes."`, `"No!"`, `"Stop."`),
/// return the canonical lowercase control word so channels can route approvals and stops naturally.
/// Spoken `"always"` is intentionally excluded so a voice note can never grant session-wide approval.
pub fn parse_voice_control(transcript: &str) -> Option<&'static str> {
    let cleaned = transcript
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';' | '"' | '\''))
        .trim()
        .to_ascii_lowercase();
    match cleaned.as_str() {
        "yes" | "yeah" | "yep" | "approve" | "allow" | "ok" | "okay" => Some("yes"),
        "no" | "nope" | "deny" | "reject" => Some("no"),
        "stop" | "cancel" => Some("stop"),
        _ => None,
    }
}

/// Normalize a user-supplied local audio path (handling quotes, `file://` URLs, and `~/`).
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
    let unescaped = if let Some(uri_path) = s.strip_prefix("file://") {
        let path_part = uri_path.strip_prefix("localhost").unwrap_or(uri_path);
        if !path_part.starts_with('/') {
            return None;
        }
        percent_decode(path_part)
    } else {
        s.replace("\\ ", " ")
    };
    let expanded = if let Some(rest) = unescaped.strip_prefix("~/") {
        omakai_proto::paths::home_dir().join(rest)
    } else {
        PathBuf::from(unescaped)
    };
    Some(expanded)
}

/// Detect whether `raw` is a standalone path (dragged/dropped or pasted) pointing to an existing
/// regular local audio file.
pub fn detect_audio_path(raw: &str) -> Option<PathBuf> {
    detect_audio_path_in(raw, None)
}

/// Detect whether `raw` is a standalone path pointing to an existing regular local audio file,
/// resolving relative paths against `base_dir` when provided.
pub fn detect_audio_path_in(raw: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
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
    let ext = path.extension().and_then(|e| e.to_str())?;
    if !is_audio_extension(ext) {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_AUDIO_BYTES as u64 {
        return None;
    }
    Some(path)
}

/// Transcribe an existing local audio file using `bin` (defaults to `superwhisper` on `PATH`).
pub async fn transcribe_file(bin: Option<&Path>, path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read audio file {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular audio file.", path.display()));
    }
    if meta.len() == 0 {
        return Err("voice note was empty".into());
    }
    if meta.len() > MAX_AUDIO_BYTES as u64 {
        return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    if !is_audio_extension(ext) {
        return Err(format!("unsupported audio file type `.{ext}` (expected ogg, opus, mp3, m4a, wav, webm, aac, or flac)"));
    }
    run_transcriber(bin, path).await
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
    run_transcriber(bin, &path).await
}

fn strip_audio_data_url_prefix(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
        && meta.to_ascii_lowercase().ends_with(";base64")
    {
        return payload;
    }
    trimmed
}

/// Decode a standard base64 string (with optional `data:audio/...;base64,` prefix) into bytes,
/// rejecting payloads above `max_bytes` and any trailing non-whitespace bytes after padding.
pub fn decode_base64_bounded(input: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let payload = strip_audio_data_url_prefix(input);
    let mut out = Vec::with_capacity((payload.len() / 4).saturating_mul(3).min(max_bytes));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;
    let mut ended = false;
    for b in payload.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if ended {
            return Err("invalid base64 audio payload".into());
        }
        if b == b'=' {
            pad += 1;
            quad[qlen] = 0;
            qlen += 1;
        } else {
            if pad > 0 {
                return Err("invalid base64 audio payload".into());
            }
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return Err("invalid base64 audio payload".into()),
            };
            quad[qlen] = val;
            qlen += 1;
        }
        if qlen == 4 {
            let n = (u32::from(quad[0]) << 18)
                | (u32::from(quad[1]) << 12)
                | (u32::from(quad[2]) << 6)
                | u32::from(quad[3]);
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => return Err("invalid base64 audio payload".into()),
            };
            if out.len().saturating_add(emit) > max_bytes {
                return Err(format!("voice note is larger than {} MiB", max_bytes / (1024 * 1024)));
            }
            out.push(((n >> 16) & 0xff) as u8);
            if emit >= 2 {
                out.push(((n >> 8) & 0xff) as u8);
            }
            if emit == 3 {
                out.push((n & 0xff) as u8);
            }
            qlen = 0;
            if pad > 0 {
                ended = true;
            }
        }
    }
    if qlen != 0 {
        return Err("invalid base64 audio payload".into());
    }
    Ok(out)
}

async fn run_transcriber(bin: Option<&Path>, path: &Path) -> Result<String, String> {
    run_transcriber_with_timeout(bin, path, TRANSCRIBE_TIMEOUT).await
}

async fn run_transcriber_with_timeout(bin: Option<&Path>, path: &Path, timeout: Duration) -> Result<String, String> {
    // Compute the deadline BEFORE acquiring the global lock so concurrent callers
    // respect their own timeout instead of queuing for N * timeout.
    let deadline = tokio::time::Instant::now() + timeout;
    let _lock = tokio::time::timeout_at(
        deadline,
        TRANSCRIBE_LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock(),
    )
    .await
    .map_err(|_| "Voice note transcription timed out waiting for an earlier transcription to finish.".to_string())?;

    let program = bin.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("superwhisper"));
    let output = run_cmd_until(&program, &[OsStr::new("transcribe"), path.as_os_str()], deadline).await?;
    if !output.status.success() {
        return Err("Voice note could not be transcribed. Try again or send text instead.".into());
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let transcript = match parse_transcribe_stdout(&raw)? {
        TranscribeReply::Text(t) => t,
        TranscribeReply::Session(session_id) => poll_superwhisper_read(&program, session_id, deadline).await?,
    };
    if transcript.is_empty() {
        return Err("Voice note had no recognizable speech.".into());
    }
    Ok(transcript)
}

#[derive(Debug, PartialEq, Eq)]
enum TranscribeReply {
    Text(String),
    Session(u64),
}

async fn run_cmd_until(program: &Path, args: &[&OsStr], deadline: tokio::time::Instant) -> Result<std::process::Output, String> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err("Voice note transcription timed out. Send a shorter clip or text instead.".to_string());
    }
    let child = tokio::process::Command::new(program)
        .args(args)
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
    tokio::time::timeout(remaining, child.wait_with_output())
        .await
        .map_err(|_| "Voice note transcription timed out. Send a shorter clip or text instead.".to_string())?
        .map_err(|e| format!("audio transcriber failed: {e}"))
}

async fn poll_superwhisper_read(program: &Path, session_id: u64, deadline: tokio::time::Instant) -> Result<String, String> {
    loop {
        let output = run_cmd_until(program, &[OsStr::new("read")], deadline).await?;
        if output.status.success() {
            let raw = String::from_utf8_lossy(&output.stdout);
            if let Some(text) = parse_read_stdout(raw.trim(), session_id)? {
                return Ok(text);
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("Voice note transcription timed out. Send a shorter clip or text instead.".to_string());
        }
        tokio::time::sleep(POLL_INTERVAL.min(remaining)).await;
    }
}

fn parse_transcribe_stdout(raw: &str) -> Result<TranscribeReply, String> {
    if raw.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
    {
        if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
            return Err("Voice note could not be transcribed. Try again or send text instead.".into());
        }
        if let Some(t) = v.get("text").or_else(|| v.get("transcript")).and_then(|s| s.as_str()) {
            return Ok(TranscribeReply::Text(t.trim().to_string()));
        }
        if v.get("ok").and_then(|b| b.as_bool()) == Some(true)
            && let Some(sid) = v.get("session_id").and_then(|n| n.as_u64())
        {
            return Ok(TranscribeReply::Session(sid));
        }
        return Ok(TranscribeReply::Text(String::new()));
    }
    Ok(TranscribeReply::Text(raw.trim().to_string()))
}

fn parse_read_stdout(raw: &str, expected_session_id: u64) -> Result<Option<String>, String> {
    if raw.is_empty() || raw == "null" {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let Some(sid) = v.get("session_id").and_then(|n| n.as_u64()) else {
        return Ok(None);
    };
    if sid > expected_session_id {
        return Err("Voice note transcription was superseded by a newer superwhisper session. Try again.".into());
    }
    if sid < expected_session_id {
        return Ok(None);
    }
    if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
        return Err("Voice note could not be transcribed. Try again or send text instead.".into());
    }
    let Some(text) = v
        .get("text")
        .or_else(|| v.get("raw"))
        .or_else(|| v.get("transcript"))
        .and_then(|s| s.as_str())
    else {
        // Matching session_id is still in progress (text/raw/transcript absent or null).
        return Ok(None);
    };
    Ok(Some(text.trim().to_string()))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
    fn ext_detection_covers_voice_mimes_and_paths() {
        assert_eq!(ext_from_mime_or_path(Some("audio/ogg; codecs=opus"), None), "ogg");
        assert_eq!(ext_from_mime_or_path(Some("audio/mp4"), None), "m4a");
        assert_eq!(ext_from_mime_or_path(Some("audio/webm; codecs=opus"), None), "webm");
        assert_eq!(ext_from_mime_or_path(None, Some("voice/file_12.oga")), "ogg");
        assert_eq!(ext_from_mime_or_path(None, Some("audio/clip.mp3")), "mp3");
        assert_eq!(ext_from_mime_or_path(None, None), "ogg");
    }

    #[test]
    fn voice_prefix_and_control_words_parse_cleanly() {
        assert_eq!(strip_voice_prefix("[Voice note] Yes."), Some("Yes."));
        assert_eq!(strip_voice_prefix("[Voice note] check disk\nextra"), None);
        assert_eq!(strip_voice_prefix("plain text"), None);
        assert_eq!(parse_voice_control("Yes!"), Some("yes"));
        assert_eq!(parse_voice_control("  No. "), Some("no"));
        assert_eq!(parse_voice_control("Stop."), Some("stop"));
        // Spoken "always" must NEVER map to a control word / session-wide approval.
        assert_eq!(parse_voice_control("Always"), None);
        assert_eq!(parse_voice_control("What is my status?"), None);
    }

    #[test]
    fn detect_audio_path_handles_quotes_file_urls_relative_cwd_and_non_audio() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = dir.path().join("my note.ogg");
        let txt = dir.path().join("readme.txt");
        std::fs::write(&ogg, b"OggS").unwrap();
        std::fs::write(&txt, b"hi").unwrap();

        assert_eq!(detect_audio_path(&format!("'{}'", ogg.display())), Some(ogg.clone()));
        assert_eq!(detect_audio_path(&format!("file://{}", ogg.display().to_string().replace(' ', "%20"))), Some(ogg.clone()));
        assert_eq!(detect_audio_path_in("./my note.ogg", Some(dir.path())), Some(dir.path().join("./my note.ogg")));
        assert_eq!(detect_audio_path_in("my note.ogg", Some(dir.path())), None);
        assert_eq!(detect_audio_path(&txt.display().to_string()), None);
        assert_eq!(detect_audio_path("check /etc/hosts please"), None);
    }

    #[test]
    fn base64_decoder_round_trips_strips_data_url_and_rejects_trailing_garbage() {
        assert_eq!(decode_base64_bounded("T2dnUw==", 16).unwrap(), b"OggS");
        assert_eq!(decode_base64_bounded("T2dnUw== \r\n ", 16).unwrap(), b"OggS");
        assert_eq!(
            decode_base64_bounded("data:audio/ogg;codecs=opus;base64,T2dnUw==", 16).unwrap(),
            b"OggS"
        );
        assert!(decode_base64_bounded("T2dnUw==GARBAGE", 16).is_err());
        assert!(decode_base64_bounded("T2dnUw====", 16).is_err());
        assert!(decode_base64_bounded("T2dnUw==", 2).is_err());
        assert!(decode_base64_bounded("!!!", 16).is_err());
    }

    #[test]
    fn parse_transcribe_and_read_handle_sync_async_in_progress_and_newer_session() {
        assert_eq!(parse_transcribe_stdout("  hello world \n").unwrap(), TranscribeReply::Text("hello world".into()));
        assert_eq!(parse_transcribe_stdout(r#"{"text": "check disk usage"}"#).unwrap(), TranscribeReply::Text("check disk usage".into()));
        assert_eq!(parse_transcribe_stdout(r#"{"ok":true,"session_id":42}"#).unwrap(), TranscribeReply::Session(42));
        assert!(parse_transcribe_stdout(r#"{"error":"missing file"}"#).is_err());
        assert_eq!(parse_read_stdout("null", 42).unwrap(), None);
        assert_eq!(parse_read_stdout(r#"{"session_id":41,"text":"old"}"#, 42).unwrap(), None);
        // Matching session_id with null or absent text stays in progress (Ok(None)).
        assert_eq!(parse_read_stdout(r#"{"session_id":42,"text":null}"#, 42).unwrap(), None);
        assert_eq!(parse_read_stdout(r#"{"session_id":42}"#, 42).unwrap(), None);
        assert_eq!(parse_read_stdout(r#"{"session_id":42,"text":"what is my status?"}"#, 42).unwrap(), Some("what is my status?".into()));
        // Newer session_id (> expected) aborts immediately with an error.
        assert!(parse_read_stdout(r#"{"session_id":43,"text":"other"}"#, 42).is_err());
    }

    #[tokio::test]
    async fn async_session_id_polls_superwhisper_read_until_matching_session() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("polls");
        let bin = dir.path().join("superwhisper");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"transcribe\" ]; then\n  [ -s \"$2\" ] || exit 2\n  echo '{{\"ok\":true,\"session_id\":7}}'\n  exit 0\nfi\nif [ \"$1\" = \"read\" ]; then\n  if [ ! -f \"{}\" ]; then\n    touch \"{}\"\n    echo '{{\"session_id\":7,\"text\":null}}'\n  else\n    echo '{{\"session_id\":7,\"text\":\"check my calendar\"}}'\n  fi\n  exit 0\nfi\nexit 1\n",
            state.display(),
            state.display()
        );
        omakai_testkit::write_executable(&bin, &script);
        let text = transcribe_bytes(Some(&bin), b"OggSfakeopus", "ogg").await.unwrap();
        assert_eq!(text, "check my calendar");
    }

    #[tokio::test]
    async fn poll_superwhisper_read_fast_fails_when_newer_session_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("superwhisper");
        let script = "#!/bin/sh\nif [ \"$1\" = \"transcribe\" ]; then\n  echo '{\"ok\":true,\"session_id\":7}'\n  exit 0\nfi\nif [ \"$1\" = \"read\" ]; then\n  echo '{\"session_id\":8,\"text\":\"some other process\"}'\n  exit 0\nfi\nexit 1\n";
        omakai_testkit::write_executable(&bin, script);
        let started = std::time::Instant::now();
        let err = transcribe_bytes(Some(&bin), b"OggSfakeopus", "ogg").await.unwrap_err();
        assert!(err.contains("superseded"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3), "should fail immediately, took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn pre_lock_deadline_aborts_waiter_instead_of_queuing_unboundedly() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = dir.path().join("note.ogg");
        std::fs::write(&ogg, b"OggSfake").unwrap();
        let bin = dir.path().join("superwhisper");
        omakai_testkit::write_executable(&bin, "#!/bin/sh\necho ok\n");

        // Hold the global lock so a second caller must wait.
        let held = TRANSCRIBE_LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
        let started = std::time::Instant::now();
        let err = run_transcriber_with_timeout(Some(&bin), &ogg, Duration::from_millis(120)).await.unwrap_err();
        drop(held);
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2), "waiter did not honor pre-lock deadline: {:?}", started.elapsed());
    }
}
