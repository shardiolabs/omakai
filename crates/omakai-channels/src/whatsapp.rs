//! WhatsApp, through its Agent Platform: the user creates an agent in WhatsApp (Settings,
//! Agents), which gives a key and a private chat. This client long-polls for the chat's
//! messages and posts answers, so nothing has to be reachable from outside.
//!
//! The service keeps no acknowledgements: the only cursor is the offset it hands back,
//! which is stored after each batch. Only the person who created the agent can write to
//! it, and it can only write back to them.

use crate::multipart::Form;
use crate::{Channel, ChannelError, Inbound, Preview, default_secret_message, markdown, read_bounded, voice};
use async_trait::async_trait;
use omakai_proto::{AudioInput, Decision, ImageInput, SecretRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const BASE_URL: &str = "https://api.whatsapp.com/agent/v1";
/// Seconds the service holds a poll open; 25 is its maximum.
const POLL_SECS: u64 = 25;
/// The service allows 15 polls and 12 sends a minute; stay just under both.
const POLLS_PER_MINUTE: usize = 14;
const SENDS_PER_MINUTE: usize = 11;
/// The service takes 4096; emoji count double there, so leave room.
const MAX_LEN: usize = 3500;
/// The service takes 1024 characters under a picture.
const MAX_CAPTION: usize = 1000;

/// What survives a restart: where to continue reading, whom to answer, and recently seen
/// message ids so restarts do not replay messages.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Cursor {
    offset: Option<i64>,
    user: Option<String>,
    #[serde(default)]
    seen: VecDeque<String>,
}

#[derive(Default)]
struct State {
    cursor: Cursor,
    /// The newest message, to mark as read when work on it starts.
    last_message: Option<String>,
    /// Sent approval prompts `(whatsapp_message_id, approval_id)` so a reaction on that
    /// message resolves only the exact approval it was sent for.
    approvals: VecDeque<(String, String)>,
    polls: VecDeque<Instant>,
    sends: VecDeque<Instant>,
}

pub struct WhatsApp {
    http: reqwest::Client,
    media_http: reqwest::Client,
    base_url: String,
    key: String,
    cursor_file: PathBuf,
    state: Mutex<State>,
    send_lock: Mutex<()>,
    live_link_sent: AtomicBool,
    /// Optional speech-to-text executable override (for tests; defaults to `superwhisper`).
    transcriber: Option<PathBuf>,
    /// When true (`[voice] native_audio = true`), forward incoming audio messages directly
    /// as OpenAI `input_audio` WAV clips instead of transcribing with `superwhisper`.
    native_audio: bool,
}

/// One update batch, reduced to what the channel uses.
#[derive(Debug, Default, PartialEq)]
pub struct Batch {
    pub next_offset: Option<i64>,
    pub messages: Vec<Message>,
}

/// An emoji reaction to an earlier message in the chat.
#[derive(Debug, Clone, PartialEq)]
pub struct Reaction {
    pub message_id: String,
    pub emoji: String,
}

/// An inbound image attachment reference from WhatsApp.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaRef {
    pub id: String,
    pub caption: Option<String>,
}

/// An incoming voice note or audio attachment.
#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub id: String,
    pub mime_type: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub from: String,
    /// The text of a text message; `None` for a picture, a voice note and so on.
    pub text: Option<String>,
    /// Target message and emoji when `kind == "reaction"`.
    pub reaction: Option<Reaction>,
    /// Image reference when `kind == "image"`.
    pub image: Option<MediaRef>,
    /// Audio attachment metadata when `kind == "audio"`.
    pub audio: Option<Audio>,
    pub kind: String,
}

/// Read the service's update envelope.
pub fn parse_updates(body: &Value) -> Batch {
    let mut batch = Batch { next_offset: body["next_offset"].as_i64(), messages: Vec::new() };
    for entry in body["entry"].as_array().into_iter().flatten() {
        for change in entry["changes"].as_array().into_iter().flatten() {
            for message in change["value"]["messages"].as_array().into_iter().flatten() {
                let (Some(id), Some(from)) = (message["id"].as_str(), message["from"].as_str()) else { continue };
                let kind = message["type"].as_str().unwrap_or("unknown").to_string();
                let text = (kind == "text").then(|| message["text"]["body"].as_str().unwrap_or_default().to_string());
                let reaction = (kind == "reaction").then(|| Reaction {
                    message_id: message["reaction"]["message_id"].as_str().unwrap_or_default().to_string(),
                    emoji: message["reaction"]["emoji"].as_str().unwrap_or_default().to_string(),
                });
                let image = if kind == "image" {
                    message["image"]["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(|media_id| MediaRef {
                            id: media_id.to_string(),
                            caption: message["image"]["caption"]
                                .as_str()
                                .map(|c| c.trim().to_string())
                                .filter(|c| !c.is_empty()),
                        })
                } else {
                    None
                };
                let audio = (kind == "audio")
                    .then(|| {
                        let media_id = message["audio"]["id"].as_str()?.trim();
                        if media_id.is_empty() {
                            return None;
                        }
                        Some(Audio {
                            id: media_id.to_string(),
                            mime_type: message["audio"]["mime_type"].as_str().map(str::to_string),
                        })
                    })
                    .flatten();
                batch.messages.push(Message { id: id.into(), from: from.into(), text, reaction, image, audio, kind });
            }
        }
    }
    batch
}

