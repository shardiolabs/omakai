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
        Self { http, token, chat_id, base, cursor_file, offset: Mutex::new(offset), primed: AtomicBool::new(primed) }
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
        let reply_markup = json!({
            "inline_keyboard": [[
                { "text": "Allow", "callback_data": format!("a:{approval_id}") },
                { "text": "Always", "callback_data": format!("s:{approval_id}") },
                { "text": "Deny", "callback_data": format!("d:{approval_id}") }
            ]]
        });
        let link_preview = json!({ "is_disabled": true });
        let payload = json!({
            "chat_id": self.chat_id,
            "text": to_telegram_html(text),
            "parse_mode": "HTML",
            "link_preview_options": link_preview,
            "reply_markup": reply_markup,
        });
        let (status, body) = self.post_message(&payload).await?;
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::BAD_REQUEST {
            let plain = json!({
                "chat_id": self.chat_id,
                "text": text,
                "link_preview_options": link_preview,
                "reply_markup": reply_markup,
            });
            let (fallback_status, fallback_body) = self.post_message(&plain).await?;
            if fallback_status.is_success() {
                return Ok(());
            }
            return Err(Self::classify_http(fallback_status, &fallback_body));
        }
        Err(Self::classify_http(status, &body))
    }

    async fn send_preview(&self, preview: &Preview) -> Result<(), ChannelError> {
        // Telegram takes 1024 characters under a picture.
        let caption: String = preview.caption().chars().take(1000).collect();
        let (content_type, body) = Form::new()
            .text("chat_id", &self.chat_id.to_string())
            .text("caption", &caption)
            .file("photo", "page.jpg", "image/jpeg", &preview.jpeg)
            .finish();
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
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::classify_http(status, &body));
        }
        Ok(())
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

/// Markdown as the model writes it, rendered into Telegram's HTML subset (`<b>`, `<i>`, `<s>`,
/// `<code>`, `<pre>`, `<a href="...">`). Pipe tables become readable mobile blocks, and HTML
/// escaping is deterministic so it avoids MarkdownV2's strict punctuation escaping rules.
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
        if let Some((rendered, next_i)) = try_render_html_table(&lines, i) {
            out.extend(rendered);
            i = next_i;
            continue;
        }
        let trimmed = line.trim_start();
        let heading = trimmed.trim_start_matches('#');
        if trimmed.starts_with('#') && heading.starts_with(' ') {
            let content = heading.trim().trim_matches('*');
            out.push(format!("<b>{}</b>", render_inline(content)));
        } else {
            out.push(render_inline(line));
        }
        i += 1;
    }
    if in_fence {
        out.push(format!("<pre>{}</pre>", escape_html(&fence_lines.join("\n"))));
    }
    out.join("\n")
}

fn split_md_table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    (cells.len() >= 2).then_some(cells)
}

fn is_md_table_separator(line: &str) -> bool {
    let Some(cells) = split_md_table_row(line) else { return false };
    cells.iter().all(|c| !c.is_empty() && c.contains('-') && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

fn try_render_html_table(lines: &[&str], start: usize) -> Option<(Vec<String>, usize)> {
    let headers = split_md_table_row(lines.get(start)?)?;
    if !is_md_table_separator(lines.get(start + 1)?) {
        return None;
    }
    let mut i = start + 2;
    let mut rows = Vec::new();
    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() || !line.contains('|') {
            break;
        }
        if let Some(cells) = split_md_table_row(line) {
            rows.push(cells);
            i += 1;
        } else {
            break;
        }
    }
    if rows.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        if headers.len() == 2 {
            let k = render_inline(row.first().map(String::as_str).unwrap_or(""));
            let v = render_inline(row.get(1).map(String::as_str).unwrap_or(""));
            out.push(format!("• <b>{k}</b>: {v}"));
        } else {
            if idx > 0 {
                out.push(String::new());
            }
            let title = render_inline(row.first().map(String::as_str).unwrap_or(""));
            out.push(format!("<b>{title}</b>"));
            let mut details = Vec::new();
            for (h, val) in headers.iter().skip(1).zip(row.iter().skip(1)) {
                let v = val.trim();
                if v.is_empty() || v == "-" || v == "—" {
                    continue;
                }
                details.push(format!("{}: {}", render_inline(h), render_inline(v)));
            }
            if !details.is_empty() {
                out.push(details.join(" · "));
            }
        }
    }
    Some((out, i))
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
        // Inline code: `...`
        if c == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&ch| ch == '`').map(|p| i + 1 + p)
            && end > i + 1
        {
            let inner: String = chars[i + 1..end].iter().collect();
            out.push_str("<code>");
            out.push_str(&escape_html(&inner));
            out.push_str("</code>");
            i = end + 1;
            continue;
        }
        // Markdown links: [label](https://...)
        if c == '['
            && let Some((label, url, end)) = parse_link(&chars, i)
        {
            out.push_str("<a href=\"");
            out.push_str(&escape_attr(&url));
            out.push_str("\">");
            out.push_str(&render_inline(&label));
            out.push_str("</a>");
            i = end + 1;
            continue;
        }
        // Bold: **...** or __...__
        if (c == '*' || c == '_')
            && chars.get(i + 1) == Some(&c)
            && let Some(end) = find_double(&chars, i + 2, c)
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
        if chars[j] == '`'
            && let Some(code_end) = chars[j + 1..].iter().position(|&ch| ch == '`').map(|p| j + 1 + p)
        {
            j = code_end + 1;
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
        if chars[j] == '`'
            && let Some(code_end) = chars[j + 1..].iter().position(|&ch| ch == '`').map(|p| j + 1 + p)
        {
            j = code_end + 1;
            continue;
        }
        if chars[j] == '*' && chars.get(j + 1) != Some(&'*') && j > start && !chars[j - 1].is_whitespace() {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let close = chars[start + 1..].iter().position(|&c| c == ']').map(|p| start + 1 + p)?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|&c| c == ')').map(|p| close + 2 + p)?;
    let label: String = chars[start + 1..close].iter().collect();
    let url: String = chars[close + 2..end].iter().collect();
    if label.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    Some((label, url, end))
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
            to_telegram_html("Check [BNY](https://www.bny.com/?a=1&b=2) and <tag>."),
            "Check <a href=\"https://www.bny.com/?a=1&amp;b=2\">BNY</a> and &lt;tag&gt;."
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
        let pair = "| Key | Value |\n|---|---|\n| Host | `shardio.ai` |";
        assert_eq!(to_telegram_html(pair), "• <b>Host</b>: <code>shardio.ai</code>");
    }
}
