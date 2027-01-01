//! Telegram Bot API transport using outbound long-polling (`getUpdates`).
//!
//! No open ports or webhooks needed. Strictly locked to a single numeric `chat_id` so
//! messages or button taps from any other user or chat are silently ignored.

use crate::multipart::Form;
use crate::{
    Channel, ChannelError, Inbound, MenuAction, MenuItem, Preview, ProgressUpdate, default_secret_message,
    format_text_menu, markdown, read_bounded, store, voice,
};
use async_trait::async_trait;
use omakai_proto::{AudioInput, Decision, ImageInput, SecretRequest};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Strip ASCII/Unicode control characters, zero-width marks, and bidi overrides/isolates
/// from an inline button label so `(host)` suffixes cannot be visually disguised.
pub(crate) fn strip_label_spoofing_chars(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect();
    cleaned.trim().to_string()
}

/// True when `trimmed` contains characters that cause URL parser differentials (`\`,
/// whitespace, or ASCII/Unicode control characters).
pub(crate) fn has_ambiguous_url_chars(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
}
const DEFAULT_BASE: &str = "https://api.telegram.org";
const LONG_POLL_SECS: u64 = 25;

pub type LiveOriginFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct Telegram {
    http: reqwest::Client,
    media_http: reqwest::Client,
    token: String,
    chat_id: i64,
    base: String,
    cursor_file: PathBuf,
    offset: Mutex<Option<i64>>,
    /// True once we have a saved cursor (or already skipped pre-existing backlog on first connect).
    primed: AtomicBool,
    /// Message id of the active browser preview card for the current turn, edited in place.
    preview_msg_id: Mutex<Option<i64>>,
    /// Message id of the active live turn progress card for the current segment, edited in place.
    progress_msg_id: Mutex<Option<i64>>,
    /// Optional speech-to-text executable override (for tests; defaults to `superwhisper`).
    transcriber: Option<PathBuf>,
    /// When true (`[voice] native_audio = true`), forward incoming voice/audio clips directly
    /// as OpenAI `input_audio` WAV attachments instead of transcribing with `superwhisper`.
    native_audio: bool,
    /// Exact canonical `https://host[:port]` origins allowed to open inside Telegram Mini App
    /// (`web_app`) buttons in private chats (`chat_id > 0`).
    mini_app_origins: BTreeSet<String>,
    /// Resolves the daemon's own live viewer origin (`https://host[:port]`) dynamically when set.
    live_origin: Option<LiveOriginFn>,
}

/// Where reading stopped, kept in the channel's `.cursor` file as JSON with the same
/// `offset` key the WhatsApp cursor uses.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    offset: Option<i64>,
}

/// The saved offset. A cursor written before the file became JSON is a bare number.
fn read_cursor(text: &str) -> Option<i64> {
    match serde_json::from_str::<Cursor>(text) {
        Ok(cursor) => cursor.offset,
        Err(_) => text.trim().parse().ok(),
    }
}