/// Map an emoji reaction on an approval prompt to a [`Decision`].
/// Matches the base code point so skin-tone modifiers (`👍🏻`) and variation selectors (`❤️`) work.
fn reaction_decision(emoji: &str) -> Option<Decision> {
    match emoji.trim().chars().next()? {
        '👍' | '✅' | '✔' | '👌' => Some(Decision::Allow),
        '❤' | '♥' | '⭐' | '🌟' | '🔁' | '♾' => Some(Decision::AllowSession),
        '👎' | '❌' | '✖' | '🚫' | '🛑' => Some(Decision::Deny),
        _ => None,
    }
}

/// The service's error code and sentence, when the body carries them.
fn error_of(body: &str) -> (Option<i64>, String) {
    match serde_json::from_str::<Value>(body) {
        Ok(v) => {
            let detail = v["error"]["error_data"]["details"].as_str().or(v["error"]["message"].as_str()).unwrap_or(body).to_string();
            (v["error"]["code"].as_i64(), detail)
        }
        Err(_) => (None, body.chars().take(200).collect()),
    }
}

/// The service's error code for a file whose declared type it does not show.
const TYPE_NOT_TAKEN: i64 = 131053;
/// The type a file is declared with when the service does not take its own.
const PLAIN_BYTES: &str = "application/octet-stream";

const KEY_HELP: &str = "WhatsApp did not accept the key. Open the agent's chat in WhatsApp, Chat info, API key, generate a new one and run: omakai channel add whatsapp";

/// Turn a failed poll into what the runner should do about it.
fn poll_error(status: u16, body: &str) -> ChannelError {
    let (code, detail) = error_of(body);
    match (status, code) {
        // On a poll every parameter is clamped, so a bad request can only be the key.
        (401, _) | (_, Some(190)) | (400, Some(100)) => ChannelError::Unauthorized(KEY_HELP.into()),
        (409, _) => ChannelError::Temporary("Another program is reading this agent's messages with the same key. Stop it, or give Omakai its own agent.".into()),
        (429, _) => ChannelError::Temporary("WhatsApp is limiting requests; trying again shortly.".into()),
        _ => ChannelError::Temporary(format!("WhatsApp answered {status}: {detail}")),
    }
}

fn send_error(status: u16, body: &str) -> ChannelError {
    let (code, detail) = error_of(body);
    match (status, code) {
        (401, _) | (_, Some(190)) => ChannelError::Unauthorized(KEY_HELP.into()),
        (403, _) => ChannelError::Temporary("WhatsApp refused the answer: only the person who created the agent can receive its messages.".into()),
        _ => ChannelError::Temporary(format!("WhatsApp answered {status}: {detail}")),
    }
}

/// Wait until another request fits in the per-minute allowance, then count this one.
async fn pace(times: impl Fn(&mut State) -> &mut VecDeque<Instant>, state: &Mutex<State>, per_minute: usize) {
    loop {
        let wait = {
            let mut state = state.lock().await;
            let times = times(&mut state);
            let now = Instant::now();
            while times.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
                times.pop_front();
            }
            match times.front() {
                Some(oldest) if times.len() >= per_minute => Duration::from_secs(60).saturating_sub(now.duration_since(*oldest)),
                _ => {
                    times.push_back(now);
                    return;
                }
            }
        };
        tokio::time::sleep(wait + Duration::from_millis(50)).await;
    }
}

impl WhatsApp {
    pub fn new(key: String, base_url: &str, cursor_file: PathBuf) -> Self {
        let cursor = std::fs::read_to_string(&cursor_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let media_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            http: reqwest::Client::new(),
            media_http,
            base_url: if base_url.is_empty() { BASE_URL.into() } else { base_url.trim_end_matches('/').into() },
            key,
            cursor_file,
            state: Mutex::new(State { cursor, ..State::default() }),
            send_lock: Mutex::new(()),
            live_link_sent: AtomicBool::new(false),
            transcriber: None,
            native_audio: false,
        }
    }

    /// Override the speech-to-text binary used for incoming voice/audio messages (for tests).
    pub fn with_transcriber(mut self, bin: PathBuf) -> Self {
        self.transcriber = Some(bin);
        self
    }

    /// Forward incoming audio messages directly as native `input_audio` WAV clips instead of
    /// transcribing them locally with `superwhisper`.
    pub fn with_native_audio(mut self, enabled: bool) -> Self {
        self.native_audio = enabled;
        self
    }

