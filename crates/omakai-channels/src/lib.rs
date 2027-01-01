//! Channels: ways to talk to Omakai from outside the desktop, such as a WhatsApp or Telegram chat.
//! A channel carries text in and out. A message becomes an ordinary turn in the daemon; an
//! approval becomes a question in the chat that is answered with yes or no. While the agent
//! works in the browser, the chat is also sent a picture of the page, where the service
//! takes pictures.

mod manager;
mod markdown;
mod multipart;
pub mod runner;
pub mod store;
pub mod telegram;
pub mod voice;
pub mod whatsapp;

pub use manager::{
    LinkButton, MAX_FILE_BYTES, MAX_IMAGE_BYTES, MAX_SEND_BUTTONS, Manager, send_buttons_to,
    send_buttons_to_in_dirs, send_file_bytes_to, send_file_bytes_to_in_dirs, send_file_to, send_file_to_in_dirs,
    send_image_bytes_to, send_image_bytes_to_in_dirs, send_image_to, send_image_to_in_dirs, send_to, send_to_in_dirs,
};
pub use runner::{Runner, split_message};

/// How a transport should deliver a live turn progress card update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressUpdate {
    /// Create a silent live progress card (storing its message id) or edit the active card in place.
    Live,
    /// Finalize an already-open live card in place and clear its tracked message id; no-op when none is open.
    SealOpen,
    /// Ensure the card is visible and immediately sealed in one request: edit and clear if open,
    /// or send one silent message without tracking its message id if not yet open.
    OpenAndSeal,
}

use async_trait::async_trait;
use omakai_core::CancellationToken;
pub use omakai_core::ReplyQuote;
use omakai_proto::{AudioInput, Decision, Event, ImageInput, PromptParams, Reply, SecretRequest};
use tokio::sync::mpsc;

/// One message (or bound inline button tap) from the person on the other end.
#[derive(Debug, Clone, PartialEq)]
pub struct Inbound {
    pub text: String,
    /// Optional images attached to this message (validated PNG/JPEG/WebP/GIF as base64).
    pub images: Vec<ImageInput>,
    /// Optional audio clips attached to this message (validated and normalized to WAV base64).
    pub audio: Vec<AudioInput>,
    /// True when this message came from untrusted transcribed audio (e.g. a channel voice note),
    /// so the session is tainted and spoken words can never grant session-wide approval.
    pub tainted: bool,
    /// Set when an inline approval button (e.g. Telegram callback) was tapped, binding the
    /// decision strictly to the `approval_id` on that button.
    pub approval_reply: Option<(String, Decision)>,
    /// Set when an inline menu button (e.g. Telegram `/spaces` callback) was tapped; never
    /// falls through to approvals or chat prompts.
    pub menu_command: Option<String>,
    /// Optional trusted excerpt of an earlier chat message the person replied to.
    pub reply_context: Option<ReplyQuote>,
}

impl Inbound {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            audio: Vec::new(),
            tainted: false,
            approval_reply: None,
            menu_command: None,
            reply_context: None,
        }
    }

    pub fn voice(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            audio: Vec::new(),
            tainted: true,
            approval_reply: None,
            menu_command: None,
            reply_context: None,
        }
    }

    pub fn with_images(text: impl Into<String>, images: Vec<ImageInput>) -> Self {
        Self {
            text: text.into(),
            images,
            audio: Vec::new(),
            tainted: false,
            approval_reply: None,
            menu_command: None,
            reply_context: None,
        }
    }

    pub fn with_audio(text: impl Into<String>, audio: Vec<AudioInput>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            audio,
            tainted: false,
            approval_reply: None,
            menu_command: None,
            reply_context: None,
        }
    }

    pub fn with_reply_context(mut self, ctx: Option<ReplyQuote>) -> Self {
        self.reply_context = ctx;
        self
    }
}

/// Read an HTTP response body into memory while enforcing a hard byte limit.
pub(crate) async fn read_bounded(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!("attachment exceeds {} MiB limit", max_bytes / (1024 * 1024)));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("download interrupted: {e}"))? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("attachment exceeds {} MiB limit", max_bytes / (1024 * 1024)));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Summary of one Space, for `/spaces` in a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceSummary {
    pub name: String,
    pub description: String,
    pub artifacts: usize,
}

/// Summary of one artifact inside a Space, for `/spaces <space>` in a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactSummary {
    pub space: String,
    pub name: String,
    pub format: String,
    pub version: u32,
}