impl Telegram {
    pub fn new(token: String, chat_id: i64, base_url: &str, cursor_file: PathBuf) -> Self {
        let base = if base_url.trim().is_empty() { DEFAULT_BASE } else { base_url.trim() }.trim_end_matches('/').to_string();
        let offset = std::fs::read_to_string(&cursor_file).ok().and_then(|text| read_cursor(&text));
        let primed = offset.is_some();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(LONG_POLL_SECS + 15))
            .build()
            .unwrap_or_default();
        let media_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            http,
            media_http,
            token,
            chat_id,
            base,
            cursor_file,
            offset: Mutex::new(offset),
            primed: AtomicBool::new(primed),
            preview_msg_id: Mutex::new(None),
            progress_msg_id: Mutex::new(None),
            transcriber: None,
            native_audio: false,
            mini_app_origins: BTreeSet::new(),
            live_origin: None,
        }
    }

    /// Override the speech-to-text binary used for incoming voice/audio messages (for tests).
    pub fn with_transcriber(mut self, bin: PathBuf) -> Self {
        self.transcriber = Some(bin);
        self
    }

    /// Forward incoming voice/audio messages directly as native `input_audio` WAV clips
    /// instead of transcribing them locally with `superwhisper`.
    pub fn with_native_audio(mut self, enabled: bool) -> Self {
        self.native_audio = enabled;
        self
    }

    /// Configure exact `https://host[:port]` origins allowed to open inside Telegram Mini App
    /// (`web_app`) buttons in private chats (`chat_id > 0`). Invalid entries are ignored.
    pub fn with_mini_app_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for raw in origins {
            if let Ok(canonical) = store::parse_mini_app_origin(raw.as_ref()) {
                self.mini_app_origins.insert(canonical);
            }
        }
        self
    }

    /// Register a lookup returning the daemon's own canonical live viewer origin (`https://host[:port]`).
    pub fn with_live_origin(mut self, live_origin: LiveOriginFn) -> Self {
        self.live_origin = Some(live_origin);
        self
    }

    /// Central classifier for every Telegram inline link button (`send_preview`, `send_secret_card`,
    /// and `send_menu`). Rejects non-HTTPS, credential-bearing, or parser-ambiguous URLs; emits
    /// `"web_app"` only in private chats (`chat_id > 0`) for `{own_live_origin} ∪ mini_app_origins`
    /// (failing closed to `"url"` when `live_origin` is unset), and emits canonical WHATWG URLs.
    /// External (`!daemon_viewer`) cross-origin buttons always carry their host suffix in the label.
    pub(crate) fn classify_url_button(
        &self,
        label: &str,
        raw_url: &str,
        daemon_viewer: bool,
    ) -> Option<serde_json::Value> {
        let trimmed = raw_url.trim();
        if has_ambiguous_url_chars(trimmed) {
            return None;
        }
        let parsed = reqwest::Url::parse(trimmed).ok()?;
        let url_origin = store::canonical_https_origin(&parsed)?;
        let host_display = url_origin.strip_prefix("https://").unwrap_or(&url_origin);

        let own_live = self.live_origin.as_ref().and_then(|f| f());
        let in_own_live = match &own_live {
            Some(own) => own == &url_origin,
            None => false,
        };
        let allow_mini_app = self.chat_id > 0 && (in_own_live || self.mini_app_origins.contains(&url_origin));
        let clean_label = strip_label_spoofing_chars(label);
        let display_label = if !daemon_viewer && !in_own_live {
            let suffix = format!("({host_display})");
            if clean_label.ends_with(&suffix) {
                clean_label
            } else {
                format!("{clean_label} {suffix}")
            }
        } else {
            clean_label
        };

        let canonical_url = parsed.as_str();
        if allow_mini_app {
            Some(json!({ "text": display_label, "web_app": { "url": canonical_url } }))
        } else {
            Some(json!({ "text": display_label, "url": canonical_url }))
        }
    }

    /// Fetch an incoming Telegram voice note or audio clip via `getFile` + `/file/bot<token>/<path>`.
    async fn fetch_voice(&self, audio: &TgAudio) -> Result<(Vec<u8>, &'static str), String> {
        if let Some(sz) = audio.file_size
            && sz as usize > voice::MAX_AUDIO_BYTES
        {
            return Err(format!("Voice note is larger than {} MiB.", voice::MAX_AUDIO_BYTES / (1024 * 1024)));
        }
        let resp = self
            .http
            .post(self.url("getFile"))
            .json(&json!({ "file_id": audio.file_id }))
            .send()
            .await
            .map_err(|e| {
                tracing::warn!("could not reach Telegram getFile for voice note: {}", sanitize_err(&e, &self.token));
                "Could not download that voice note from Telegram. Try again or send text instead.".to_string()
            })?;
        if !resp.status().is_success() {
            tracing::warn!(status = %resp.status(), "Telegram refused voice note lookup");
            return Err("Could not download that voice note from Telegram. Try again or send text instead.".into());
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| {
            tracing::warn!("could not read Telegram file info for voice note: {}", sanitize_err(&e, &self.token));
            "Could not download that voice note from Telegram. Try again or send text instead.".to_string()
        })?;
        let Some(file_path) = body
            .pointer("/result/file_path")
            .and_then(|v| v.as_str())
            .filter(|s| is_safe_telegram_file_path(s))
        else {
            return Err("Telegram returned an invalid file path for the voice note.".into());
        };
        let download_url = format!("{}/file/bot{}/{file_path}", self.base, self.token);
        let dl = self.media_http.get(download_url).send().await.map_err(|e| {
            tracing::warn!("could not download Telegram voice note: {}", sanitize_err(&e, &self.token));
            "Could not download that voice note from Telegram. Try again or send text instead.".to_string()
        })?;
        if !dl.status().is_success() {
            tracing::warn!(status = %dl.status(), "Telegram refused voice note download");
            return Err("Could not download that voice note from Telegram. Try again or send text instead.".into());
        }
        let bytes = voice::read_bounded_bytes(dl).await.map_err(|why| {
            tracing::warn!("could not read Telegram voice note body: {why}");
            if why.contains("larger than") || why.contains("empty") {
                why
            } else {
                "Could not download that voice note from Telegram. Try again or send text instead.".to_string()
            }
        })?;
        let ext = voice::ext_from_mime_or_path(audio.mime_type.as_deref(), Some(file_path));
        Ok((bytes, ext))
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base, self.token)
    }

    fn current_offset(&self) -> Option<i64> {
        *self.offset.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save_offset(&self, next: i64) {
        let mut guard = self.offset.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_some_and(|cur| next <= cur) {
            return;
        }
        *guard = Some(next);
        drop(guard);
        if let Some(dir) = self.cursor_file.parent()
            && let Ok(text) = serde_json::to_string(&Cursor { offset: Some(next) })
            && let Err(e) = store::write_private_atomic(dir, &self.cursor_file, &text)
        {
            tracing::warn!("could not save telegram cursor {}: {e:#}", self.cursor_file.display());
        }
    }

    fn authorized(&self, chat_id: i64, from_id: Option<i64>) -> bool {
        if chat_id != self.chat_id {
            return false;
        }
        // For direct user chats (positive chat_id), also verify the sender id matches.
        if self.chat_id > 0 && from_id.is_some_and(|uid| uid != self.chat_id) {
            return false;
        }
        true
    }

    fn bot_user_id(&self) -> Option<i64> {
        self.token
            .split_once(':')
            .and_then(|(id, _)| id.parse::<i64>().ok())
            .filter(|&id| id > 0)
    }

    fn trusted_reply_context(&self, msg: &TgMessage) -> Option<String> {
        if msg.external_reply.is_some() {
            return None;
        }
        let reply = msg.reply_to_message.as_deref()?;
        if reply.forward_origin.is_some()
            || reply.forward_date.is_some()
            || reply.via_bot.is_some()
            || reply.sender_chat.is_some()
        {
            return None;
        }
        if let Some(rc) = &reply.chat
            && rc.id != msg.chat.id
        {
            return None;
        }
        let user = reply.from.as_ref()?;
        let trusted_sender = if user.is_bot {
            self.bot_user_id() == Some(user.id)
        } else {
            self.authorized(msg.chat.id, Some(user.id))
        };
        if !trusted_sender {
            return None;
        }
        let raw = reply
            .text
            .as_deref()
            .or(reply.caption.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        sanitize_reply_context(raw)
    }

    async fn answer_callback(&self, callback_id: &str) {
        let _ = self
            .http
            .post(self.url("answerCallbackQuery"))
            .json(&json!({ "callback_query_id": callback_id }))
            .send()
            .await;
    }

    async fn clear_keyboard(&self, chat_id: i64, message_id: i64) {
        let _ = self
            .http
            .post(self.url("editMessageReplyMarkup"))
            .json(&json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "reply_markup": { "inline_keyboard": [] }
            }))
            .send()
            .await;
    }

    /// On a fresh channel with no saved cursor, discard pre-existing updates (`offset: -1`,
    /// `timeout: 0`) so messages sent before `channel add` never replay on first connect.
    async fn skip_initial_backlog(&self) -> Result<(), ChannelError> {
        let resp = self
            .http
            .post(self.url("getUpdates"))
            .json(&json!({
                "offset": -1,
                "timeout": 0,
                "allowed_updates": ["message", "callback_query"],
            }))
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot read Telegram reply: {}", sanitize_err(&e, &self.token))))?;
        if !status.is_success() {
            return Err(Self::classify_http(status, &text));
        }
        let parsed: UpdatesResponse = serde_json::from_str(&text)
            .map_err(|e| ChannelError::Temporary(format!("unexpected Telegram response: {e}")))?;
        if !parsed.ok {
            if parsed.error_code == Some(401) {
                return Err(ChannelError::Unauthorized(
                    "Telegram rejected the bot token. Check it with @BotFather and re-add the channel.".into(),
                ));
            }
            return Err(ChannelError::Temporary(
                parsed.description.unwrap_or_else(|| "Telegram API returned ok=false".into()),
            ));
        }
        if let Some(last) = parsed.result.iter().map(|u| u.update_id).max() {
            self.save_offset(last.saturating_add(1));
        }
        self.primed.store(true, Ordering::Release);
        Ok(())
    }

    async fn post_message(&self, payload: &serde_json::Value) -> Result<(StatusCode, String), ChannelError> {
        let resp = self
            .http
            .post(self.url("sendMessage"))
            .json(payload)
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        let body = if status.is_success() { String::new() } else { resp.text().await.unwrap_or_default() };
        Ok((status, body))
    }

    async fn post_json_bounded(&self, method: &str, payload: &serde_json::Value) -> Result<(StatusCode, String), ChannelError> {
        const MAX_API_REPLY_BYTES: usize = 64 * 1024;
        let mut resp = self
            .http
            .post(self.url(method))
            .json(payload)
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot read Telegram reply: {}", sanitize_err(&e, &self.token))))?
        {
            let take = MAX_API_REPLY_BYTES.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..chunk.len().min(take)]);
            if buf.len() >= MAX_API_REPLY_BYTES {
                break;
            }
        }
        Ok((status, String::from_utf8_lossy(&buf).into_owned()))
    }

    fn classify_http_sanitized(&self, status: StatusCode, body: &str) -> ChannelError {
        let clean = if self.token.is_empty() {
            body.to_string()
        } else {
            body.replace(&self.token, "<redacted>")
        };
        Self::classify_http(status, &clean)
    }

    fn classify_http(status: StatusCode, body: &str) -> ChannelError {
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return ChannelError::Unauthorized(
                "Telegram rejected the bot token. Check it with @BotFather and re-add the channel.".into(),
            );
        }
        let detail = serde_json::from_str::<ApiError>(body)
            .ok()
            .and_then(|e| e.description)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        ChannelError::Temporary(format!("Telegram returned {detail}"))
    }

    async fn download_image(&self, file_id: &str) -> Result<ImageInput, String> {
        let resp = self
            .http
            .post(self.url("getFile"))
            .json(&json!({ "file_id": file_id }))
            .send()
            .await
            .map_err(|e| format!("cannot reach Telegram getFile: {}", sanitize_err(&e, &self.token)))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("cannot read Telegram getFile reply: {}", sanitize_err(&e, &self.token)))?;
        if !status.is_success() {
            return Err(format!("Telegram getFile returned HTTP {}", status.as_u16()));
        }
        let parsed: GetFileResponse =
            serde_json::from_str(&text).map_err(|e| format!("unexpected Telegram getFile response: {e}"))?;
        let file_path = parsed
            .result
            .and_then(|r| r.file_path)
            .filter(|p| is_safe_telegram_file_path(p))
            .ok_or_else(|| "Telegram did not return a valid file path".to_string())?;
        let url = format!("{}/file/bot{}/{file_path}", self.base, self.token);
        let file_resp = self
            .media_http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("cannot download Telegram image: {}", sanitize_err(&e, &self.token)))?;
        if !file_resp.status().is_success() {
            return Err(format!("Telegram file download returned HTTP {}", file_resp.status().as_u16()));
        }
        let bytes = read_bounded(file_resp, omakai_core::image::MAX_IMAGE_BYTES).await?;
        let part = omakai_core::image::load_image_bytes(&bytes).map_err(|e| format!("{e:#}"))?;
        Ok(ImageInput { path: None, data_base64: Some(part.data_base64), mime: Some(part.mime) })
    }

    async fn download_audio(&self, file_id: &str) -> Result<AudioInput, String> {
        let resp = self
            .http
            .post(self.url("getFile"))
            .json(&json!({ "file_id": file_id }))
            .send()
            .await
            .map_err(|e| format!("cannot reach Telegram getFile: {}", sanitize_err(&e, &self.token)))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("cannot read Telegram getFile reply: {}", sanitize_err(&e, &self.token)))?;
        if !status.is_success() {
            return Err(format!("Telegram getFile returned HTTP {}", status.as_u16()));
        }
        let parsed: GetFileResponse =
            serde_json::from_str(&text).map_err(|e| format!("unexpected Telegram getFile response: {e}"))?;
        let file_path = parsed
            .result
            .and_then(|r| r.file_path)
            .filter(|p| is_safe_telegram_file_path(p))
            .ok_or_else(|| "Telegram did not return a valid file path".to_string())?;
        let url = format!("{}/file/bot{}/{file_path}", self.base, self.token);
        let file_resp = self
            .media_http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("cannot download Telegram audio: {}", sanitize_err(&e, &self.token)))?;
        if !file_resp.status().is_success() {
            return Err(format!("Telegram audio download returned HTTP {}", file_resp.status().as_u16()));
        }
        let bytes = read_bounded(file_resp, omakai_core::audio::MAX_AUDIO_BYTES).await?;
        let part = tokio::task::spawn_blocking(move || omakai_core::audio::load_audio_bytes(&bytes))
            .await
            .map_err(|e| format!("audio processing task failed: {e}"))?
            .map_err(|e| format!("{e:#}"))?;
        Ok(AudioInput { path: None, data_base64: Some(part.data_base64), format: Some(part.format) })
    }
}