    /// Look up a WhatsApp media id (`GET /{id}`) and download its bytes with the Bearer token
    /// only when the returned URL matches `base_url` or an HTTPS Meta media host.
    async fn fetch_audio(&self, audio: &Audio) -> Result<(Vec<u8>, &'static str), String> {
        if audio.id.is_empty()
            || audio.id == "."
            || audio.id == ".."
            || audio.id.contains("..")
            || !audio.id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err("WhatsApp returned an invalid media id for the voice note.".into());
        }
        let meta_resp = self
            .media_http
            .get(format!("{}/{}", self.base_url, audio.id))
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!("could not look up WhatsApp voice note: {e}");
                "Could not download that voice note from WhatsApp. Try again or send text instead.".to_string()
            })?;
        if !meta_resp.status().is_success() {
            tracing::warn!(status = %meta_resp.status(), "WhatsApp refused voice note lookup");
            return Err("Could not download that voice note from WhatsApp. Try again or send text instead.".into());
        }
        let meta: Value = meta_resp.json().await.map_err(|e| {
            tracing::warn!("could not read WhatsApp media info for voice note: {e}");
            "Could not download that voice note from WhatsApp. Try again or send text instead.".to_string()
        })?;
        let Some(media_url) = meta["url"].as_str().filter(|s| !s.is_empty()) else {
            return Err("WhatsApp returned no download URL for the voice note.".into());
        };
        if !voice::allowed_media_download_url(media_url, &self.base_url) {
            return Err("Refused to download WhatsApp voice note from an unexpected host.".into());
        }
        let dl = self
            .media_http
            .get(media_url)
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!("could not download WhatsApp voice note: {e}");
                "Could not download that voice note from WhatsApp. Try again or send text instead.".to_string()
            })?;
        if !dl.status().is_success() {
            tracing::warn!(status = %dl.status(), "WhatsApp refused voice note download");
            return Err("Could not download that voice note from WhatsApp. Try again or send text instead.".into());
        }
        let bytes = voice::read_bounded_bytes(dl).await.map_err(|why| {
            tracing::warn!("could not read WhatsApp voice note body: {why}");
            if why.contains("larger than") || why.contains("empty") {
                why
            } else {
                "Could not download that voice note from WhatsApp. Try again or send text instead.".to_string()
            }
        })?;
        let mime = audio.mime_type.as_deref().or_else(|| meta["mime_type"].as_str());
        let ext = voice::ext_from_mime_or_path(mime, None);
        Ok((bytes, ext))
    }

    fn save(&self, cursor: &Cursor) {
        let dir = self.cursor_file.parent().unwrap_or(std::path::Path::new("."));
        match serde_json::to_string(cursor) {
            Ok(text) => {
                if let Err(e) = crate::store::write_private_atomic(dir, &self.cursor_file, &text) {
                    tracing::warn!("cannot remember where WhatsApp reading stopped: {e:#}");
                }
            }
            Err(e) => tracing::warn!("cannot remember where WhatsApp reading stopped: {e}"),
        }
    }

    async fn post_json(&self, path: &str, body: Value) -> Result<Option<Value>, ChannelError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.key)
            // A send that times out may still have arrived, so give it time rather than repeat it.
            .timeout(Duration::from_secs(60))
            .json(&body)
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("could not reach WhatsApp: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return Ok(serde_json::from_str::<Value>(&text).ok());
        }
        Err(send_error(status, &text))
    }

    async fn post(&self, path: &str, body: Value) -> Result<(), ChannelError> {
        self.post_json(path, body).await.map(|_| ())
    }

    /// Send `body` as-is and return the WhatsApp message id (`messages[0].id`) if present.
    async fn send_text_id(&self, body: &str) -> Result<Option<String>, ChannelError> {
        // Hold `send_lock` across pace + post so concurrent sends never overlap on the wire.
        let _sending = self.send_lock.lock().await;
        let Some(user) = self.state.lock().await.cursor.user.clone() else {
            return Err(ChannelError::Temporary("nobody has written to this agent yet, so there is nobody to answer".into()));
        };
        pace(|s| &mut s.sends, &self.state, SENDS_PER_MINUTE).await;
        let reply = self
            .post_json("/messages", json!({ "messaging_product": "whatsapp", "to": user, "type": "text", "text": { "body": body } }))
            .await?;
        Ok(reply.and_then(|v| v["messages"][0]["id"].as_str().map(str::to_string)))
    }

    /// Send `body` to the person as it is. `send` converts the model's Markdown first; an
    /// approval question does not go through that.
    async fn send_text(&self, body: &str) -> Result<(), ChannelError> {
        self.send_text_id(body).await.map(|_| ())
    }

    /// Hand the service a picture; the id it gives back goes into a message.
    /// Upload a file and return the id the service gives it. The service takes only the
    /// types it can show (pictures, PDF, plain text, office files) and refuses the rest by
    /// the type they are declared with, not by what is in them. With `any_type`, a refused
    /// file is offered once more as plain bytes, which it takes: the chat still shows it
    /// under its own name, so an HTML page or an archive arrives whole.
    async fn upload(&self, mime: &str, filename: &str, bytes: &[u8], any_type: bool) -> Result<String, ChannelError> {
        let mut declared = mime;
        loop {
            let (content_type, body) = Form::new()
                .text("messaging_product", "whatsapp")
                .text("type", declared)
                .file("file", filename, declared, bytes)
                .finish();
            let response = self
                .http
                .post(format!("{}/media", self.base_url))
                .bearer_auth(&self.key)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .timeout(Duration::from_secs(60))
                .body(body)
                .send()
                .await
                .map_err(|e| ChannelError::Temporary(format!("could not reach WhatsApp: {e}")))?;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                if any_type && declared != PLAIN_BYTES && error_of(&text).0 == Some(TYPE_NOT_TAKEN) {
                    declared = PLAIN_BYTES;
                    continue;
                }
                return Err(send_error(status, &text));
            }
            return serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["id"].as_str().map(str::to_string))
                .ok_or_else(|| ChannelError::Temporary("WhatsApp took the file but gave no id for it".into()));
        }
    }

    async fn download_image(&self, media_id: &str) -> Result<ImageInput, String> {
        if media_id.is_empty()
            || !media_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("invalid WhatsApp media id".into());
        }
        let meta_resp = self
            .media_http
            .get(format!("{}/{media_id}", self.base_url))
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| format!("cannot fetch WhatsApp media info: {e}"))?;
        let status = meta_resp.status().as_u16();
        let meta_text = meta_resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!("WhatsApp media lookup returned HTTP {status}"));
        }
        let download_url = serde_json::from_str::<Value>(&meta_text)
            .ok()
            .and_then(|v| v["url"].as_str().map(str::to_string))
            .ok_or_else(|| "WhatsApp media response had no download URL".to_string())?;
        if !allowed_media_download_url(&self.base_url, &download_url) {
            return Err("refused untrusted WhatsApp media download URL".into());
        }
        let resp = self
            .media_http
            .get(&download_url)
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| format!("cannot download WhatsApp image: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("WhatsApp image download returned HTTP {}", resp.status().as_u16()));
        }
        let bytes = read_bounded(resp, omakai_core::image::MAX_IMAGE_BYTES).await?;
        let part = omakai_core::image::load_image_bytes(&bytes).map_err(|e| format!("{e:#}"))?;
        Ok(ImageInput { path: None, data_base64: Some(part.data_base64), mime: Some(part.mime) })
    }

    async fn download_audio(&self, media_id: &str) -> Result<AudioInput, String> {
        if media_id.is_empty()
            || !media_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("invalid WhatsApp media id".into());
        }
        let meta_resp = self
            .media_http
            .get(format!("{}/{media_id}", self.base_url))
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| format!("cannot fetch WhatsApp media info: {e}"))?;
        let status = meta_resp.status().as_u16();
        let meta_text = meta_resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!("WhatsApp media lookup returned HTTP {status}"));
        }
        let download_url = serde_json::from_str::<Value>(&meta_text)
            .ok()
            .and_then(|v| v["url"].as_str().map(str::to_string))
            .ok_or_else(|| "WhatsApp media response had no download URL".to_string())?;
        if !allowed_media_download_url(&self.base_url, &download_url) {
            return Err("refused untrusted WhatsApp media download URL".into());
        }
        let resp = self
            .media_http
            .get(&download_url)
            .bearer_auth(&self.key)
            .send()
            .await
            .map_err(|e| format!("cannot download WhatsApp audio: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("WhatsApp audio download returned HTTP {}", resp.status().as_u16()));
        }
        let bytes = read_bounded(resp, omakai_core::audio::MAX_AUDIO_BYTES).await?;
        let part = tokio::task::spawn_blocking(move || omakai_core::audio::load_audio_bytes(&bytes))
            .await
            .map_err(|e| format!("audio processing task failed: {e}"))?
            .map_err(|e| format!("{e:#}"))?;
        Ok(AudioInput { path: None, data_base64: Some(part.data_base64), format: Some(part.format) })
    }
}