/// Action attached to a channel menu item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    /// Send a channel command back into the runner when tapped/selected (e.g. `"/spaces notes"`).
    Command(String),
    /// Open an HTTPS viewer page hosted by Omakai itself (Telegram Mini App `web_app` button in
    /// private chats on the daemon's own live origin; WhatsApp clickable URL).
    OpenUrl(String),
    /// Open an external HTTPS URL supplied via `omakai channel send --button-url` (Telegram Mini
    /// App `web_app` button only in private chats when the URL's origin is in `mini_app_origins`
    /// or the daemon's live origin; otherwise a standard `"url"` button with host suffix).
    ExternalUrl(String),
}

/// One interactive option in a channel menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub action: MenuAction,
}

/// A picture of the web page the agent is on, to show in the chat.
#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub title: String,
    /// The page's host only: a full address can hold a token.
    pub host: String,
    pub jpeg: Vec<u8>,
    /// A link to the live view of the browser, for this turn of this channel only. Whoever
    /// opens it can watch the page, so it is sent to the chat and never logged.
    pub live_url: Option<String>,
}

impl Preview {
    /// The line or two under the picture.
    pub fn caption(&self) -> String {
        if self.title.is_empty() { self.host.clone() } else { format!("{}\n{}", self.title, self.host) }
    }
}

#[derive(Debug)]
pub enum ChannelError {
    /// The service refused the key: asking again will not help until the user fixes it.
    Unauthorized(String),
    /// Anything that may pass: the network, the service being down.
    Temporary(String),
}

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(m) | Self::Temporary(m) => f.write_str(m),
        }
    }
}

/// The connection to one chat service.
#[async_trait]
pub trait Channel: Send + Sync {
    /// Wait for messages. Returns an empty list when the wait ran out with nothing new.
    async fn receive(&self) -> Result<Vec<Inbound>, ChannelError>;
    async fn send(&self, text: &str) -> Result<(), ChannelError>;
    /// Ask for approval in the chat (channels with inline buttons like Telegram can attach
    /// Allow / Always / Deny controls; default sends plain text). `text` holds the command
    /// being decided on, so it must arrive character for character: a client whose `send`
    /// converts Markdown overrides this to send `text` unconverted.
    async fn send_approval(&self, _approval_id: &str, text: &str) -> Result<(), ChannelError> {
        self.send(text).await
    }
    /// Ask for approval when `allows_always` controls whether a session-wide "Always" button
    /// may be offered (`false` for tainted sessions, `always_ask` tools, or Omakai self-config).
    async fn send_approval_with_options(
        &self,
        approval_id: &str,
        text: &str,
        _allows_always: bool,
    ) -> Result<(), ChannelError> {
        self.send_approval(approval_id, text).await
    }
    /// Show a picture of the page the agent is on. The default is for a service that takes
    /// no pictures: nothing is sent.
    async fn send_preview(&self, _preview: &Preview) -> Result<(), ChannelError> {
        Ok(())
    }
    /// Prompt the user to enter a credential privately (never in chat text). When `url` is
    /// `Some`, it is a single-use HTTPS link to the local Secure Store form and must never
    /// be logged.
    async fn send_secret_card(&self, request: &SecretRequest, url: Option<&str>) -> Result<(), ChannelError> {
        let text = default_secret_message(request, url);
        self.send(&text).await
    }

    /// Send a message with interactive choices. Transports with inline buttons (Telegram)
    /// render callback / Mini App buttons; others render a numbered or linked plain-text list.
    async fn send_menu(&self, text: &str, items: &[MenuItem]) -> Result<(), ChannelError> {
        for part in split_message(&format_text_menu(text, items), self.max_len()) {
            self.send(&part).await?;
        }
        Ok(())
    }

    /// Whether `send_menu` shows choices as buttons to tap. Where it does not, the runner
    /// reads a number sent right after a menu as a choice from it.
    fn menu_buttons(&self) -> bool {
        false
    }