fn is_safe_telegram_file_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains("..")
        && !path.contains("://")
        && !path.contains('?')
        && !path.contains('#')
        && !path.contains('\\')
}

fn pick_telegram_image_id(msg: &TgMessage) -> Option<String> {
    if let Some(photos) = &msg.photo
        && !photos.is_empty()
    {
        let cap = omakai_core::image::MAX_IMAGE_BYTES as u64;
        if let Some(best) = photos
            .iter()
            .filter(|p| p.file_size.is_none_or(|sz| sz <= cap))
            .max_by_key(|p| p.file_size.unwrap_or(0))
        {
            return Some(best.file_id.clone());
        }
        return photos.last().map(|p| p.file_id.clone());
    }
    if let Some(doc) = &msg.document
        && let Some(mime) = doc.mime_type.as_deref()
        && mime.starts_with("image/")
        && !mime.eq_ignore_ascii_case("image/svg+xml")
        && doc.file_size.is_none_or(|sz| sz <= omakai_core::image::MAX_IMAGE_BYTES as u64)
    {
        return Some(doc.file_id.clone());
    }
    None
}
#[derive(Deserialize)]
struct GetFileResponse {
    #[serde(default)]
    result: Option<TgFile>,
}

#[derive(Deserialize)]
struct TgFile {
    file_path: Option<String>,
}

