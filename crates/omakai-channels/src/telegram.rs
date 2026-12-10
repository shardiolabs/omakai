//! Telegram Bot API transport using outbound long-polling (`getUpdates`).
//!
//! No open ports or webhooks needed. Strictly locked to a single numeric `chat_id` so
//! messages or button taps from any other user or chat are silently ignored.

use crate::multipart::Form;
use crate::{Channel, ChannelError, Inbound, Preview, store};
use async_trait::async_trait;
use omakai_proto::Decision;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_BASE: &str = "https://api.telegram.org";
const LONG_POLL_SECS: u64 = 25;

pub struct Telegram {
    http: reqwest::Client,
    token: String,
    chat_id: i64,
    base: String,
    cursor_file: PathBuf,
    offset: Mutex<Option<i64>>,
    /// True once we have a saved cursor (or already skipped pre-existing backlog on first connect).
    primed: AtomicBool,
    /// Message id of the active browser preview card for the current turn, edited in place.
    preview_msg_id: Mutex<Option<i64>>,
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
        Self {
            http,
            token,
            chat_id,
            base,
            cursor_file,
            offset: Mutex::new(offset),
            primed: AtomicBool::new(primed),
            preview_msg_id: Mutex::new(None),
        }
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

#[derive(Deserialize)]
struct TgMessage {
    chat: TgChat,
    from: Option<TgUser>,
    text: Option<String>,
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
                if let Some(text) = msg.text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
                    inbound.push(Inbound::text(text));
                }
            } else if let Some(cb) = upd.callback_query {
                let chat_id = cb.message.as_ref().map(|m| m.chat.id).unwrap_or(cb.from.id);
                if !self.authorized(chat_id, Some(cb.from.id)) {
                    tracing::debug!(chat_id, user_id = cb.from.id, "ignoring Telegram callback from unauthorized user");
                    continue;
                }
                self.answer_callback(&cb.id).await;
                if let Some(msg_id) = cb.message.as_ref().and_then(|m| m.message_id) {
                    self.clear_keyboard(chat_id, msg_id).await;
                }
                if let Some(parsed) = cb.data.as_deref().and_then(parse_approval_callback) {
                    inbound.push(Inbound { text: String::new(), approval_reply: Some(parsed) });
                }
            }
        }
        if let Some(last) = max_id {
            self.save_offset(last.saturating_add(1));
        }
        Ok(inbound)
    }

    async fn send(&self, text: &str) -> Result<(), ChannelError> {
        let resp = self
            .http
            .post(self.url("sendMessage"))
            .json(&json!({ "chat_id": self.chat_id, "text": text }))
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::classify_http(status, &body));
        }
        Ok(())
    }

    async fn send_approval(&self, approval_id: &str, text: &str) -> Result<(), ChannelError> {
        let resp = self
            .http
            .post(self.url("sendMessage"))
            .json(&json!({
                "chat_id": self.chat_id,
                "text": text,
                "reply_markup": {
                    "inline_keyboard": [[
                        { "text": "Allow", "callback_data": format!("a:{approval_id}") },
                        { "text": "Always", "callback_data": format!("s:{approval_id}") },
                        { "text": "Deny", "callback_data": format!("d:{approval_id}") }
                    ]]
                }
            }))
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("cannot reach Telegram: {}", sanitize_err(&e, &self.token))))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::classify_http(status, &body));
        }
        Ok(())
    }

    fn begin_turn(&self) {
        *self.preview_msg_id.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    async fn send_preview(&self, preview: &Preview) -> Result<(), ChannelError> {
        // Telegram takes 1024 characters under a picture.
        let caption: String = preview.caption().chars().take(1000).collect();
        // Telegram only offers the live "Open browser" Mini App button when a real HTTPS live URL
        // (e.g. from `omakaid --tailscale`) is configured; plain HTTP / unconfigured skips it.
        let markup = preview
            .live_url
            .as_deref()
            .filter(|u| u.starts_with("https://"))
            .map(|url| {
                json!({
                    "inline_keyboard": [[
                        { "text": "Open browser", "web_app": { "url": url } }
                    ]]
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

    async fn working(&self) {
        let _ = self
            .http
            .post(self.url("sendChatAction"))
            .json(&json!({ "chat_id": self.chat_id, "action": "typing" }))
            .send()
            .await;
    }

    fn max_len(&self) -> usize {
        4096
    }
}

fn parse_sent_message_id(body: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("result")?.get("message_id")?.as_i64())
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

/// Never let reqwest's error URL leak the Telegram bot token into logs or status output.
fn sanitize_err(err: &reqwest::Error, token: &str) -> String {
    let raw = err.to_string();
    if token.is_empty() { raw } else { raw.replace(token, "<redacted>") }
}

#[cfg(test)]
mod cursor_tests {
    use super::read_cursor;

    #[test]
    fn a_cursor_is_read_as_json_or_as_the_bare_number_older_versions_wrote() {
        assert_eq!(read_cursor(r#"{"offset":103}"#), Some(103));
        assert_eq!(read_cursor("103\n"), Some(103), "written before the file became JSON");
        assert_eq!(read_cursor(r#"{"offset":null}"#), None);
        assert_eq!(read_cursor("not a cursor"), None, "unreadable means a fresh start");
    }
}