    /// Send a standalone image (e.g. a generated chart) with an optional caption.
    /// Defaults to sending the caption text for transports that do not accept image uploads.
    async fn send_image(&self, _mime: &str, _filename: &str, _bytes: &[u8], caption: &str) -> Result<(), ChannelError> {
        if caption.trim().is_empty() {
            Ok(())
        } else {
            self.send(caption).await
        }
    }
    /// Send a file as it is (a PDF, a spreadsheet, an archive) with an optional caption.
    /// The default is for a service that takes no files: it fails, because a caption sent
    /// alone would read as if the file had arrived.
    async fn send_file(&self, _mime: &str, _filename: &str, _bytes: &[u8], _caption: &str) -> Result<(), ChannelError> {
        Err(ChannelError::Temporary("this kind of channel cannot send files".into()))
    }
    /// Send a synthesized voice reply (OGG/Opus audio). Defaults to a no-op on transports
    /// that do not support voice notes.
    async fn send_voice(&self, _mime: &str, _filename: &str, _bytes: &[u8]) -> Result<(), ChannelError> {
        Ok(())
    }
    /// Whether this transport renders an in-place live turn progress card.
    fn supports_progress(&self) -> bool {
        false
    }
    /// Deliver or seal the active live turn progress card according to `mode`.
    async fn send_progress(&self, _text: &str, _mode: ProgressUpdate) -> Result<(), ChannelError> {
        Ok(())
    }
    /// Called at the start of each new turn so channels can reset per-turn state (such as
    /// tracking a single in-place browser preview or live progress card).
    fn begin_turn(&self) {}
    /// Show that an answer is being worked on, where the service can.
    async fn working(&self) {}
    /// How often to show [`Self::working`] again while a turn is being worked on: a little
    /// less than the time the service keeps the mark up. `None` shows it when the turn
    /// starts and when a question was answered, and no more.
    fn working_interval(&self) -> Option<std::time::Duration> {
        None
    }
    /// Longest message the service takes, in characters.
    fn max_len(&self) -> usize {
        4000
    }
}

/// What a channel needs from the daemon.
#[async_trait]
pub trait Host: Send + Sync {
    /// Run one turn for the channel named `channel`. Its events arrive on `events` while
    /// it runs. A session the turn starts is kept as that channel's.
    async fn prompt(&self, channel: &str, params: PromptParams, events: mpsc::Sender<Event>, cancel: CancellationToken) -> Result<Reply, String>;
    /// Answer a pending approval. False when it is no longer pending.
    fn answer(&self, approval_id: &str, decision: Decision) -> bool;
    /// Current global desktop approval mode, so `/mode` can report the effective mode.
    fn approval_mode(&self) -> omakai_proto::ApprovalMode {
        omakai_proto::ApprovalMode::Ask
    }
    /// Hand a follow-up message to the turn `channel` is running in `session`, which reads
    /// it before its next step. False when it was not taken: no turn of this channel is
    /// running there, or the turn holds as many messages as it takes.
    fn steer(&self, _channel: &str, _session: &str, _text: &str) -> bool {
        false
    }
    /// Take back the messages that turn has not read yet.
    fn unsteer(&self, _channel: &str, _session: &str) -> Vec<String> {
        Vec::new()
    }
    /// A picture of the page the agent's browser is on for `channel`, when `channel` owns
    /// the browser and there is one to show.
    async fn browser_preview(&self, _channel: &str) -> Option<Preview> {
        None
    }
    /// A turn of `channel` began that may show the browser. Until `browser_turn_ended`,
    /// `browser_live_url` may give that channel a link to watch it. `may_control` is false
    /// for a read-only channel: its link watches and stops, and changes nothing.
    fn browser_turn_started(&self, _channel: &str, _cancel: CancellationToken, _may_control: bool) {}
    /// The turn finished. A normal turn keeps the conversation's live view open so the user
    /// can watch or guide the browser between turns; a cancelled turn ends it immediately.
    fn browser_turn_ended(&self, _channel: &str) {}
    /// The conversation ended (e.g. `/new`, `stop`, or channel shutdown): its live view ends
    /// immediately.
    fn browser_session_ended(&self, _channel: &str) {}
    /// The link to the live view for the running turn of `channel`, when the daemon offers
    /// one. It must not wait on anything.
    fn browser_live_url(&self, _channel: &str) -> Option<String> {
        None
    }
    /// Mint or reuse a live browser view link for `channel` on demand (e.g. `/browser` even
    /// while idle between turns). Defaults to [`Self::browser_live_url`].
    async fn ensure_browser_live_url(&self, channel: &str, _may_control: bool) -> Option<String> {
        self.browser_live_url(channel)
    }
    /// True when the live browser viewer is active and currently busy in another conversation.
    fn browser_live_busy(&self, _channel: &str) -> bool {
        false
    }
    /// True when `[browser] share_mode = "view"` restricts live browser links to watch-only.
    fn browser_live_watch_only(&self) -> bool {
        false
    }
    /// Global `[channels.telegram] mini_app_origins` configured in `config.toml`.
    fn global_telegram_mini_app_origins(&self) -> Vec<String> {
        Vec::new()
    }
    /// Canonical `https://host[:port]` origin of the daemon's own live viewer server, if active.
    fn live_public_origin(&self) -> Option<String> {
        None
    }
    /// True when the daemon's HTTPS live browser viewer (`--tailscale` or `live_public_url`) is
    /// active, allowing `/browser` and `browser__share_live` even when `previews = false`.
    fn browser_live_enabled(&self) -> bool {
        self.live_public_origin().is_some()
    }
    /// True while the person on `channel` is actively watching the live browser view.
    /// Channels skip static chat snapshot photos while true.
    fn browser_has_live_viewer(&self, _channel: &str) -> bool {
        false
    }
    /// What the live view says the agent is doing (e.g. "Opening example.org...").
    fn set_browser_activity(&self, _status: &str) {}
    /// A single-use HTTPS link to the local Secure Store form for a pending `vault__request`.
    fn secret_entry_url(&self, _channel: &str, _request: &SecretRequest) -> Option<String> {
        None
    }
    /// Invalidate any pending mobile Secure Store link for `request_id`.
    fn revoke_secret_url(&self, _request_id: &str) {}
    /// List existing Spaces (for `/spaces`).
    fn list_spaces(&self) -> Vec<SpaceSummary> {
        Vec::new()
    }
    /// List artifacts in one Space (for `/spaces <name>`). Returns `None` if no such Space exists.
    fn list_space_artifacts(&self, _space: &str) -> Option<Vec<ArtifactSummary>> {
        None
    }
    /// Mint (or reuse) an HTTPS viewer link (`/a/<token>`) for one Space and optional artifact file.
    fn artifact_view_url(&self, _channel: &str, _space: &str, _file: Option<&str>) -> Option<String> {
        None
    }
    /// End every artifact viewer link made for `channel`: its conversation started fresh, or
    /// its loop is stopping (the channel was removed or disabled, or the daemon is stopping).
    fn revoke_artifact_links(&self, _channel: &str) {}
    /// Mint (or reuse) an HTTPS live desktop + voice link (`/d/<token>`) for `channel`.
    fn desktop_view_url(&self, _channel: &str, _may_control: bool) -> Option<String> {
        None
    }
    /// End every live desktop link made for `channel`.
    fn revoke_desktop_links(&self, _channel: &str) {}
    /// The conversation `session` will not be continued (`/new`, a change of mode that
    /// starts fresh, or too long a silence): what was kept for that session alone, such as
    /// a secret entered "for this session only", goes now.
    fn session_ended(&self, _session: &str) {}
    /// A turn of `channel` in `session` ended well. When it asked for a model switch, this
    /// waits for the switch, which runs once no turn holds the model, and says what the
    /// chat gets next. `None` at once when no switch was asked for.
    async fn after_turn(&self, _channel: &str, _session: &str) -> Option<AfterTurn> {
        None
    }
    /// Whether channels should forward voice notes directly as native `input_audio` WAV clips
    /// (`[voice] native_audio = true`) instead of transcribing them locally with `superwhisper`.
    fn native_audio(&self) -> bool {
        false
    }
    /// Synthesize a spoken OGG/Opus voice reply when `[voice.tts]` is enabled.
    /// Returns `None` when TTS is disabled or synthesis fails.
    async fn synthesize_voice(&self, _text: &str) -> Option<Vec<u8>> {
        None
    }
}