#[derive(Deserialize)]
struct TgPhotoSize {
    file_id: String,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct TgDocument {
    file_id: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct ApiError {
    description: Option<String>,
}

#[derive(Deserialize)]
struct UpdatesResponse {
    ok: bool,
    #[serde(default)]
    result: Vec<Update>,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<TgMessage>,
    callback_query: Option<TgCallback>,
}

const MAX_REPLY_CONTEXT_CHARS: usize = 1200;

fn sanitize_reply_context(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped = match trimmed.char_indices().nth(MAX_REPLY_CONTEXT_CHARS) {
        Some((idx, _)) => format!("{}…", trimmed[..idx].trim_end()),
        None => trimmed.to_string(),
    };
    let mut clean = capped.replace("[Replying to earlier message:", "(Replying to earlier message:");
    while clean.contains("\n]\n") {
        clean = clean.replace("\n]\n", "\n ]\n");
    }
    if clean == "]" {
        clean = " ]".to_string();
    } else if let Some(prefix) = clean.strip_suffix("\n]") {
        clean = format!("{prefix}\n ]");
    }
    Some(clean)
}

#[derive(Deserialize)]
struct TgMessage {
    chat: TgChat,
    from: Option<TgUser>,
    text: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    photo: Option<Vec<TgPhotoSize>>,
    #[serde(default)]
    document: Option<TgDocument>,
    #[serde(default)]
    voice: Option<TgAudio>,
    #[serde(default)]
    audio: Option<TgAudio>,
    #[serde(default)]
    reply_to_message: Option<Box<TgReplyMessage>>,
    #[serde(default)]
    external_reply: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TgReplyMessage {
    chat: Option<TgChat>,
    from: Option<TgUser>,
    text: Option<String>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    forward_origin: Option<serde_json::Value>,
    #[serde(default)]
    forward_date: Option<i64>,
    #[serde(default)]
    via_bot: Option<serde_json::Value>,
    #[serde(default)]
    sender_chat: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct TgAudio {
    file_id: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct TgCallback {
    id: String,
    from: TgUser,
    message: Option<TgCallbackMessage>,
    data: Option<String>,
}

#[derive(Deserialize)]
struct TgCallbackMessage {
    chat: TgChat,
    #[serde(default)]
    message_id: Option<i64>,
}

#[derive(Deserialize)]
struct TgChat {
    id: i64,
}

#[derive(Deserialize)]
struct TgUser {
    id: i64,
    #[serde(default)]
    is_bot: bool,
}

#[async_trait]
impl Channel for Telegram {
    async fn receive(&self) -> Result<Vec<Inbound>, ChannelError> {
        if !self.primed.load(Ordering::Acquire) {
            self.skip_initial_backlog().await?;
        }
        let mut body = json!({
            "timeout": LONG_POLL_SECS,
            "allowed_updates": ["message", "callback_query"],
        });
        if let Some(offset) = self.current_offset() {
            body["offset"] = json!(offset);
        }
        let resp = self
            .http
            .post(self.url("getUpdates"))
            .json(&body)
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot read Telegram reply: {}", sanitize_err(&e, &self.token))))?;
        if !status.is_success() {
            return Err(Self::classify_http(status, &text));
        }
        let parsed: UpdatesResponse = serde_json::from_str(&text)
            .map_err(|e| ChannelError::Temporary(format!("unexpected Telegram response: {e}")))?;
        if !parsed.ok {
            if parsed.error_code == Some(401) {
                return Err(ChannelError::Unauthorized(
                    "Telegram rejected the bot token. Check it with @BotFather and re-add the channel.".into(),
                ));
            }
            return Err(ChannelError::Temporary(
                parsed.description.unwrap_or_else(|| "Telegram API returned ok=false".into()),
            ));
        }

        let mut inbound = Vec::new();
        let mut max_id: Option<i64> = None;
        for upd in parsed.result {
            max_id = Some(max_id.map_or(upd.update_id, |m| m.max(upd.update_id)));
            if let Some(msg) = upd.message {
                let from_id = msg.from.as_ref().map(|u| u.id);
                if !self.authorized(msg.chat.id, from_id) {
                    tracing::debug!(chat_id = msg.chat.id, "ignoring Telegram message from unauthorized chat");
                    continue;
                }
                let reply_ctx = self.trusted_reply_context(&msg);
                if let Some(text) = msg.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                    inbound.push(Inbound::text(text).with_reply_context(reply_ctx));
                } else if let Some(file_id) = pick_telegram_image_id(&msg) {
                    let caption = msg.caption.map(|c| c.trim().to_string()).unwrap_or_default();
                    match self.download_image(&file_id).await {
                        Ok(image) => inbound.push(Inbound::with_images(caption, vec![image]).with_reply_context(reply_ctx)),
                        Err(why) => {
                            tracing::warn!(chat_id = msg.chat.id, "could not download Telegram image: {why}");
                            let _ = self
                                .send("Could not read that image. Send a PNG, JPEG, WebP, or GIF under 10 MiB.")
                                .await;
                        }
                    }
                } else if let Some(audio) = msg.voice.or(msg.audio) {
                    if self.native_audio {
                        if audio.file_size.is_some_and(|sz| sz > omakai_core::audio::MAX_AUDIO_BYTES as u64) {
                            let _ = self.send("That audio clip is too large (limit is 25 MiB).").await;
                        } else {
                            let caption = msg.caption.as_deref().map(str::trim).unwrap_or_default().to_string();
                            match self.download_audio(&audio.file_id).await {
                                Ok(clip) => inbound.push(Inbound::with_audio(caption, vec![clip]).with_reply_context(reply_ctx)),
                                Err(why) => {
                                    tracing::warn!(chat_id = msg.chat.id, "could not download Telegram audio: {why}");
                                    let _ = self
                                        .send("Could not read that audio clip. Send a WAV, OGG/Opus, MP3, or M4A clip under 25 MiB.")
                                        .await;
                                }
                            }
                        }
                    } else {
                        match self.fetch_voice(&audio).await {
                            Ok((bytes, ext)) => match voice::transcribe_bytes(self.transcriber.as_deref(), &bytes, ext).await {
                                Ok(transcript) => inbound.push(
                                    Inbound::voice(voice::format_voice_inbound(&transcript, msg.caption.as_deref()))
                                        .with_reply_context(reply_ctx),
                                ),
                                Err(why) => {
                                    let _ = self.send(&why).await;
                                }
                            },
                            Err(why) => {
                                let _ = self.send(&why).await;
                            }
                        }
                    }
                }
            } else if let Some(cb) = upd.callback_query {
                let chat_id = cb.message.as_ref().map(|m| m.chat.id).unwrap_or(cb.from.id);
                if !self.authorized(chat_id, Some(cb.from.id)) {
                    tracing::debug!(chat_id, user_id = cb.from.id, "ignoring Telegram callback from unauthorized user");
                    continue;
                }
                self.answer_callback(&cb.id).await;
                if let Some(parsed) = cb.data.as_deref().and_then(parse_approval_callback) {
                    if let Some(msg_id) = cb.message.as_ref().and_then(|m| m.message_id) {
                        self.clear_keyboard(chat_id, msg_id).await;
                    }
                    inbound.push(Inbound {
                        text: String::new(),
                        images: Vec::new(),
                        audio: Vec::new(),
                        tainted: false,
                        approval_reply: Some(parsed),
                        menu_command: None,
                        reply_context: None,
                    });
                } else if let Some(cmd) = cb.data.as_deref().and_then(parse_menu_callback) {
                    inbound.push(Inbound {
                        text: String::new(),
                        images: Vec::new(),
                        audio: Vec::new(),
                        tainted: false,
                        approval_reply: None,
                        menu_command: Some(cmd),
                        reply_context: None,
                    });
                }
            }
        }
        if let Some(last) = max_id {
            self.save_offset(last.saturating_add(1));
        }
        Ok(inbound)
    }

    async fn send(&self, text: &str) -> Result<(), ChannelError> {
        let html = to_telegram_html(text);
        let payload = json!({
            "chat_id": self.chat_id,
            "text": html,
            "parse_mode": "HTML",
        });
        let (status, body) = self.post_message(&payload).await?;
        if status.is_success() {
            return Ok(());
        }
        // If Telegram ever rejects formatted entities, retry once as plain text so a reply is not lost.
        if status == StatusCode::BAD_REQUEST {
            let plain = json!({ "chat_id": self.chat_id, "text": text });
            let (fallback_status, fallback_body) = self.post_message(&plain).await?;
            if fallback_status.is_success() {
                return Ok(());
            }
            return Err(Self::classify_http(fallback_status, &fallback_body));
        }
        Err(Self::classify_http(status, &body))
    }

    async fn send_approval(&self, approval_id: &str, text: &str) -> Result<(), ChannelError> {
        self.send_approval_with_options(approval_id, text, true).await
    }

    async fn send_approval_with_options(
        &self,
        approval_id: &str,
        text: &str,
        allows_always: bool,
    ) -> Result<(), ChannelError> {
        let buttons = if allows_always {
            json!([
                { "text": "Allow", "callback_data": format!("a:{approval_id}") },
                { "text": "Always", "callback_data": format!("s:{approval_id}") },
                { "text": "Deny", "callback_data": format!("d:{approval_id}") }
            ])
        } else {
            json!([
                { "text": "Allow", "callback_data": format!("a:{approval_id}") },
                { "text": "Deny", "callback_data": format!("d:{approval_id}") }
            ])
        };
        let reply_markup = json!({
            "inline_keyboard": [buttons]
        });
        // No `parse_mode`: the text holds the command being approved, and the person must
        // read exactly what will run. Converted, a `*`, a `_` or a line with `|` in the
        // command would be shown as something else.
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "link_preview_options": { "is_disabled": true },
            "reply_markup": reply_markup,
        });
        let (status, body) = self.post_message(&payload).await?;
        if status.is_success() {
            return Ok(());
        }
        Err(Self::classify_http(status, &body))
    }

    fn supports_progress(&self) -> bool {
        true
    }

    async fn send_progress(&self, text: &str, mode: ProgressUpdate) -> Result<(), ChannelError> {
        let clamped = clamp_progress_chars(text, 3800);
        let seals = matches!(mode, ProgressUpdate::SealOpen | ProgressUpdate::OpenAndSeal);
        if clamped.trim().is_empty() {
            if seals {
                *self.progress_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            return Ok(());
        }
        let existing_id = {
            let mut guard = self.progress_msg_id.lock().unwrap_or_else(|p| p.into_inner());
            if seals { guard.take() } else { *guard }
        };

        // Plain text (no `parse_mode`), like `send_approval_with_options`, so `*`, `_`, `<id>`,
        // and `[x](url)` in commands arrive verbatim and never trigger 400 entity fallback retries.
        if let Some(msg_id) = existing_id {
            let edit_payload = json!({
                "chat_id": self.chat_id,
                "message_id": msg_id,
                "text": clamped,
                "link_preview_options": { "is_disabled": true },
            });
            let (status, body) = self.post_json_bounded("editMessageText", &edit_payload).await?;
            if status.is_success() || (status == StatusCode::BAD_REQUEST && is_not_modified_error(&body)) {
                return Ok(());
            }
            if status == StatusCode::BAD_REQUEST && is_missing_edit_target_error(&body) {
                *self.progress_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
                if mode == ProgressUpdate::SealOpen {
                    return Ok(());
                }
            } else {
                return Err(self.classify_http_sanitized(status, &body));
            }
        } else if mode == ProgressUpdate::SealOpen {
            return Ok(());
        }

        let send_payload = json!({
            "chat_id": self.chat_id,
            "text": clamped,
            "disable_notification": true,
            "link_preview_options": { "is_disabled": true },
        });
        let (status, body) = self.post_json_bounded("sendMessage", &send_payload).await?;
        if status.is_success() {
            if mode == ProgressUpdate::Live
                && let Some(id) = parse_sent_message_id(&body)
            {
                *self.progress_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(id);
            }
            return Ok(());
        }
        Err(self.classify_http_sanitized(status, &body))
    }

    fn begin_turn(&self) {
        *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.progress_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    async fn send_preview(&self, preview: &Preview) -> Result<(), ChannelError> {
        // Telegram takes 1024 characters under a picture.
        let caption: String = preview.caption().chars().take(1000).collect();
        // Telegram only offers the live "Open browser" button when a valid HTTPS live URL
        // (e.g. from `omakaid --tailscale`) is configured; plain HTTP / unconfigured skips it.
        let markup = preview
            .live_url
            .as_deref()
            .and_then(|url| self.classify_url_button("Open browser", url, true))
            .map(|button| {
                json!({
                    "inline_keyboard": [[button]]
                })
                .to_string()
            });

        // Update the existing browser preview card in place so each turn keeps one clean card.
        let existing_id = *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(msg_id) = existing_id {
            let media = json!({
                "type": "photo",
                "media": "attach://photo",
                "caption": caption,
            })
            .to_string();
            let mut form = Form::new()
                .text("chat_id", &self.chat_id.to_string())
                .text("message_id", &msg_id.to_string())
                .text("media", &media);
            if let Some(ref m) = markup {
                form = form.text("reply_markup", m);
            }
            let (content_type, body) = form.file("photo", "page.jpg", "image/jpeg", &preview.jpeg).finish();
            let resp = self
                .http
                .post(self.url("editMessageMedia"))
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(body)
                .send()
                .await
                .map_err(|e| {
                    ChannelError::Temporary(format!(
                        "cannot reach Telegram: {}",
                        sanitize_err(&e, &self.token)
                    ))
                })?;
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            let err_body = resp.text().await.unwrap_or_default();
            if err_body.contains("message is not modified") {
                return Ok(());
            }
            // The answer's text is not logged: it could repeat what was sent, link included.
            tracing::debug!("Telegram editMessageMedia failed ({status}); sending a fresh preview card");
            *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }

        let mut form = Form::new()
            .text("chat_id", &self.chat_id.to_string())
            .text("caption", &caption);
        if let Some(ref m) = markup {
            form = form.text("reply_markup", m);
        }
        let (content_type, body) = form.file("photo", "page.jpg", "image/jpeg", &preview.jpeg).finish();
        let resp = self
            .http
            .post(self.url("sendPhoto"))
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                ChannelError::Temporary(format!(
                    "cannot reach Telegram: {}",
                    sanitize_err(&e, &self.token)
                ))
            })?;
        let status = resp.status();
        let resp_body = resp.text().await.unwrap_or_default();
        if status.is_success() {
            if let Some(id) = parse_sent_message_id(&resp_body) {
                *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(id);
            }
            return Ok(());
        }
        // If Telegram rejects a web_app button (for example an invalid Mini App URL), retry once
        // as a plain preview photo without the button so the screenshot still arrives.
        if status == StatusCode::BAD_REQUEST && markup.is_some() {
            tracing::warn!("Telegram did not take the picture with its Open browser button ({status}); sending it without the button");
            let (ct, b) = Form::new()
                .text("chat_id", &self.chat_id.to_string())
                .text("caption", &caption)
                .file("photo", "page.jpg", "image/jpeg", &preview.jpeg)
                .finish();
            let retry = self
                .http
                .post(self.url("sendPhoto"))
                .header(reqwest::header::CONTENT_TYPE, ct)
                .body(b)
                .send()
                .await
                .map_err(|e| {
                    ChannelError::Temporary(format!(
                        "cannot reach Telegram: {}",
                        sanitize_err(&e, &self.token)
                    ))
                })?;
            let retry_status = retry.status();
            let retry_body = retry.text().await.unwrap_or_default();
            if retry_status.is_success() {
                if let Some(id) = parse_sent_message_id(&retry_body) {
                    *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(id);
                }
                return Ok(());
            }
            return Err(Self::classify_http(retry_status, &retry_body));
        }
        Err(Self::classify_http(status, &resp_body))
    }

    async fn send_secret_card(&self, request: &SecretRequest, url: Option<&str>) -> Result<(), ChannelError> {
        let Some((https_url, button)) = url.and_then(|u| {
            self.classify_url_button("Enter credentials", u, true)
                .map(|btn| (u.trim(), btn))
        }) else {
            return self.send(&default_secret_message(request, url)).await;
        };
        let text = format!(
            "Secure Store\n{}\nTap Enter credentials below to submit privately to your local vault. Never type passwords in chat.",
            request.prompt
        );
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "link_preview_options": { "is_disabled": true },
            "reply_markup": {
                "inline_keyboard": [[button]]
            }
        });
        let (status, body) = self.post_message(&payload).await?;
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::BAD_REQUEST {
            tracing::warn!("Telegram rejected Secure Store Mini App button ({status}); falling back to plain link");
            let plain = json!({
                "chat_id": self.chat_id,
                "text": default_secret_message(request, Some(https_url)),
                "link_preview_options": { "is_disabled": true },
            });
            let (fallback_status, fallback_body) = self.post_message(&plain).await?;
            if fallback_status.is_success() {
                return Ok(());
            }
            return Err(Self::classify_http(fallback_status, &fallback_body));
        }
        Err(Self::classify_http(status, &body))
    }