/// Only allow media downloads from Meta/WhatsApp HTTPS hosts on port 443, or from the exact
/// same origin as `base_url` (with loopback HTTP allowed only when `base_url` is loopback HTTP).
/// Rejects embedded URL userinfo (`user:pass@host`) and non-443 ports on Meta HTTPS hosts.
fn allowed_media_download_url(base_url: &str, url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Ok(base) = reqwest::Url::parse(base_url) else { return false };
    let Some(host) = parsed.host_str() else { return false };
    let host_lc = host.to_ascii_lowercase();
    if parsed.scheme() == "http" {
        return base.scheme() == "http"
            && matches!(base.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            && parsed.host_str() == base.host_str()
            && parsed.port_or_known_default() == base.port_or_known_default();
    }
    if parsed.scheme() != "https" {
        return false;
    }
    if base.scheme() == "https"
        && base.host_str().is_some_and(|bh| bh.eq_ignore_ascii_case(&host_lc))
        && parsed.port_or_known_default() == base.port_or_known_default()
    {
        return true;
    }
    if parsed.port_or_known_default() != Some(443) {
        return false;
    }
    host_lc == "api.whatsapp.com"
        || host_lc == "graph.facebook.com"
        || host_lc.ends_with(".fbsbx.com")
        || host_lc.ends_with(".fbcdn.net")
        || host_lc.ends_with(".whatsapp.net")
        || host_lc.ends_with(".whatsapp.com")
}

impl WhatsApp {
    /// Upload `bytes` and send them as a message of `kind` (`image` or `document`). A
    /// document carries its file name, which is what the chat shows for it.
    async fn send_media(&self, kind: &str, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        let _sending = self.send_lock.lock().await;
        let Some(user) = self.state.lock().await.cursor.user.clone() else {
            return Err(ChannelError::Temporary(
                "nobody has written to this agent yet, so there is nobody to answer".into(),
            ));
        };
        let id = self.upload(mime, filename, bytes, kind == "document").await?;
        pace(|s| &mut s.sends, &self.state, SENDS_PER_MINUTE).await;
        let formatted = to_whatsapp(caption.trim());
        let trimmed: String = formatted.chars().take(MAX_CAPTION).collect();
        let mut media = json!({ "id": id });
        if kind == "document" {
            media["filename"] = json!(filename);
        }
        if !trimmed.is_empty() {
            media["caption"] = json!(trimmed);
        }
        let mut body = json!({ "messaging_product": "whatsapp", "to": user, "type": kind });
        body[kind] = media;
        self.post("/messages", body).await
    }
}

#[async_trait]
impl Channel for WhatsApp {
    async fn receive(&self) -> Result<Vec<Inbound>, ChannelError> {
        pace(|s| &mut s.polls, &self.state, POLLS_PER_MINUTE).await;
        let offset = self.state.lock().await.cursor.offset;
        // Without an offset the service starts at now: what was written before the channel
        // was connected is not answered late.
        let mut url = format!("{}/updates?timeout={POLL_SECS}&limit=50", self.base_url);
        if let Some(offset) = offset {
            url.push_str(&format!("&offset={offset}"));
        }
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.key)
            .timeout(Duration::from_secs(POLL_SECS + 15))
            .send()
            .await
            .map_err(|e| ChannelError::Temporary(format!("could not reach WhatsApp: {e}")))?;
        let status = response.status().as_u16();
        if status == 204 {
            return Ok(Vec::new());
        }
        let text = response.text().await.map_err(|e| ChannelError::Temporary(format!("could not read WhatsApp's answer: {e}")))?;
        if status != 200 {
            return Err(poll_error(status, &text));
        }
        let body: Value = serde_json::from_str(&text).map_err(|e| ChannelError::Temporary(format!("WhatsApp sent something unreadable: {e}")))?;
        let batch = parse_updates(&body);

        enum PendingInbound {
            Ready(Inbound),
            Image(MediaRef),
            Audio(Audio),
        }

        let mut pending: Vec<PendingInbound> = Vec::new();
        let mut unreadable = false;
        let cursor = {
            let mut state = self.state.lock().await;
            for message in batch.messages {
                if state.cursor.seen.contains(&message.id) {
                    continue;
                }
                state.cursor.seen.push_back(message.id.clone());
                if state.cursor.seen.len() > 200 {
                    state.cursor.seen.pop_front();
                }
                state.cursor.user = Some(message.from);
                if let Some(text) = message.text {
                    state.last_message = Some(message.id);
                    pending.push(PendingInbound::Ready(Inbound::text(text)));
                } else if let Some(image) = message.image {
                    state.last_message = Some(message.id);
                    pending.push(PendingInbound::Image(image));
                } else if let Some(audio) = message.audio {
                    state.last_message = Some(message.id);
                    pending.push(PendingInbound::Audio(audio));
                } else if let Some(reaction) = message.reaction {
                    if state.last_message.is_none() {
                        state.last_message = Some(message.id);
                    }
                    let emoji = reaction.emoji.trim();
                    if emoji.is_empty() {
                        // Reaction removed by the user: ignore silently.
                    } else if let Some((_, approval_id)) = state
                        .approvals
                        .iter()
                        .rev()
                        .find(|(wamid, _)| wamid == &reaction.message_id)
                        .cloned()
                    {
                        if let Some(decision) = reaction_decision(emoji) {
                            pending.push(PendingInbound::Ready(Inbound {
                                text: String::new(),
                                images: Vec::new(),
                                audio: Vec::new(),
                                tainted: false,
                                approval_reply: Some((approval_id, decision)),
                                menu_command: None,
                                reply_context: None,
                            }));
                        }
                    } else {
                        pending.push(PendingInbound::Ready(Inbound::text(format!("[Reacted {emoji}]"))));
                    }
                } else {
                    state.last_message = Some(message.id);
                    unreadable = true;
                }
            }
            if batch.next_offset.is_some() {
                state.cursor.offset = batch.next_offset;
            }
            state.cursor.clone()
        };
        self.save(&cursor);
        let mut out = Vec::with_capacity(pending.len());
        let mut image_failed = false;
        let mut audio_failed = false;
        for item in pending {
            match item {
                PendingInbound::Ready(inbound) => out.push(inbound),
                PendingInbound::Image(media) => match self.download_image(&media.id).await {
                    Ok(image) => out.push(Inbound::with_images(media.caption.unwrap_or_default(), vec![image])),
                    Err(why) => {
                        tracing::warn!("could not download WhatsApp image: {why}");
                        image_failed = true;
                    }
                },
                PendingInbound::Audio(audio) => {
                    if self.native_audio {
                        match self.download_audio(&audio.id).await {
                            Ok(clip) => out.push(Inbound::with_audio(String::new(), vec![clip])),
                            Err(why) => {
                                tracing::warn!("could not download WhatsApp audio: {why}");
                                audio_failed = true;
                            }
                        }
                    } else {
                        match self.fetch_audio(&audio).await {
                            Ok((bytes, ext)) => match voice::transcribe_bytes(self.transcriber.as_deref(), &bytes, ext).await {
                                Ok(transcript) => out.push(Inbound::voice(voice::format_voice_inbound(&transcript, None))),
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
            }
        }
        if image_failed {
            let _ = self
                .send("Could not read that image. Send a PNG, JPEG, WebP, or GIF under 10 MiB.")
                .await;
        }
        if audio_failed {
            let _ = self
                .send("Could not read that audio clip. Send a WAV, OGG/Opus, MP3, or M4A clip under 25 MiB.")
                .await;
        }
        if unreadable {
            let _ = self.send("I can read text, image, and voice messages for now.").await;
        }
        Ok(out)
    }

    async fn send(&self, text: &str) -> Result<(), ChannelError> {
        self.send_text(&to_whatsapp(text)).await
    }

    /// The question holds the command being approved, and the person must read exactly
    /// what will run: converted, a `**`, a link or a line with `|` in the command would
    /// arrive as something else. The service has no buttons, so the answer is typed or
    /// given as a reaction on this message.
    async fn send_approval(&self, approval_id: &str, text: &str) -> Result<(), ChannelError> {
        if let Some(wamid) = self.send_text_id(text).await? {
            let mut state = self.state.lock().await;
            state.approvals.push_back((wamid, approval_id.to_string()));
            while state.approvals.len() > 32 {
                state.approvals.pop_front();
            }
        }
        Ok(())
    }

    fn begin_turn(&self) {
        self.live_link_sent.store(false, Ordering::Release);
    }

    async fn send_preview(&self, preview: &Preview) -> Result<(), ChannelError> {
        let _sending = self.send_lock.lock().await;
        let Some(user) = self.state.lock().await.cursor.user.clone() else {
            return Err(ChannelError::Temporary(
                "nobody has written to this agent yet, so there is nobody to answer".into(),
            ));
        };
        let id = self.upload("image/jpeg", "page.jpg", &preview.jpeg, false).await?;
        pace(|s| &mut s.sends, &self.state, SENDS_PER_MINUTE).await;
        let base_caption = preview.caption();
        let include_live = preview.live_url.is_some() && !self.live_link_sent.swap(true, Ordering::AcqRel);
        let full_caption = match (&preview.live_url, include_live) {
            (Some(url), true) => format!("{base_caption}\nOpen browser: {url}"),
            _ => base_caption,
        };
        let caption: String = full_caption.chars().take(MAX_CAPTION).collect();
        self.post("/messages", json!({ "messaging_product": "whatsapp", "to": user, "type": "image", "image": { "id": id, "caption": caption } })).await
    }

    /// Send the Secure Store prompt unconverted so the URL and prompt arrive intact.
    async fn send_secret_card(&self, request: &SecretRequest, url: Option<&str>) -> Result<(), ChannelError> {
        self.send_text(&default_secret_message(request, url)).await
    }

    async fn send_image(&self, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        self.send_media("image", mime, filename, bytes, caption).await
    }

    async fn send_file(&self, mime: &str, filename: &str, bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        self.send_media("document", mime, filename, bytes, caption).await
    }

    async fn send_voice(&self, mime: &str, filename: &str, bytes: &[u8]) -> Result<(), ChannelError> {
        let _sending = self.send_lock.lock().await;
        let Some(user) = self.state.lock().await.cursor.user.clone() else {
            return Err(ChannelError::Temporary(
                "nobody has written to this agent yet, so there is nobody to answer".into(),
            ));
        };
        let id = self.upload(mime, filename, bytes, false).await?;
        pace(|s| &mut s.sends, &self.state, SENDS_PER_MINUTE).await;
        self.post("/messages", json!({ "messaging_product": "whatsapp", "to": user, "type": "audio", "audio": { "id": id } }))
            .await
    }

    async fn working(&self) {
        let Some(id) = self.state.lock().await.last_message.clone() else { return };
        let body = json!({ "messaging_product": "whatsapp", "status": "read", "message_id": id, "typing_indicator": { "type": "text" } });
        if let Err(e) = self.post("/statuses", body).await {
            tracing::debug!("could not show typing in WhatsApp: {e}");
        }
    }

    fn working_interval(&self) -> Option<Duration> {
        // WhatsApp's typing indicator expires after ~25 seconds.
        Some(Duration::from_secs(20))
    }

    fn max_len(&self) -> usize {
        MAX_LEN
    }
}

/// Markdown as the model writes it, in WhatsApp's own marks: `**bold**` is `*bold*`, a
/// heading is a bold line, a link is its text and address, and pipe tables become readable
/// mobile blocks. Code is left as it is. Only for what the model wrote: an approval
/// question is sent as it is.
pub fn to_whatsapp(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut fenced = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if fenced {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        if let Some((table, end)) = markdown::table(&lines, i) {
            match table {
                Some(table) => out.extend(table.lines(inline, |cell| format!("*{cell}*"))),
                // Rows that do not fit the header: as written, so that no cell is lost.
                None => out.extend(lines[i..end].iter().map(|line| line.to_string())),
            }
            i = end;
            continue;
        }
        out.push(match markdown::heading(line) {
            Some(title) => {
                let title = inline(title);
                // WhatsApp cannot put one mark inside another: a title with marks of its
                // own keeps those and goes without the bold.
                if title.contains('*') { title } else { format!("*{title}*") }
            }
            None => inline(line),
        });
        i += 1;
    }
    out.join("\n")
}

fn inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            // Code goes through whole, with its backticks; a run that is never closed is
            // only backticks.
            let end = match markdown::code_span(&chars, i) {
                Some((_, _, after)) => after,
                None => i + markdown::backticks(&chars, i),
            };
            out.extend(&chars[i..end]);
            i = end;
        } else if (c == '*' || c == '~') && chars.get(i + 1) == Some(&c) {
            out.push(c);
            i += 2;
        } else if let Some((label, address, after)) = markdown::link(&chars, i) {
            // [text](address) becomes "text (address)"; anything else in brackets stays.
            out.push_str(&if label == address { address } else { format!("{label} ({address})") });
            i = after;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_documented_update() {
        let body = json!({
            "object": "whatsapp_agent_platform",
            "entry": [{ "id": "123456789", "changes": [{ "field": "messages", "value": {
                "messaging_product": "whatsapp",
                "contacts": [{ "wa_id": "user:50972923564215", "profile": { "name": "Alex" } }],
                "messages": [
                    { "from": "user:50972923564215", "id": "wamid.A", "timestamp": "1736844652", "type": "text", "text": { "body": "Hello agent" } },
                    { "from": "user:50972923564215", "id": "wamid.B", "timestamp": "1736844653", "type": "image", "image": { "id": "m1" } },
                    { "from": "user:50972923564215", "id": "wamid.C", "timestamp": "1736844654", "type": "reaction", "reaction": { "message_id": "wamid.PREV", "emoji": "👍" } },
                    { "from": "user:50972923564215", "id": "wamid.D", "timestamp": "1736844655", "type": "reaction", "reaction": { "message_id": "wamid.PREV", "emoji": "" } }
                ],
                "statuses": []
            }}]}],
            "next_offset": 1287
        });
        let batch = parse_updates(&body);
        assert_eq!(batch.next_offset, Some(1287));
        assert_eq!(batch.messages[0], Message { id: "wamid.A".into(), from: "user:50972923564215".into(), text: Some("Hello agent".into()), reaction: None, image: None, audio: None, kind: "text".into() });
        assert_eq!(batch.messages[1].text, None);
        assert_eq!(batch.messages[1].reaction, None);
        assert_eq!(
            batch.messages[2].reaction,
            Some(Reaction { message_id: "wamid.PREV".into(), emoji: "👍".into() })
        );
        assert_eq!(
            batch.messages[3].reaction,
            Some(Reaction { message_id: "wamid.PREV".into(), emoji: String::new() })
        );
    }

    #[test]
    fn allowed_media_download_url_rejects_userinfo_and_non_443_ports() {
        assert!(allowed_media_download_url(BASE_URL, "https://lookaside.fbsbx.com/a/b"));
        assert!(allowed_media_download_url(BASE_URL, "https://mmg.whatsapp.net/v/1"));
        assert!(allowed_media_download_url("http://127.0.0.1:12345", "http://127.0.0.1:12345/media/1"));
        // Reject embedded userinfo and non-443 ports on Meta HTTPS hosts.
        assert!(!allowed_media_download_url(BASE_URL, "https://user:pass@mmg.whatsapp.net/v/1"));
        assert!(!allowed_media_download_url(BASE_URL, "https://user@lookaside.fbsbx.com/a/b"));
        assert!(!allowed_media_download_url(BASE_URL, "https://mmg.whatsapp.net:8443/v/1"));
        assert!(!allowed_media_download_url(BASE_URL, "https://api.whatsapp.com:8443/media/1"));
        assert!(!allowed_media_download_url(BASE_URL, "http://127.0.0.1:12345/media/1"));
        assert!(!allowed_media_download_url(BASE_URL, "https://evil.example/steal"));
    }

    #[test]
    fn reaction_emojis_map_to_approval_decisions() {
        assert_eq!(reaction_decision("👍"), Some(Decision::Allow));
        assert_eq!(reaction_decision("👍🏽"), Some(Decision::Allow));
        assert_eq!(reaction_decision("✅"), Some(Decision::Allow));
        assert_eq!(reaction_decision("❤️"), Some(Decision::AllowSession));
        assert_eq!(reaction_decision("⭐"), Some(Decision::AllowSession));
        assert_eq!(reaction_decision("👎"), Some(Decision::Deny));
        assert_eq!(reaction_decision("👎🏻"), Some(Decision::Deny));
        assert_eq!(reaction_decision("❌"), Some(Decision::Deny));
        assert_eq!(reaction_decision("😂"), None);
        assert_eq!(reaction_decision(""), None);
    }

    #[test]
    fn a_rejected_key_is_not_retried() {
        let body = r#"{"error":{"message":"(#100) Invalid parameter","type":"OAuthException","code":100}}"#;
        assert!(matches!(poll_error(400, body), ChannelError::Unauthorized(_)));
        assert!(matches!(poll_error(401, "{}"), ChannelError::Unauthorized(_)));
        assert!(matches!(poll_error(409, r#"{"error":{"code":1752041}}"#), ChannelError::Temporary(_)));
        assert!(matches!(poll_error(429, r#"{"error":{"code":130429}}"#), ChannelError::Temporary(_)));
        assert!(matches!(poll_error(500, "oops"), ChannelError::Temporary(_)));
        // A too long message also answers 400 with code 100: that is not the key.
        assert!(matches!(send_error(400, body), ChannelError::Temporary(_)));
    }

    #[test]
    fn markdown_becomes_whatsapp_marks() {
        assert_eq!(to_whatsapp("**Done.** Theme is `nord`."), "*Done.* Theme is `nord`.");
        assert_eq!(to_whatsapp("## Disk\n- ~~old~~ new"), "*Disk*\n- ~old~ new");
        assert_eq!(to_whatsapp("See [the docs](https://example.org/a) now"), "See the docs (https://example.org/a) now");
        assert_eq!(to_whatsapp("```\nls **x**\n```"), "```\nls **x**\n```");
        assert_eq!(to_whatsapp("run `a **b**` [x]"), "run `a **b**` [x]");
        let table = "| Model | Context | Input | Speed |\n|---|---|---|---|\n| Qwen3.5 9B | 32K | $0.09 | 85 tok/s |\n| Gemma 4 | 128K | $0.09 | — |";
        assert_eq!(
            to_whatsapp(table),
            "*Qwen3.5 9B*\nContext: 32K · Input: $0.09 · Speed: 85 tok/s\n\n*Gemma 4*\nContext: 128K · Input: $0.09"
        );
    }

    #[test]
    fn a_two_column_table_keeps_what_its_header_says() {
        let pair = "| Key | Value |\n|---|---|\n| Host | `example.org` |\n| Port | — |";
        assert_eq!(to_whatsapp(pair), "• Key: Host · Value: `example.org`\n• Key: Port");
        let change = "| Before | After |\n|---|---|\n| **nord** | gruvbox |";
        assert_eq!(to_whatsapp(change), "• Before: *nord* · After: gruvbox");
    }

    #[test]
    fn a_table_cell_keeps_a_pipe_in_code_and_an_escaped_one() {
        let table = "| Command | Means | Note |\n|---|---|---|\n| `ls | wc -l` | count | a \\| b |";
        assert_eq!(to_whatsapp(table), "*`ls | wc -l`*\nMeans: count · Note: a | b");
    }

    #[test]
    fn a_table_with_uneven_rows_is_sent_as_written() {
        let uneven = "Sizes:\n| Name | Size |\n|---|---|\n| a | 1 | **extra** |\n| b | 2 |\ndone";
        assert_eq!(to_whatsapp(uneven), uneven);
        let no_first = "| Name | Size |\n|---|---|\n| | 1 |";
        assert_eq!(to_whatsapp(no_first), no_first);
    }

    #[test]
    fn links_code_and_headings_keep_their_edges() {
        assert_eq!(
            to_whatsapp("See [Rust](https://example.org/Rust_(language)) now"),
            "See Rust (https://example.org/Rust_(language)) now"
        );
        assert_eq!(to_whatsapp("Use ``a ` **b**`` and `c`"), "Use ``a ` **b**`` and `c`");
        assert_eq!(to_whatsapp("an open ``tick and **bold**"), "an open ``tick and *bold*");
        assert_eq!(to_whatsapp("# *a* and *b*"), "*a* and *b*");
        assert_eq!(to_whatsapp("## **Summary**"), "*Summary*");
        assert_eq!(to_whatsapp("Edit __init__.py"), "Edit __init__.py");
    }
}