/// What follows a turn that asked for a model switch, once the switch is over.
#[derive(Debug, Clone, PartialEq)]
pub enum AfterTurn {
    /// The new model runs: start one more turn with this message, as any of the channel's
    /// turns, so the work goes on with the channel's own mode.
    Continue(String),
    /// The switch did not happen: say this in the chat.
    Tell(String),
}

/// Format a menu for text-only channels such as WhatsApp.
pub fn format_text_menu(text: &str, items: &[MenuItem]) -> String {
    if items.is_empty() {
        return text.to_string();
    }
    let mut lines = vec![text.to_string()];
    let mut num = 1usize;
    for item in items {
        match &item.action {
            MenuAction::Command(_) => {
                lines.push(format!("{num}. {}", item.label));
                num += 1;
            }
            MenuAction::OpenUrl(url) | MenuAction::ExternalUrl(url) => {
                lines.push(format!("- {} — {url}", item.label));
            }
        }
    }
    lines.join("\n")
}

/// Plain-text fallback for a Secure Store prompt, with or without a mobile HTTPS entry link.
pub fn default_secret_message(request: &SecretRequest, url: Option<&str>) -> String {
    match url {
        Some(u) => format!(
            "Secure Store — {}\nNever type passwords in chat. Enter credentials privately here: {u}\nOr reply stop to cancel.",
            request.prompt
        ),
        None => format!(
            "Omakai needs a secret ({}). Never type passwords in chat — open `omakai` on your desktop to enter it securely, or reply `stop` to cancel.",
            request.prompt
        ),
    }
}