    async fn send_menu(&self, text: &str, items: &[MenuItem]) -> Result<(), ChannelError> {
        let mut rows = Vec::new();
        for item in items {
            match &item.action {
                MenuAction::Command(cmd) => {
                    let data = format!("cmd:{cmd}");
                    if data.len() <= 64 {
                        rows.push(vec![json!({ "text": item.label, "callback_data": data })]);
                    }
                }
                MenuAction::OpenUrl(url) => {
                    if let Some(btn) = self.classify_url_button(&item.label, url, true) {
                        rows.push(vec![btn]);
                    }
                }
                MenuAction::ExternalUrl(url) => {
                    if let Some(btn) = self.classify_url_button(&item.label, url, false) {
                        rows.push(vec![btn]);
                    }
                }
            }
        }
        if rows.is_empty() {
            return self.send(&format_text_menu(text, items)).await;
        }
        let payload = json!({
            "chat_id": self.chat_id,
            "text": text,
            "link_preview_options": { "is_disabled": true },
            "reply_markup": { "inline_keyboard": rows },
        });
        let (status, body) = self.post_message(&payload).await?;
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::BAD_REQUEST {
            tracing::warn!("Telegram rejected inline menu ({status}); falling back to plain text");
            return self.send(&format_text_menu(text, items)).await;
        }
        Err(Self::classify_http(status, &body))
    }

    fn menu_buttons(&self) -> bool {
        true
    }

    async fn send_image(&self, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        self.send_upload("sendPhoto", "photo", mime, filename, bytes, caption).await
    }

    async fn send_file(&self, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        self.send_upload("sendDocument", "document", mime, filename, bytes, caption).await
    }

    async fn send_voice(&self, mime: &str, filename: &str, bytes: &[u8]) -> Result<(), ChannelError> {
        self.send_upload("sendVoice", "voice", mime, filename, bytes, "").await
    }

    async fn working(&self) {
        let _ = self
            .http
            .post(self.url("sendChatAction"))
            .json(&json!({ "chat_id": self.chat_id, "action": "typing" }))
            .send()
            .await;
    }

    fn working_interval(&self) -> Option<Duration> {
        // Telegram's typing indicator expires after 5 seconds.
        Some(Duration::from_secs(4))
    }

    fn max_len(&self) -> usize {
        4096
    }
}

impl Telegram {
    /// Upload `bytes` with `method` (`sendPhoto`, `sendDocument`), the file under `field`.
    /// A caption Telegram cannot read as HTML is sent again as plain text.
    async fn send_upload(&self, method: &str, field: &str, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        let trimmed = caption.trim();
        let mut form = Form::new().text("chat_id", &self.chat_id.to_string());
        if !trimmed.is_empty() {
            let html: String = to_telegram_html(trimmed).chars().take(1000).collect();
            form = form.text("caption", &html).text("parse_mode", "HTML");
        }
        let (content_type, body) = form.file(field, filename, mime, bytes).finish();
        let resp = self
            .http
            .post(self.url(method))
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let err_body = resp.text().await.unwrap_or_default();
        if status == StatusCode::BAD_REQUEST && !trimmed.is_empty() {
            let plain: String = trimmed.chars().take(1000).collect();
            let (ct, fb_body) = Form::new()
                .text("chat_id", &self.chat_id.to_string())
                .text("caption", &plain)
                .file(field, filename, mime, bytes)
                .finish();
            let fb = self
                .http
                .post(self.url(method))
                .header(reqwest::header::CONTENT_TYPE, ct)
                .body(fb_body)
                .send()
                .await
                .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
            let fb_status = fb.status();
            if fb_status.is_success() {
                return Ok(());
            }
            let fb_text = fb.text().await.unwrap_or_default();
            return Err(Self::classify_http(fb_status, &fb_text));
        }
        Err(Self::classify_http(status, &err_body))
    }
}

fn parse_sent_message_id(body: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("result")?.get("message_id")?.as_i64())
}

fn clamp_progress_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text[..idx].trim_end(),
        None => text,
    }
}

fn is_not_modified_error(body: &str) -> bool {
    body.to_ascii_lowercase().contains("message is not modified")
}

fn is_missing_edit_target_error(body: &str) -> bool {
    body.contains("MESSAGE_ID_INVALID") || body.to_ascii_lowercase().contains("message to edit not found")
}

fn parse_approval_callback(data: &str) -> Option<(String, Decision)> {
    let (kind, id) = data.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    let decision = match kind {
        "a" => Decision::Allow,
        "s" => Decision::AllowSession,
        "d" => Decision::Deny,
        _ => return None,
    };
    Some((id.to_string(), decision))
}

/// Only accept menu callbacks for `/spaces` or `/spaces <valid-slug>`. Arbitrary callback data
/// is ignored so a forged or stale button can never reach approval or chat handling.
fn parse_menu_callback(data: &str) -> Option<String> {
    let cmd = data.strip_prefix("cmd:")?.trim();
    let mut parts = cmd.split_whitespace();
    let head = parts.next()?;
    if !head.eq_ignore_ascii_case("/spaces") {
        return None;
    }
    match (parts.next(), parts.next()) {
        (None, _) => Some("/spaces".into()),
        (Some(slug), None)
            if !slug.is_empty()
                && slug.len() <= 48
                && (slug.as_bytes()[0].is_ascii_lowercase() || slug.as_bytes()[0].is_ascii_digit())
                && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') =>
        {
            Some(format!("/spaces {slug}"))
        }
        _ => None,
    }
}

/// Never let reqwest's error URL leak the Telegram bot token into logs or status output.
fn sanitize_err(err: &reqwest::Error, token: &str) -> String {
    let raw = err.to_string();
    if token.is_empty() { raw } else { raw.replace(token, "<redacted>") }
}

/// Markdown as the model writes it, rendered into Telegram's HTML subset (`<b>`, `<i>`, `<s>`,
/// `<code>`, `<pre>`, `<a href="...">`). Pipe tables become readable mobile blocks, and HTML
/// escaping is deterministic so it avoids MarkdownV2's strict punctuation escaping rules.
/// Only for what the model wrote: an approval question is sent as it is.
pub fn to_telegram_html(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut fence_lines: Vec<String> = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with("```") {
            if in_fence {
                out.push(format!("<pre>{}</pre>", escape_html(&fence_lines.join("\n"))));
                fence_lines.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            i += 1;
            continue;
        }
        if in_fence {
            fence_lines.push(line.to_string());
            i += 1;
            continue;
        }
        if let Some((table, end)) = markdown::table(&lines, i) {
            match table {
                Some(table) => out.extend(table.lines(render_inline, |cell| format!("<b>{cell}</b>"))),
                // Rows that do not fit the header: as written, so that no cell is lost.
                None => out.extend(lines[i..end].iter().map(|line| escape_html(line))),
            }
            i = end;
            continue;
        }
        match markdown::heading(line) {
            Some(title) => out.push(format!("<b>{}</b>", render_inline(title))),
            None => out.push(render_inline(line)),
        }
        i += 1;
    }
    if in_fence {
        out.push(format!("<pre>{}</pre>", escape_html(&fence_lines.join("\n"))));
    }
    out.join("\n")
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn escape_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn render_inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // Inline code: `...`, or ``...`` around code that holds a backtick.
        if c == '`' {
            match markdown::code_span(&chars, i) {
                Some((from, to, after)) => {
                    let inner: String = chars[from..to].iter().collect();
                    // The space that keeps a backtick apart from the marks is not code.
                    let inner = inner.strip_prefix(' ').and_then(|t| t.strip_suffix(' ')).filter(|t| !t.trim().is_empty()).unwrap_or(&inner);
                    out.push_str("<code>");
                    out.push_str(&escape_html(inner));
                    out.push_str("</code>");
                    i = after;
                }
                None => {
                    let run = markdown::backticks(&chars, i);
                    out.extend(std::iter::repeat_n('`', run));
                    i += run;
                }
            }
            continue;
        }
        // Markdown links: [label](https://...)
        if c == '['
            && let Some((label, url, after)) = markdown::link(&chars, i)
            && (url.starts_with("http://") || url.starts_with("https://"))
        {
            out.push_str("<a href=\"");
            out.push_str(&escape_attr(&url));
            out.push_str("\">");
            out.push_str(&render_inline(&label));
            out.push_str("</a>");
            i = after;
            continue;
        }
        // Bold: **...** only. `__x__` is left alone: the model writes `**`, and names such
        // as `__init__.py` must not lose their underscores.
        if c == '*'
            && chars.get(i + 1) == Some(&'*')
            && let Some(end) = find_double(&chars, i + 2, '*')
            && end > i + 2
        {
            let inner: String = chars[i + 2..end].iter().collect();
            out.push_str("<b>");
            out.push_str(&render_inline(&inner));
            out.push_str("</b>");
            i = end + 2;
            continue;
        }
        // Strikethrough: ~~...~~
        if c == '~'
            && chars.get(i + 1) == Some(&'~')
            && let Some(end) = find_double(&chars, i + 2, '~')
            && end > i + 2
        {
            let inner: String = chars[i + 2..end].iter().collect();
            out.push_str("<s>");
            out.push_str(&render_inline(&inner));
            out.push_str("</s>");
            i = end + 2;
            continue;
        }
        // Italic: *...* (require non-space boundaries so `2 * 3 * 4` stays literal).
        if c == '*'
            && chars.get(i + 1).is_some_and(|ch| *ch != '*' && !ch.is_whitespace())
            && let Some(end) = find_single_italic(&chars, i + 1)
        {
            let inner: String = chars[i + 1..end].iter().collect();
            out.push_str("<i>");
            out.push_str(&render_inline(&inner));
            out.push_str("</i>");
            i = end + 1;
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

fn find_double(chars: &[char], start: usize, marker: char) -> Option<usize> {
    let mut j = start;
    while j + 1 < chars.len() {
        if chars[j] == '`' {
            j = match markdown::code_span(chars, j) {
                Some((_, _, after)) => after,
                None => j + markdown::backticks(chars, j),
            };
            continue;
        }
        if chars[j] == marker && chars[j + 1] == marker {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_single_italic(chars: &[char], start: usize) -> Option<usize> {
    let mut j = start;
    while j < chars.len() {
        if chars[j] == '`' {
            j = match markdown::code_span(chars, j) {
                Some((_, _, after)) => after,
                None => j + markdown::backticks(chars, j),
            };
            continue;
        }
        if chars[j] == '*' && chars.get(j + 1) != Some(&'*') && j > start && !chars[j - 1].is_whitespace() {
            return Some(j);
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{read_cursor, to_telegram_html};

    #[test]
    fn a_cursor_is_read_as_json_or_as_the_bare_number_older_versions_wrote() {
        assert_eq!(read_cursor(r#"{"offset":103}"#), Some(103));
        assert_eq!(read_cursor("103\n"), Some(103), "written before the file became JSON");
        assert_eq!(read_cursor(r#"{"offset":null}"#), None);
        assert_eq!(read_cursor("not a cursor"), None, "unreadable means a fresh start");
    }

    #[test]
    fn markdown_converts_to_telegram_html() {
        assert_eq!(
            to_telegram_html("The headline is: **\"A New Solution\"**"),
            "The headline is: <b>\"A New Solution\"</b>"
        );
        assert_eq!(
            to_telegram_html("## Summary\nUse `omakai status` & check *italic* and ~~old~~."),
            "<b>Summary</b>\nUse <code>omakai status</code> &amp; check <i>italic</i> and <s>old</s>."
        );
        assert_eq!(
            to_telegram_html("Check [the docs](https://example.org/?a=1&b=2) and <tag>."),
            "Check <a href=\"https://example.org/?a=1&amp;b=2\">the docs</a> and &lt;tag&gt;."
        );
        assert_eq!(
            to_telegram_html("```sh\necho 1 < 2 && **raw**\n```"),
            "<pre>echo 1 &lt; 2 &amp;&amp; **raw**</pre>"
        );
        // Math multiplication and non-http link schemes stay literal.
        assert_eq!(to_telegram_html("2 * 3 * 4 and [x](javascript:alert(1))"), "2 * 3 * 4 and [x](javascript:alert(1))");
        // Bold wrapping inline code does not break inside code spans.
        assert_eq!(
            to_telegram_html("Run **`echo **hi**`** now"),
            "Run <b><code>echo **hi**</code></b> now"
        );
        // Unclosed fence still emits balanced HTML.
        assert_eq!(to_telegram_html("```\nline 1"), "<pre>line 1</pre>");
        let table = "| Model | Context | Input | Speed |\n|---|---|---|---|\n| Qwen3.5 9B | 32K | $0.09 | 85 tok/s |\n| Gemma 4 | 128K | $0.09 | — |";
        assert_eq!(
            to_telegram_html(table),
            "<b>Qwen3.5 9B</b>\nContext: 32K · Input: $0.09 · Speed: 85 tok/s\n\n<b>Gemma 4</b>\nContext: 128K · Input: $0.09"
        );
    }

    #[test]
    fn underscores_are_never_bold() {
        assert_eq!(to_telegram_html("Edit __init__.py and __main__.py"), "Edit __init__.py and __main__.py");
        assert_eq!(to_telegram_html("**__init__.py**"), "<b>__init__.py</b>");
    }

    #[test]
    fn a_two_column_table_keeps_what_its_header_says() {
        let pair = "| Key | Value |\n|---|---|\n| Host | `example.org` |\n| Port | — |";
        assert_eq!(to_telegram_html(pair), "• Key: Host · Value: <code>example.org</code>\n• Key: Port");
        let change = "| Before | After |\n|---|---|\n| **nord** | gruvbox |";
        assert_eq!(to_telegram_html(change), "• Before: <b>nord</b> · After: gruvbox");
    }

    #[test]
    fn a_table_cell_keeps_a_pipe_in_code_and_an_escaped_one() {
        let table = "| Command | Means | Note |\n|---|---|---|\n| `ls | wc -l` | count | a \\| b |";
        assert_eq!(to_telegram_html(table), "<b><code>ls | wc -l</code></b>\nMeans: count · Note: a | b");
    }

    #[test]
    fn a_table_with_uneven_rows_is_sent_as_written() {
        let uneven = "Sizes:\n| Name | Size |\n|---|---|\n| a | 1 | **extra** |\n| <b> | 2 |\ndone";
        assert_eq!(
            to_telegram_html(uneven),
            "Sizes:\n| Name | Size |\n|---|---|\n| a | 1 | **extra** |\n| &lt;b&gt; | 2 |\ndone"
        );
        let no_first = "| Name | Size |\n|---|---|\n| | 1 |";
        assert_eq!(to_telegram_html(no_first), no_first);
    }

    #[test]
    fn links_code_and_headings_keep_their_edges() {
        assert_eq!(
            to_telegram_html("See [Rust](https://example.org/Rust_(language)) now"),
            "See <a href=\"https://example.org/Rust_(language)\">Rust</a> now"
        );
        assert_eq!(to_telegram_html("Use ``a ` b`` or `` `x` `` and `c`"), "Use <code>a ` b</code> or <code>`x`</code> and <code>c</code>");
        assert_eq!(to_telegram_html("an open ``tick and **bold**"), "an open ``tick and <b>bold</b>");
        assert_eq!(to_telegram_html("# *a* and *b*"), "<b><i>a</i> and <i>b</i></b>");
        assert_eq!(to_telegram_html("## **Summary**"), "<b>Summary</b>");
    }

    #[test]
    fn opaque_128_bit_hex_approval_callback_fits_telegram_limit_and_round_trips() {
        use super::{Decision, parse_approval_callback};
        let approval_id = "0123456789abcdef0123456789abcdef";
        assert_eq!(approval_id.len(), 32);
        for (prefix, expected) in [
            ("a:", Decision::Allow),
            ("s:", Decision::AllowSession),
            ("d:", Decision::Deny),
        ] {
            let data = format!("{prefix}{approval_id}");
            assert!(
                data.len() <= 64,
                "Telegram callback_data `{data}` exceeds 64-byte limit"
            );
            assert_eq!(
                parse_approval_callback(&data),
                Some((approval_id.to_string(), expected))
            );
        }
    }

    #[test]
    fn classify_url_button_fails_closed_without_live_origin_rejects_backslash_and_strips_bidi() {
        use super::Telegram;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        // 1. Fail-closed: `live_origin == None` NEVER emits `"web_app"`, even when `daemon_viewer == true`!
        let tg_no_live = Telegram::new("tok".into(), 4242, "", dir.path().join("a.cursor"));
        let btn = tg_no_live
            .classify_url_button("Open live browser", "https://box.tail.ts.net:8443/s/tok", true)
            .unwrap();
        assert_eq!(btn["url"], "https://box.tail.ts.net:8443/s/tok");
        assert!(btn.get("web_app").is_none(), "missing live_origin must fail closed to plain url button");

        // With matching `live_origin`, `daemon_viewer == true` emits `"web_app"`.
        let tg_live = Telegram::new("tok".into(), 4242, "", dir.path().join("b.cursor"))
            .with_live_origin(Arc::new(|| Some("https://box.tail.ts.net:8443".into())))
            .with_mini_app_origins(["https://trusted.example.com"]);
        let ok_live = tg_live
            .classify_url_button("Open live browser", "https://BOX.tail.ts.net:8443/s/tok", true)
            .unwrap();
        assert_eq!(ok_live["web_app"]["url"], "https://box.tail.ts.net:8443/s/tok");

        // 2. Reject `\`, whitespace, and control chars so `https://trusted.example.com\@evil.com` is rejected.
        for bad in [
            r"https://trusted.example.com\@evil.com",
            r"https://trusted.example.com\path",
            "https://trusted.example.com/a b",
            "https://trusted.example.com/\x07x",
        ] {
            assert!(
                tg_live.classify_url_button("Open", bad, false).is_none(),
                "ambiguous URL `{bad}` must be rejected"
            );
        }

        // Canonical WHATWG serialized URL (`parsed.as_str()`) is emitted in JSON.
        let canon = tg_live
            .classify_url_button("Review", "HTTPS://TRUSTED.EXAMPLE.COM:443/r/1", false)
            .unwrap();
        assert_eq!(canon["web_app"]["url"], "https://trusted.example.com/r/1");
        assert_eq!(canon["text"], "Review (trusted.example.com)");

        // 3. Bidi overrides/isolates and zero-width characters are stripped from labels.
        let spoofed = "Open \u{202E}moc.elpmaxe\u{202C}\u{200B}\u{2066}item\u{2069}\u{FEFF}";
        let safe_btn = tg_live
            .classify_url_button(spoofed, "https://evil.example.org/p", false)
            .unwrap();
        let rendered = safe_btn["text"].as_str().unwrap();
        assert!(!rendered.chars().any(|c| matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')));
        assert!(rendered.ends_with("(evil.example.org)"), "{rendered}");
    }

    #[tokio::test]
    async fn send_progress_posts_plain_text_silently_edits_in_place_and_seals_in_single_request() {
        use super::{Channel, ProgressUpdate, Telegram};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = calls.clone();

        let srv = tokio::spawn(async move {
            let mut next_msg_id = 500i64;
            let mut edit_step = 0usize;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let (head_end, length) = loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break (0, 0);
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(at) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&req[..at]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (at + 4, len);
                    }
                };
                if head_end == 0 {
                    continue;
                }
                while req.len() < head_end + length {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&req[..head_end]);
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let payload: serde_json::Value =
                    serde_json::from_slice(&req[head_end..head_end + length]).unwrap_or_default();
                calls_srv.lock().unwrap().push((path.clone(), payload));

                let (status, body) = if path.ends_with("/sendMessage") {
                    next_msg_id += 1;
                    (
                        "200 OK",
                        serde_json::json!({ "ok": true, "result": { "message_id": next_msg_id } }).to_string(),
                    )
                } else if path.ends_with("/editMessageText") {
                    edit_step += 1;
                    match edit_step {
                        // 1st edit: normal 200 OK
                        1 => ("200 OK", r#"{"ok":true,"result":true}"#.to_string()),
                        // 2nd edit: Telegram 400 "message is not modified" -> must succeed as Ok(())
                        2 => (
                            "400 Bad Request",
                            r#"{"ok":false,"error_code":400,"description":"Bad Request: message is not modified"}"#
                                .to_string(),
                        ),
                        // 3rd edit: SealOpen -> 200 OK
                        3 => ("200 OK", r#"{"ok":true,"result":true}"#.to_string()),
                        // 4th edit (on message 503): message deleted by user -> falls back to sendMessage 504
                        4 => (
                            "400 Bad Request",
                            r#"{"ok":false,"error_code":400,"description":"Bad Request: message to edit not found"}"#
                                .to_string(),
                        ),
                        _ => ("200 OK", r#"{"ok":true,"result":true}"#.to_string()),
                    }
                } else {
                    ("404 Not Found", r#"{"ok":false}"#.to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let tg = Telegram::new(
            "SECRET_TG_TOKEN_99".into(),
            4242,
            &format!("http://{addr}"),
            dir.path().join("tg.cursor"),
        );
        assert!(tg.supports_progress());

        // SealOpen when no card is open makes ZERO HTTP requests.
        tg.send_progress("✓ Done · 1 step (0s)", ProgressUpdate::SealOpen)
            .await
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());

        // 1. Live opening card sends plain-text sendMessage (no parse_mode, raw `*`/`_`/`<id>` preserved),
        //    disable_notification=true, and captures message_id 501.
        tg.send_progress(
            "Working on it · step 1 (0s)\n\n⋯ Run: ls *foo* __init__.py <id>",
            ProgressUpdate::Live,
        )
        .await
        .unwrap();
        // 2. Next Live update edits message_id 501 in place as plain text.
        tg.send_progress(
            "Working on it · step 2 (3s)\n\n✓ Run: ls *foo* __init__.py <id>\n⋯ Run: free -m",
            ProgressUpdate::Live,
        )
        .await
        .unwrap();
        // 3. "message is not modified" on 400 is tolerated as Ok(()).
        tg.send_progress(
            "Working on it · step 2 (3s)\n\n✓ Run: ls *foo* __init__.py <id>\n⋯ Run: free -m",
            ProgressUpdate::Live,
        )
        .await
        .unwrap();
        // 4. SealOpen finalizes message_id 501 in place and clears progress_msg_id.
        tg.send_progress("✓ Done · 2 steps (4s)", ProgressUpdate::SealOpen)
            .await
            .unwrap();
        let count_after_seal = calls.lock().unwrap().len();
        tg.send_progress("✓ Done · 2 steps (4s)", ProgressUpdate::SealOpen)
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), count_after_seal);

        // 5. OpenAndSeal when no card is open sends ONE silent sendMessage (502) and leaves
        //    progress_msg_id = None (never sendMessage + editMessageText!).
        tg.send_progress("Waiting for approval · step 1 (0s)\n\n⏸ Run: rm x", ProgressUpdate::OpenAndSeal)
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), count_after_seal + 1);

        // 6. Because OpenAndSeal left progress_msg_id = None, the next Live update sends a brand-new
        //    message (503); when edit on 503 returns "message to edit not found", it falls back to sendMessage (504).
        let long_unicode = format!("Working on it · {}", "é".repeat(4100));
        tg.send_progress(&long_unicode, ProgressUpdate::Live).await.unwrap();
        tg.send_progress("Recovered after missing message", ProgressUpdate::Live)
            .await
            .unwrap();

        // 7. begin_turn() resets progress_msg_id so a new turn opens a fresh message (505).
        tg.begin_turn();
        tg.send_progress("New turn step 1", ProgressUpdate::Live).await.unwrap();
        srv.abort();

        let recorded = calls.lock().unwrap().clone();
        // Call 0: initial plain-text sendMessage (msg_id -> 501)
        assert!(recorded[0].0.ends_with("/sendMessage"));
        assert_eq!(recorded[0].1["chat_id"], 4242);
        assert_eq!(recorded[0].1["disable_notification"], true);
        assert!(recorded[0].1.get("parse_mode").is_none());
        assert_eq!(recorded[0].1["link_preview_options"]["is_disabled"], true);
        assert_eq!(
            recorded[0].1["text"],
            "Working on it · step 1 (0s)\n\n⋯ Run: ls *foo* __init__.py <id>"
        );

        // Call 1: plain-text editMessageText on 501
        assert!(recorded[1].0.ends_with("/editMessageText"));
        assert_eq!(recorded[1].1["message_id"], 501);
        assert!(recorded[1].1.get("parse_mode").is_none());
        assert_eq!(recorded[1].1["link_preview_options"]["is_disabled"], true);

        // Call 2: editMessageText on 501 ("message is not modified")
        assert!(recorded[2].0.ends_with("/editMessageText"));
        assert_eq!(recorded[2].1["message_id"], 501);

        // Call 3: SealOpen editMessageText on 501
        assert!(recorded[3].0.ends_with("/editMessageText"));
        assert_eq!(recorded[3].1["message_id"], 501);
        assert_eq!(recorded[3].1["text"], "✓ Done · 2 steps (4s)");

        // Call 4: OpenAndSeal unopened -> single silent sendMessage (502), not followed by editMessageText
        assert!(recorded[4].0.ends_with("/sendMessage"));
        assert_eq!(recorded[4].1["disable_notification"], true);
        assert!(recorded[4].1.get("parse_mode").is_none());
        assert_eq!(recorded[4].1["text"], "Waiting for approval · step 1 (0s)\n\n⏸ Run: rm x");

        // Call 5: post-OpenAndSeal Live -> fresh sendMessage (503) clamped <= 3800 chars
        assert!(recorded[5].0.ends_with("/sendMessage"));
        assert_eq!(recorded[5].1["disable_notification"], true);
        assert!(recorded[5].1["text"].as_str().unwrap().chars().count() <= 3800);

        // Calls 6 & 7: editMessageText on 503 returns "message to edit not found" -> falls back to sendMessage (504)
        assert!(recorded[6].0.ends_with("/editMessageText"));
        assert_eq!(recorded[6].1["message_id"], 503);
        assert!(recorded[7].0.ends_with("/sendMessage"));
        assert_eq!(recorded[7].1["disable_notification"], true);

        // Call 8: after begin_turn(), sends fresh sendMessage (505) instead of editing 504
        assert!(recorded[8].0.ends_with("/sendMessage"));
        assert_eq!(recorded[8].1["text"], "New turn step 1");

        // Error messages never leak the bot token when Telegram is unreachable.
        let err = tg
            .send_progress("offline", ProgressUpdate::Live)
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("SECRET_TG_TOKEN_99"), "leaked bot token in error: {err}");
    }
}
