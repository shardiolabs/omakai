//! One channel's loop: wait for a message, run it as a turn, send the answer back. While
//! a turn runs the loop keeps listening, because the next message may be the answer to an
//! approval or a request to stop.

use crate::{AfterTurn, Channel, ChannelError, Host, Inbound, MenuAction, MenuItem};
use omakai_core::CancellationToken;
use omakai_proto::{Approval, ApprovalMode, Asking, AudioInput, Decision, Event, ImageInput, PromptParams, Reply};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;

/// What `omakai channel list` shows about a running channel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Live {
    /// `connecting`, `connected`, `key rejected` or `unreachable`.
    pub state: String,
    pub detail: Option<String>,
    pub messages: u64,
    pub(crate) mode_override: Option<ApprovalMode>,
    // A web command can start a new conversation while a chat or web turn is still running.
    pub(crate) generation: u64,
    /// Set when `browser__share_live` or `/browser` delivered a live browser link externally.
    pub(crate) live_link_sent: bool,
}

impl Live {
    pub(crate) fn asking(&self, read_only: bool, initial: ApprovalMode) -> Asking {
        if read_only {
            return Asking::ReadOnly;
        }
        match self.mode_override.unwrap_or(initial) {
            ApprovalMode::Ask => Asking::Ask,
            ApprovalMode::Auto => Asking::Auto,
            ApprovalMode::Bypass => Asking::Never,
        }
    }

    pub(crate) fn forget_session(&mut self, path: &Path, host: &dyn Host) -> std::io::Result<()> {
        let id = match std::fs::read_to_string(path) {
            Ok(id) => id,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e);
        }
        self.generation += 1;
        self.live_link_sent = false;
        if !id.trim().is_empty() {
            host.session_ended(id.trim());
        }
        Ok(())
    }

    pub(crate) fn remember(&self, path: &Path, generation: u64, session: &str) -> std::io::Result<()> {
        if self.generation == generation {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, session)?;
        }
        Ok(())
    }
}

/// Callback that persists a channel's updated approval mode (`ask`, `auto`, or `bypass`).
pub type OnModeFn = Arc<dyn Fn(ApprovalMode) -> Result<(), String> + Send + Sync>;

pub struct Runner {
    pub name: String,
    pub channel: Arc<dyn Channel>,
    pub host: Arc<dyn Host>,
    pub mode: ApprovalMode,
    /// When true, every state-changing approval is denied automatically without prompting.
    pub read_only: bool,
    /// Send a picture of the page while the agent works in the browser.
    pub previews: bool,
    /// Where the conversation's session id is kept between messages and restarts.
    pub session_file: PathBuf,
    pub new_session_after: Duration,
    pub live: Arc<Mutex<Live>>,
    /// Longest wait between attempts while the service cannot be reached.
    pub max_backoff: Duration,
    /// Writes the updated approval mode (`ask`, `auto`, or `bypass`) to the channel's file when
    /// `/mode <mode>` is sent in a writable chat. Read-only channels are never changed here.
    pub on_mode: Option<OnModeFn>,
}

/// One queued message (text and optional attached images/audio) waiting for the current turn to end.
#[derive(Debug, Clone)]
struct QueuedItem {
    text: String,
    images: Vec<ImageInput>,
    audio: Vec<AudioInput>,
    tainted: bool,
}

impl QueuedItem {
    fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), images: Vec::new(), audio: Vec::new(), tainted: false }
    }

    fn from_parts(text: impl Into<String>, images: Vec<ImageInput>, audio: Vec<AudioInput>, tainted: bool) -> Self {
        Self { text: text.into(), images, audio, tainted }
    }
}

/// What the loop keeps for a chat beside its running turn.
#[derive(Default)]
struct Conversation {
    /// Commands sent while a turn runs, and anything sent after one, in the order sent.
    queued_commands: VecDeque<QueuedItem>,
    /// Plain messages the running turn did not take: they run as the next prompt.
    fallback_prompts: Vec<String>,
    /// The numbered menu a bare number still answers.
    pending_menu: Option<TextMenu>,
    /// Whether this conversation's chat was sent a link to the live view. Only then does
    /// an idle `stop` mean "close it".
    live_link_sent: bool,
    /// Whether this conversation's chat was sent a link to the live desktop (`/d/<token>`).
    desktop_link_sent: bool,
    /// What was sent after `stop`, while the stopped turn was still ending. It runs once
    /// the turn is gone: a stop clears what waited before it, not what was said after it.
    after_stop: VecDeque<QueuedItem>,
}

enum Note {
    Event(Event),
    Done(Result<Reply, String>),
    /// What follows a turn that asked for a model switch.
    After(AfterTurn),
}

struct Turn {
    generation: u64,
    cancel: CancellationToken,
    /// Session id of this turn once `Event::Session` arrives (used for live steering).
    session: Option<String>,
    /// Follow-up plain messages received while starting the turn before `Event::Session` arrived.
    pending_steers: Vec<String>,
    /// Messages the turn accepted and handed back unread. They run as the next prompt
    /// when the turn ends well; when it fails, the person is told they were not taken up.
    returned: Vec<String>,
    asking: Option<Approval>,
    /// Running tool calls that change what the browser shows, by call id.
    browsing: HashSet<String>,
    /// Running `browser__close_live` call ids.
    close_live_calls: HashSet<String>,
    /// True once the model explicitly signalled that the browser task is complete.
    close_live: bool,
    last_preview: Option<Instant>,
    /// The picture being taken and sent. It runs beside the loop, so a stop or an approval
    /// never waits for a slow page or a slow upload. It ends with whether the chat got one
    /// carrying the live link.
    picture: Option<tokio::task::JoinHandle<bool>>,
    /// The page changed again too soon after a picture: the answer must not arrive while
    /// the chat still shows the page before.
    preview_due: bool,
    /// True once this turn has used any browser tool.
    used_browser: bool,
    /// Pending `vault__request` ids whose mobile links must be revoked if the turn ends early.
    pending_secrets: Vec<String>,
    /// True while waiting for the person to enter a requested secret.
    waiting_secret: bool,
    /// The approval the turn waits on, whether or not its question reached the chat: it
    /// may be answered on the desktop hours later, and nothing is being worked on until then.
    waiting_approval: Option<String>,
    /// True when this turn began with inbound voice/audio (triggers optional TTS voice reply).
    had_audio: bool,
    /// When the next typing-indicator refresh is due, if the transport uses one.
    next_typing: Option<tokio::time::Instant>,
    /// The refresh on its way. One at a time, so a slow service never has calls piling up.
    typing: Option<tokio::task::JoinHandle<()>>,
}

/// The browser tools after which the page may look different. Reading a page changes
/// nothing, so it sends no picture.
const PAGE_CHANGING: [&str; 6] = [
    "browser__navigate",
    "browser__click",
    "browser__type",
    "browser__fill_login",
    "browser__press",
    "browser__history",
];
/// Services allow about a dozen messages a minute, and the answer needs room among them.
const PREVIEW_GAP: Duration = Duration::from_secs(6);
/// A page that was just told to load or scroll needs a moment to paint.
const PREVIEW_SETTLE: Duration = Duration::from_millis(600);
/// Taking and sending one picture, all told. A page that does not paint or an upload that
/// hangs is dropped; the answer does not wait for it longer than this.
const PREVIEW_LIMIT: Duration = Duration::from_secs(10);
/// One refresh of the typing indicator. A service that does not answer is left alone.
const TYPING_LIMIT: Duration = Duration::from_secs(5);
/// Cap follow-up messages buffered while a turn is running so memory stays bounded.
const MAX_QUEUED_MESSAGES: usize = 16;
const QUEUE_FULL: &str = "That message was not taken up: too many are waiting. Send it again when this finishes.";
const STILL_WORKING: &str = "Still working on your last message. Send stop to cancel it.";

impl Turn {
    fn actively_working(&self) -> bool {
        !self.cancel.is_cancelled() && self.waiting_approval.is_none() && !self.waiting_secret
    }

    /// Give up on the typing refresh on its way: one that lands after a question or the
    /// answer would say more is coming.
    fn drop_typing(&mut self) {
        if let Some(typing) = self.typing.take() {
            typing.abort();
        }
    }

    /// Give up on the picture on its way. True when there was one. A picture already sent
    /// stays, so what it says about the live link is still read.
    fn drop_picture(&mut self) -> bool {
        if self.picture.as_ref().is_none_or(|picture| picture.is_finished()) {
            return false;
        }
        if let Some(picture) = self.picture.take() {
            picture.abort();
        }
        true
    }

    /// Whether the last picture, now sent, carried the live link.
    async fn sent_live_link(&mut self) -> bool {
        match self.picture.take_if(|picture| picture.is_finished()) {
            Some(picture) => picture.await.unwrap_or(false),
            None => false,
        }
    }

    /// Stop the turn: nothing more of it is shown.
    fn stop(&mut self) {
        self.cancel.cancel();
        self.drop_picture();
        self.drop_typing();
        self.preview_due = false;
    }
}

impl Runner {
    fn live_browser_active(&self) -> bool {
        self.previews || self.host.browser_live_enabled()
    }

    fn has_live_link(&self, conv: &Conversation) -> bool {
        conv.live_link_sent || self.live.lock().unwrap_or_else(|p| p.into_inner()).live_link_sent
    }

    fn set_live_link(&self, conv: &mut Conversation, sent: bool) {
        conv.live_link_sent = sent;
        self.live.lock().unwrap_or_else(|p| p.into_inner()).live_link_sent = sent;
    }

    fn set(&self, state: &str, detail: Option<String>) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.state = state.into();
        live.detail = detail;
    }

    pub async fn run(self, stop: CancellationToken) {
        self.set("connecting", None);
        let (notes_tx, mut notes) = mpsc::channel::<Note>(256);
        // Reading runs by itself, so a long wait for messages is never cut short by what
        // a running turn reports.
        let (inbox_tx, mut inbox) = mpsc::channel::<Inbound>(64);
        let reader = tokio::spawn(read(self.name.clone(), self.channel.clone(), self.live.clone(), self.max_backoff, inbox_tx, stop.clone()));
        let mut turn: Option<Turn> = None;
        let mut conv = Conversation::default();
        loop {
            let typing_due = turn.as_ref().filter(|t| t.actively_working()).and_then(|t| t.next_typing);
            let typing_wait = async {
                match typing_due {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = stop.cancelled() => break,
                Some(note) = notes.recv() => self.on_note(note, &mut turn, &mut conv, &mut inbox, &notes_tx).await,
                Some(message) = inbox.recv() => self.on_message(message, &mut turn, &mut conv, &mut inbox, &notes_tx).await,
                _ = typing_wait => {
                    if let Some(running) = turn.as_mut() {
                        self.ping_working(running);
                    }
                }
            }
        }
        reader.abort();
        let _ = reader.await;
        // The loop ends when the channel is removed or disabled, or the daemon stops: a link
        // to a Space must not outlive the chat it was sent to.
        self.host.revoke_artifact_links(&self.name);
        self.host.revoke_desktop_links(&self.name);
        if let Some(mut turn) = turn {
            turn.stop();
            for id in &turn.pending_secrets {
                self.host.revoke_secret_url(id);
            }
            if self.live_browser_active() {
                self.host.browser_turn_ended(&self.name);
            }
        }
        if self.live_browser_active() {
            self.host.browser_session_ended(&self.name);
        }
    }

    /// Refresh the typing indicator beside the loop and set when the next one is due. It
    /// is never awaited: a stop, a question or the answer must not wait for a slow service.
    fn ping_working(&self, turn: &mut Turn) {
        turn.next_typing = self.channel.working_interval().map(|every| tokio::time::Instant::now() + every);
        if !turn.actively_working() || turn.typing.as_ref().is_some_and(|typing| !typing.is_finished()) {
            return;
        }
        let channel = self.channel.clone();
        turn.typing = Some(tokio::spawn(async move {
            let _ = tokio::time::timeout(TYPING_LIMIT, channel.working()).await;
        }));
    }

    async fn say(&self, text: &str) -> Result<(), ChannelError> {
        for part in split_message(text, self.channel.max_len()) {
            if let Err(e) = self.channel.send(&part).await {
                tracing::warn!(channel = %self.name, "could not send a message: {e}");
                if let ChannelError::Unauthorized(ref why) = e {
                    let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
                    live.state = "key rejected".into();
                    live.detail = Some(why.clone());
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Answer `/mode [ask|auto|bypass]` sent in the chat. Writable channels can switch freely
    /// between `ask`, `auto`, and `bypass` (persisted to the channel's file and starting a new
    /// conversation). Read-only channels stay read-only and must be changed on the computer.
    fn mode_command(&self, wanted: Option<&str>, conv: &mut Conversation) -> String {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let mode = live.mode_override.unwrap_or(self.mode);
        let on_the_computer = format!("omakai channel approvals {} ask|auto|bypass|read-only", self.name);
        let Some(raw) = wanted else {
            if self.read_only {
                return format!("Mode: read-only (every change is refused). Change it on the computer with: {on_the_computer}");
            }
            let desc = match mode {
                ApprovalMode::Ask => "ask (asks before changes)",
                ApprovalMode::Auto => "auto (a decision model decides when to ask)",
                ApprovalMode::Bypass => "bypass (skips ordinary prompts)",
            };
            let global = self.host.approval_mode();
            let note = if mode == ApprovalMode::Ask && global != ApprovalMode::Ask {
                format!(" The computer is in {} mode, which applies here too.", global.as_str())
            } else {
                String::new()
            };
            return format!("Mode: {desc}.{note} Send /mode ask, /mode auto, or /mode bypass to change it.");
        };
        let Some(next) = ApprovalMode::parse(raw) else {
            return format!("Unknown mode `{raw}`. Send /mode ask, /mode auto, or /mode bypass.");
        };
        if self.read_only {
            return format!("This channel is read-only, and a chat message cannot change that. Change it on the computer with: {on_the_computer}");
        }
        if next == mode {
            return format!("Already in {} mode.", next.as_str());
        }
        if let Some(save) = &self.on_mode
            && let Err(e) = save(next)
        {
            return format!(
                "Could not save the mode: {e}. Set it on the computer with: omakai channel approvals {} {}",
                self.name,
                next.as_str()
            );
        }
        if let Err(e) = live.forget_session(&self.session_file, self.host.as_ref()) {
            if let Some(save) = &self.on_mode
                && let Err(restore) = save(mode)
            {
                return format!("Could not clear the conversation ({e}) or restore the old mode ({restore}). Check with: {on_the_computer}");
            }
            return format!("Could not clear the conversation: {e}. Send /new to retry.");
        }
        live.mode_override = Some(next);
        drop(live);
        // A fresh conversation, as `/new` makes one: nothing allowed under the previous
        // mode carries over.
        self.host.revoke_artifact_links(&self.name);
        self.host.revoke_desktop_links(&self.name);
        if self.live_browser_active() {
            self.host.browser_session_ended(&self.name);
        }
        self.set_live_link(conv, false);
        conv.desktop_link_sent = false;
        let desc = match next {
            ApprovalMode::Ask => "ask (asks before changes)",
            ApprovalMode::Auto => "auto (a decision model decides when to ask)",
            ApprovalMode::Bypass => "bypass (skips ordinary prompts)",
        };
        format!("Mode set to {desc}. Started a new conversation.")
    }

    /// True when a queue holding `held` messages takes one more. When it does not, the
    /// person is told: a message is never dropped without a word.
    async fn has_room(&self, held: usize) -> bool {
        if held < MAX_QUEUED_MESSAGES {
            return true;
        }
        let _ = self.say(QUEUE_FULL).await;
        false
    }

    async fn on_message(
        &self,
        message: Inbound,
        turn: &mut Option<Turn>,
        conv: &mut Conversation,
        inbox: &mut mpsc::Receiver<Inbound>,
        notes: &mpsc::Sender<Note>,
    ) {
        // Inline approval button taps carry the exact `approval_id` they were rendered with.
        // Ignore stale or orphaned taps so an old button can never approve a later prompt
        // or start a stray turn.
        if let Some((cb_id, decision)) = message.approval_reply {
            if let Some(running) = turn
                && let Some(approval) = &running.asking
                && approval.id == cb_id
            {
                if decision == Decision::AllowSession && !approval.allows_always() {
                    let msg = format!(
                        "Waiting for your answer about `{}`. This action always asks; reply yes or no.",
                        approval.summary
                    );
                    let _ = self
                        .channel
                        .send_approval_with_options(&approval.id, &msg, false)
                        .await;
                    return;
                }
                if !self.host.answer(&approval.id, decision) {
                    let _ = self.say("That question was already answered or timed out.").await;
                }
                running.asking = None;
                running.waiting_approval = None;
                self.ping_working(running);
            }
            return;
        }
        // Inline menu button taps (e.g. Telegram `/spaces`) are routed strictly to menu
        // handling and can never answer approvals or start chat prompts.
        if let Some(cmd) = message.menu_command {
            if turn.is_none()
                && let Some(arg) = parse_spaces_command(&cmd)
            {
                self.handle_spaces_command(arg, &mut conv.pending_menu).await;
            }
            return;
        }
        let raw_text = message.text.trim();
        let images = message.images;
        let audio = message.audio;
        if raw_text.is_empty() && images.is_empty() && audio.is_empty() {
            return;
        }
        let has_media = !images.is_empty() || !audio.is_empty();
        let is_voice = message.tainted || omakai_core::voice::strip_voice_prefix(raw_text).is_some();
        let owned_text;
        let text = if message.tainted && !raw_text.contains(omakai_core::voice::VOICE_PREFIX) {
            owned_text = omakai_core::voice::format_voice_inbound(raw_text, None);
            owned_text.as_str()
        } else {
            raw_text
        };
        let control_text = omakai_core::voice::strip_voice_prefix(text).unwrap_or(text);
        let word_buf = if is_voice {
            omakai_core::voice::parse_voice_control(control_text)
                .map(str::to_string)
                .unwrap_or_else(|| control_text.to_lowercase())
        } else {
            control_text.to_lowercase()
        };
        let word = word_buf.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');

        if let Some(running) = turn {
            if let Some(approval) = &running.asking {
                if !has_media && is_voice && word == "always" {
                    let _ = self
                        .say(&format!(
                            "Spoken \"always\" cannot grant session approval for `{}`. Type always, or say yes once or no.",
                            approval.summary
                        ))
                        .await;
                    return;
                }
                let decision = if has_media {
                    None
                } else {
                    match word {
                        "yes" | "y" | "ok" | "allow" => Some(Decision::Allow),
                        "always" if approval.allows_always() && !is_voice => Some(Decision::AllowSession),
                        "no" | "n" | "deny" => Some(Decision::Deny),
                        _ => None,
                    }
                };
                match decision {
                    Some(decision) => {
                        if !self.host.answer(&approval.id, decision) {
                            let _ = self.say("That question was already answered or timed out.").await;
                        }
                        running.asking = None;
                        running.waiting_approval = None;
                        self.ping_working(running);
                    }
                    None if !has_media && matches!(word, "stop" | "cancel" | "/stop") => {
                        running.stop();
                        running.pending_steers.clear();
                        conv.queued_commands.clear();
                        conv.fallback_prompts.clear();
                        if conv.desktop_link_sent {
                            self.host.revoke_desktop_links(&self.name);
                            conv.desktop_link_sent = false;
                        }
                        let _ = self.say("Stopping.").await;
                    }
                    None => {
                        let hint = if approval.allows_always() { "Reply yes, always, or no." } else { "Reply yes or no." };
                        let _ = self.say(&format!("Waiting for your answer about `{}`. {hint}", approval.summary)).await;
                    }
                }
            } else if running.waiting_secret {
                if !has_media && matches!(word, "stop" | "cancel" | "/stop") {
                    running.stop();
                    running.pending_steers.clear();
                    conv.queued_commands.clear();
                    conv.fallback_prompts.clear();
                    if conv.desktop_link_sent {
                        self.host.revoke_desktop_links(&self.name);
                        conv.desktop_link_sent = false;
                    }
                    let _ = self.say("Stopping.").await;
                } else {
                    let _ = self
                        .say("Waiting for a credential in the Secure Store (do not paste passwords or keys into chat). Use the link or desktop prompt, or reply stop to cancel.")
                        .await;
                }
            } else if !has_media && matches!(word, "stop" | "cancel" | "/stop") {
                running.stop();
                running.pending_steers.clear();
                conv.queued_commands.clear();
                conv.fallback_prompts.clear();
                conv.after_stop.clear();
                if conv.desktop_link_sent {
                    self.host.revoke_desktop_links(&self.name);
                    conv.desktop_link_sent = false;
                }
                let _ = self.say("Stopping.").await;
            } else if running.cancel.is_cancelled() {
                // The turn was told to stop and has not ended yet. It takes nothing more,
                // and its queues are cleared when it ends: this is kept for after that.
                if self.has_room(conv.after_stop.len()).await {
                    conv.after_stop.push_back(QueuedItem::from_parts(text, images, audio, is_voice));
                }
            } else if !has_media && is_answer_word(word) {
                // No question is waiting, so this answers nothing, and a bare yes or no
                // means nothing to the model either: it stays out of the turn.
                let _ = self.say(STILL_WORKING).await;
            } else if has_media || is_queued_command(text, word) || !conv.queued_commands.is_empty() {
                // Media messages and slash commands wait in FIFO order for the active turn
                // to finish, along with any plain message sent behind them.
                if self.has_room(conv.queued_commands.len()).await {
                    conv.queued_commands.push_back(QueuedItem::from_parts(text, images, audio, is_voice));
                }
            } else if let Some(sid) = running.session.clone() {
                // A plain message while busy goes into the running turn. One the turn does
                // not take runs as the next prompt.
                if !self.host.steer(&self.name, &sid, text) && self.has_room(conv.fallback_prompts.len()).await {
                    conv.fallback_prompts.push(text.to_string());
                }
            } else if self.has_room(running.pending_steers.len()).await {
                running.pending_steers.push(text.to_string());
            }
            return;
        }

        // A numbered menu is answered by the very next message, soon after it was shown, or
        // not at all: a number sent later is an ordinary message again.
        let menu = conv.pending_menu.take().filter(|m| m.shown.elapsed() < MENU_REPLY_WINDOW);

        if !has_media && matches!(word, "/new" | "new" | "/clear") {
            self.host.revoke_artifact_links(&self.name);
            self.host.revoke_desktop_links(&self.name);
            let cleared = self.live.lock().unwrap_or_else(|p| p.into_inner())
                .forget_session(&self.session_file, self.host.as_ref());
            if let Err(e) = cleared {
                let _ = self.say(&format!("Could not clear the conversation: {e}. Send /new to retry.")).await;
                return;
            }
            if self.live_browser_active() {
                self.host.browser_session_ended(&self.name);
            }
            self.set_live_link(conv, false);
            conv.desktop_link_sent = false;
            let _ = self.say("Started a new conversation.").await;
            return;
        }

        let mut parts = text.split_whitespace();
        if !has_media && parts.next().is_some_and(|cmd| cmd.eq_ignore_ascii_case("/mode")) {
            let _ = self.say(&self.mode_command(parts.next(), conv)).await;
            return;
        }

        if !has_media
            && let Some(menu) = menu
            && !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
        {
            match text.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| menu.choices.get(i)) {
                Some(chosen) => {
                    let chosen = chosen.clone();
                    Box::pin(self.on_message(Inbound::text(chosen), turn, conv, inbox, notes)).await;
                }
                None => {
                    let _ = self.say(&format!("Choose a number from 1 to {}, or send /spaces.", menu.choices.len())).await;
                    // Still the same menu and the same deadline: a mistyped number gets another try.
                    conv.pending_menu = Some(menu);
                }
            }
            return;
        }

        if !has_media
            && let Some(arg) = parse_spaces_command(text)
        {
            self.handle_spaces_command(arg, &mut conv.pending_menu).await;
            return;
        }

        if !has_media && word == "/screen" {
            self.handle_screen_command(conv).await;
            return;
        }

        if !has_media && word == "/browser" {
            self.handle_browser_command(conv).await;
            return;
        }

        // Nothing runs, so `stop` can only mean a live view this chat was sent a link to.
        // With no such link the word is an answer to the model, as on a channel without one.
        let has_browser_link = self.live_browser_active() && self.has_live_link(conv);
        if !has_media
            && matches!(word, "stop" | "cancel" | "/stop")
            && (has_browser_link || conv.desktop_link_sent)
        {
            let closed_browser = has_browser_link;
            let closed_desktop = conv.desktop_link_sent;
            if closed_browser {
                self.host.browser_session_ended(&self.name);
                self.set_live_link(conv, false);
            }
            if closed_desktop {
                self.host.revoke_desktop_links(&self.name);
                conv.desktop_link_sent = false;
            }
            let msg = match (closed_browser, closed_desktop) {
                (true, true) => "Closed the live browser and desktop views.",
                (true, false) => "Closed the live browser view.",
                (false, true) => "Closed the live desktop view.",
                (false, false) => "Stopped.",
            };
            let _ = self.say(msg).await;
            return;
        }

        // If the person sent several short messages back to back before the turn began,
        // combine consecutive plain messages so the model sees the full thought at once.
        let mut combined = text.to_string();
        let mut combined_images = images;
        let mut combined_audio = audio;
        let mut combined_voice = is_voice;
        let mut deferred_control: Option<Inbound> = None;
        while let Ok(next) = inbox.try_recv() {
            if next.approval_reply.is_some() {
                continue;
            }
            let next_text = next.text.trim();
            if next_text.is_empty() && next.images.is_empty() && next.audio.is_empty() {
                continue;
            }
            let next_has_media = !next.images.is_empty() || !next.audio.is_empty();
            let next_word = next_text.to_lowercase();
            let next_word = next_word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
            if !next_has_media && (is_control_word(next_word) || next_text.starts_with('/')) {
                deferred_control = Some(next);
                break;
            }
            if combined_images.len() + next.images.len() > omakai_core::image::MAX_IMAGES_PER_TURN
                || combined_audio.len() + next.audio.len() > omakai_core::audio::MAX_AUDIO_PER_TURN
            {
                deferred_control = Some(next);
                break;
            }
            if !next_text.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                if next.tainted && !next_text.contains(omakai_core::voice::VOICE_PREFIX) {
                    combined.push_str(&omakai_core::voice::format_voice_inbound(next_text, None));
                } else {
                    combined.push_str(next_text);
                }
            }
            combined_voice |= next.tainted || omakai_core::voice::strip_voice_prefix(next_text).is_some();
            combined_images.extend(next.images);
            combined_audio.extend(next.audio);
        }

        self.start_turn(&combined, combined_images, combined_audio, combined_voice, turn, conv, notes);
        if let Some(ctrl) = deferred_control {
            Box::pin(self.on_message(ctrl, turn, conv, inbox, notes)).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_turn(
        &self,
        text: &str,
        images: Vec<ImageInput>,
        audio: Vec<AudioInput>,
        has_voice: bool,
        turn: &mut Option<Turn>,
        conv: &mut Conversation,
        notes: &mpsc::Sender<Note>,
    ) {
        // A numbered menu is answered by the very next message or not at all, and a turn
        // started from the queue never went through the place that forgets it.
        conv.pending_menu = None;
        self.channel.begin_turn();
        let cancel = CancellationToken::new();
        let (session, asking, generation) = {
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            let session = self.session();
            if session.is_none() && self.session_file.exists() {
                // Quiet for too long: the old conversation is over as surely as after `/new`.
                if let Err(e) = live.forget_session(&self.session_file, self.host.as_ref()) {
                    tracing::warn!(channel = %self.name, "cannot clear the old conversation: {e}");
                }
            }
            (session, live.asking(self.read_only, self.mode), live.generation)
        };
        // Live browser view is available whenever `previews` is on or `--tailscale` /
        // `live_public_url` is active; read-only channels get a watch-only link.
        if self.live_browser_active() {
            if session.is_none() {
                self.host.browser_session_ended(&self.name);
                self.set_live_link(conv, false);
            }
            self.host.browser_turn_started(&self.name, cancel.clone(), !self.read_only);
        }
        let had_audio = !audio.is_empty() || has_voice;
        let params = PromptParams {
            session,
            text: text.to_string(),
            images,
            audio,
            cwd: std::env::var("HOME").ok(),
            space: None,
            audio_path: None,
            unattended: None,
            asking: Some(asking),
        };
        let (events_tx, mut events) = mpsc::channel::<Event>(256);
        let forward = {
            let notes = notes.clone();
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    // Only what the chat acts on: the text arrives whole at the end.
                    if matches!(
                        event,
                        Event::Session { .. }
                            | Event::ApprovalRequested { .. }
                            | Event::ApprovalResolved { .. }
                            | Event::SecretRequested { .. }
                            | Event::SecretResolved { .. }
                            | Event::ToolStarted { .. }
                            | Event::ToolFinished { .. }
                            | Event::Steered { .. }
                            | Event::SteerReturned { .. }
                    ) {
                        let _ = notes.send(Note::Event(event)).await;
                    }
                }
            })
        };
        let (host, name, notes, turn_cancel) = (self.host.clone(), self.name.clone(), notes.clone(), cancel.clone());
        tokio::spawn(async move {
            let result = host.prompt(&name, params, events_tx, turn_cancel).await;
            // Every event first, so the answer is the last thing sent.
            let _ = forward.await;
            let _ = notes.send(Note::Done(result)).await;
        });
        let mut running = Turn {
            generation,
            cancel,
            session: None,
            pending_steers: Vec::new(),
            returned: Vec::new(),
            asking: None,
            browsing: HashSet::new(),
            close_live_calls: HashSet::new(),
            close_live: false,
            last_preview: None,
            picture: None,
            preview_due: false,
            used_browser: false,
            pending_secrets: Vec::new(),
            waiting_secret: false,
            waiting_approval: None,
            had_audio,
            next_typing: None,
            typing: None,
        };
        self.ping_working(&mut running);
        *turn = Some(running);
    }

    async fn on_note(
        &self,
        note: Note,
        turn: &mut Option<Turn>,
        conv: &mut Conversation,
        inbox: &mut mpsc::Receiver<Inbound>,
        notes: &mpsc::Sender<Note>,
    ) {
        match note {
            Note::After(AfterTurn::Tell(text)) => {
                let _ = self.say(&text).await;
            }
            Note::After(AfterTurn::Continue(text)) => {
                // After whatever the person sent meanwhile, never in the middle of it.
                if turn.is_some() {
                    conv.fallback_prompts.push(text);
                } else {
                    self.start_turn(&text, Vec::new(), Vec::new(), false, turn, conv, notes);
                }
            }
            Note::Event(Event::Session { session }) => {
                if let Some(running) = turn {
                    self.remember(running.generation, &session);
                    running.session = Some(session.clone());
                    // These were accepted when they arrived, so they are kept whatever the
                    // queue holds: at most as many again as the cap.
                    for msg in std::mem::take(&mut running.pending_steers) {
                        if !self.host.steer(&self.name, &session, &msg) {
                            conv.fallback_prompts.push(msg);
                        }
                    }
                }
            }
            Note::Event(Event::Steered { answer, .. }) => {
                // The turn goes on after an answer, and its reply will hold only the last
                // one. This one is sent now: the next may refer to it.
                let answer = answer.trim();
                if !answer.is_empty() {
                    if let Some(running) = turn {
                        running.drop_typing();
                    }
                    let _ = self.say(answer).await;
                    if let Some(running) = turn {
                        self.ping_working(running);
                    }
                }
            }
            Note::Event(Event::SteerReturned { text }) => {
                if let Some(running) = turn {
                    running.returned.push(text);
                }
            }
            Note::Event(Event::SecretRequested { request }) => {
                // A read-only channel changes nothing, so it is never handed a way to store a
                // secret (the tool refuses there before it asks; this holds even if it did not).
                let url = if self.read_only { None } else { self.host.secret_entry_url(&self.name, &request) };
                // A message that crossed this request on its way may be the secret itself,
                // typed into the chat. The tool is still waiting for the secret, and a turn
                // reads its messages only after its tools finish, so what was handed over
                // is still unread: take it back before the model can see it.
                let mut withdrawn = false;
                if let Some(running) = turn {
                    withdrawn = !std::mem::take(&mut running.pending_steers).is_empty();
                    if let Some(session) = &running.session {
                        withdrawn |= !self.host.unsteer(&self.name, session).is_empty();
                    }
                    running.waiting_secret = true;
                    running.drop_typing();
                    if url.is_some() {
                        running.pending_secrets.push(request.id.clone());
                    }
                }
                match self.channel.send_secret_card(&request, url.as_deref()).await {
                    Ok(()) => {}
                    Err(_) if url.is_some() => {
                        // Nobody received the link, so it must not stay open. The error is
                        // not logged: a service's answer can repeat the address it refused.
                        self.host.revoke_secret_url(&request.id);
                        tracing::warn!(channel = %self.name, "could not send the Secure Store link; it was withdrawn");
                        let _ = self.channel.send_secret_card(&request, None).await;
                    }
                    Err(e) => tracing::warn!(channel = %self.name, "could not send secret prompt: {e}"),
                }
                if withdrawn {
                    let _ = self
                        .say("What you sent just before this was not passed on, in case it was a secret. Send it again afterwards if it was not.")
                        .await;
                }
            }
            Note::Event(Event::SecretResolved { request_id, submitted, saved }) => {
                self.host.revoke_secret_url(&request_id);
                if let Some(running) = turn {
                    running.pending_secrets.retain(|id| id != &request_id);
                    running.waiting_secret = false;
                }
                if submitted {
                    let msg = if saved {
                        "Credentials saved to local secure store. Continuing..."
                    } else {
                        "Credentials received for this session. Continuing..."
                    };
                    let _ = self.say(msg).await;
                }
                if let Some(running) = turn {
                    self.ping_working(running);
                }
            }
            Note::Event(Event::ApprovalRequested { approval }) => {
                // The question goes first: a picture still on its way would hold the line
                // to the service. The page is shown before the answer instead.
                if let Some(turn) = turn
                    && turn.drop_picture()
                {
                    turn.preview_due = true;
                }
                if self.read_only {
                    let _ = self.host.answer(&approval.id, Decision::Deny);
                    let _ = self.say(&format!("Blocked (read-only channel): `{}`.", approval.summary)).await;
                    return;
                }
                if let Some(turn) = turn {
                    turn.waiting_approval = Some(approval.id.clone());
                    turn.drop_typing();
                }
                let allows_always = approval.allows_always();
                let prompt = match &approval.site {
                    Some(site) => format!(
                        "Let Omakai browse {site}?\n`{}`\nReply yes for this request, always to remember {site}, or no. It still asks before a password or a code, and before leaving {site}. To take an always back, run on the computer: omakai site remove {site}",
                        approval.summary
                    ),
                    None if !allows_always => format!("Allow this?\n`{}`\n{}\nReply yes or no.", approval.summary, approval.reason),
                    None => format!(
                        "Allow this?\n`{}`\n{}\nReply yes, always (for this chat), or no.",
                        approval.summary, approval.reason
                    ),
                };
                let mut sent = self
                    .channel
                    .send_approval_with_options(&approval.id, &prompt, allows_always)
                    .await
                    .map_err(|e| {
                        tracing::warn!(channel = %self.name, "could not send approval prompt: {e}");
                    });
                // A long command makes a question the service refuses whole. It is sent
                // again in parts, each as the question is (unconverted, with its way to
                // answer), so the person reads all of it: cut short, it would ask about a
                // command nobody saw.
                let parts = split_message(&prompt, self.channel.max_len());
                if sent.is_err() && parts.len() > 1 {
                    sent = Ok(());
                    for part in &parts {
                        if let Err(e) = self
                            .channel
                            .send_approval_with_options(&approval.id, part, allows_always)
                            .await
                        {
                            tracing::warn!(channel = %self.name, "could not send approval prompt in parts: {e}");
                            sent = Err(());
                            break;
                        }
                    }
                }
                if sent.is_err() {
                    // Without this the chat saw nothing, a "yes" was answered "Still
                    // working", and the turn waited for good.
                    let _ = self
                        .say("A step needs your answer, and the question could not be sent here. Answer it on the computer, or send stop to cancel.")
                        .await;
                }
                if sent.is_ok() {
                    // Drain any messages queued before the prompt finished sending (including while
                    // rate-paced) so an earlier "yes" cannot approve a command the user never saw,
                    // while still honoring any queued "stop" / "cancel".
                    let mut cancelled = false;
                    let mut dropped = 0usize;
                    while let Ok(stale) = inbox.try_recv() {
                        let trimmed = stale.text.trim();
                        let w = trimmed.to_ascii_lowercase();
                        let w_clean = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
                        let stale_no_media = stale.images.is_empty() && stale.audio.is_empty();
                        if stale_no_media && matches!(w_clean, "stop" | "cancel" | "/stop") {
                            cancelled = true;
                        } else if stale_no_media && is_queued_command(trimmed, w_clean) {
                            if self.has_room(conv.queued_commands.len()).await {
                                conv.queued_commands.push_back(QueuedItem::text(trimmed));
                            }
                        } else if !w.is_empty() || !stale.images.is_empty() || !stale.audio.is_empty() {
                            dropped += 1;
                        }
                    }
                    if let Some(turn) = turn {
                        if cancelled {
                            turn.stop();
                            let _ = self.say("Stopping.").await;
                        } else {
                            turn.asking = Some(approval);
                            if dropped > 0 {
                                let _ = self
                                    .say("Ignored a message sent before the approval prompt arrived. Reply yes or no to the prompt above.")
                                    .await;
                            }
                        }
                    }
                }
                // If sending the prompt failed, do not set `turn.asking` (so a later chat "yes"
                // cannot approve an unseen prompt), and do not auto-deny: the user can still
                // answer the pending approval at the desktop.
            }
            Note::Event(Event::ApprovalResolved { approval_id, .. }) => {
                // Answered here, on the desktop, or timed out: clear only if it matches.
                if let Some(running) = turn {
                    if running.asking.as_ref().is_some_and(|a| a.id == approval_id) {
                        running.asking = None;
                    }
                    // Not yet answered in this chat: the work goes on from here.
                    if running.waiting_approval.as_deref() == Some(approval_id.as_str()) {
                        running.waiting_approval = None;
                        self.ping_working(running);
                    }
                }
            }
            Note::Event(Event::ToolStarted { call_id, tool, summary, .. }) => {
                if self.live_browser_active()
                    && tool.starts_with("browser__")
                    && let Some(turn) = turn
                {
                    self.host.set_browser_activity(&browser_activity_label(&tool, &summary));
                    turn.used_browser = true;
                    if tool == "browser__close_live" {
                        turn.close_live_calls.insert(call_id);
                    } else if self.previews && PAGE_CHANGING.contains(&tool.as_str()) {
                        turn.browsing.insert(call_id);
                    }
                }
                if tool.starts_with("computer__") && !conv.desktop_link_sent {
                    self.send_live_desktop_link(conv).await;
                }
            }
            Note::Event(Event::ToolFinished { call_id, ok, .. }) => {
                let Some(turn) = turn else { return };
                if turn.close_live_calls.remove(&call_id) {
                    if ok {
                        turn.close_live = true;
                    }
                    return;
                }
                if !turn.browsing.remove(&call_id) {
                    if turn.used_browser {
                        self.host.set_browser_activity("Thinking...");
                    }
                    return;
                }
                self.host.set_browser_activity("Reading page...");
                // A person watching the live view needs no pictures of it. One who was sent
                // the link and never opened it still does.
                if !ok || self.host.browser_has_live_viewer(&self.name) {
                    return;
                }
                let busy = turn.picture.as_ref().is_some_and(|picture| !picture.is_finished());
                if busy || turn.last_preview.is_some_and(|at| at.elapsed() < PREVIEW_GAP) {
                    turn.preview_due = true;
                    return;
                }
                if turn.sent_live_link().await {
                    self.set_live_link(conv, true);
                }
                turn.last_preview = Some(Instant::now());
                turn.preview_due = false;
                turn.picture = Some(self.show_page(PREVIEW_SETTLE));
            }
            Note::Event(_) => {}
            Note::Done(result) => {
                let Some(generation) = turn.as_ref().map(|t| t.generation) else { return };
                let was_cancelled = turn.as_ref().is_some_and(|t| t.cancel.is_cancelled());
                let close_live = turn.as_ref().is_some_and(|t| t.close_live);
                let live_browser = self.live_browser_active();
                if live_browser {
                    if was_cancelled {
                        self.host.browser_session_ended(&self.name);
                        self.set_live_link(conv, false);
                        self.host.set_browser_activity("Stopped");
                    } else {
                        self.host.browser_turn_ended(&self.name);
                        self.host.set_browser_activity("Completed");
                    }
                }
                let mut leftover_steers = Vec::new();
                let mut returned = Vec::new();
                let mut had_audio = false;
                if let Some(mut done) = turn.take() {
                    had_audio = done.had_audio;
                    leftover_steers = std::mem::take(&mut done.pending_steers);
                    returned = std::mem::take(&mut done.returned);
                    for id in &done.pending_secrets {
                        self.host.revoke_secret_url(id);
                    }
                    done.drop_typing();
                    // A turn that was stopped or failed shows nothing more.
                    if done.cancel.is_cancelled() || result.is_err() {
                        done.stop();
                    } else if self.previews {
                        // The answer must not arrive before the page it is about. No turn
                        // is running now, and each picture gives up after `PREVIEW_LIMIT`.
                        let mut sent = false;
                        if let Some(picture) = done.picture.take() {
                            sent |= picture.await.unwrap_or(false);
                        }
                        if done.preview_due && !self.host.browser_has_live_viewer(&self.name) {
                            sent |= self.show_page(Duration::ZERO).await.unwrap_or(false);
                        }
                        if sent {
                            self.set_live_link(conv, true);
                        }
                    }
                    // A turn that failed keeps its live view, and the link an earlier
                    // picture of it carried.
                    if !was_cancelled && done.sent_live_link().await {
                        self.set_live_link(conv, true);
                    }
                }
                let ok_turn = result.is_ok();
                let stopped_cancelled = matches!(
                    &result,
                    Ok(Reply::Turn { stopped: omakai_proto::StopReason::Cancelled, .. })
                );
                match result {
                    // A stopped turn has no answer: what it holds is the last thing the
                    // model said before the stop, which the chat was already sent or which
                    // was never meant as one. The chat is told the turn is gone, whether
                    // it or the computer stopped it.
                    Ok(Reply::Turn { session, .. }) if was_cancelled || stopped_cancelled => {
                        self.remember(generation, &session);
                        let _ = self.say("Stopped.").await;
                    }
                    Ok(Reply::Turn { session, text, .. }) => {
                        self.remember(generation, &session);
                        let text = text.trim();
                        let reply_text = if text.is_empty() { "Done." } else { text };
                        let _ = self.say(reply_text).await;
                        // Synthesize and upload any spoken voice reply off the event loop so
                        // `/stop`, `/new`, approvals, and queued messages stay responsive.
                        if had_audio {
                            let (host, channel, name, spoken) = (
                                self.host.clone(),
                                self.channel.clone(),
                                self.name.clone(),
                                reply_text.to_string(),
                            );
                            tokio::spawn(async move {
                                if let Some(ogg) = host.synthesize_voice(&spoken).await
                                    && let Err(e) = channel.send_voice("audio/ogg", "reply.ogg", &ogg).await
                                {
                                    tracing::warn!(channel = %name, "could not send voice reply: {e}");
                                }
                            });
                        }
                        // A switch the turn asked for runs now, and may take minutes: the
                        // loop keeps listening, and hears how it went as a note.
                        let (host, name, notes) = (self.host.clone(), self.name.clone(), notes.clone());
                        tokio::spawn(async move {
                            if let Some(after) = host.after_turn(&name, &session).await {
                                let _ = notes.send(Note::After(after)).await;
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(why) => {
                        // The one failure a fresh conversation always cures: say so, since
                        // the server's own advice ("try increasing it") is not for a chat.
                        let low = why.to_lowercase();
                        let full = low.contains("context") && (low.contains("exceed") || low.contains("too long"));
                        let hint = if full { "\nThis conversation has grown too long for the model. Send /new to start a fresh one." } else { "" };
                        let _ = self.say(&format!("That did not work: {why}{hint}")).await;
                    }
                }
                if live_browser && close_live && ok_turn && !was_cancelled {
                    self.host.browser_session_ended(&self.name);
                    self.set_live_link(conv, false);
                }
                if was_cancelled || stopped_cancelled {
                    // A stop ends everything that was waiting; "Stopping." said so. What
                    // was sent after the stop was meant for afterwards, and runs now.
                    conv.fallback_prompts.clear();
                    conv.queued_commands = std::mem::take(&mut conv.after_stop);
                    self.drain_queued_commands(turn, conv, inbox, notes).await;
                } else if !ok_turn {
                    // Whatever failed would most likely fail again, so nothing more is run.
                    let waiting = !returned.is_empty() || !leftover_steers.is_empty() || !conv.fallback_prompts.is_empty() || !conv.queued_commands.is_empty();
                    conv.queued_commands.clear();
                    conv.fallback_prompts.clear();
                    if waiting {
                        let _ = self.say("What you sent while that was running was not taken up. Send it again.").await;
                    }
                } else {
                    // The turn accepted these before the ones it refused, so they go first.
                    returned.append(&mut conv.fallback_prompts);
                    returned.extend(leftover_steers);
                    conv.fallback_prompts = returned;
                    if !conv.fallback_prompts.is_empty() {
                        let follow_up = std::mem::take(&mut conv.fallback_prompts).join("\n");
                        let has_voice = omakai_core::voice::strip_voice_prefix(&follow_up).is_some();
                        self.start_turn(&follow_up, Vec::new(), Vec::new(), has_voice, turn, conv, notes);
                    } else {
                        self.drain_queued_commands(turn, conv, inbox, notes).await;
                    }
                }
            }
        }
    }

    /// Run queued slash commands (and any follow-up prompts queued behind them) in FIFO order
    /// until the queue empties or a turn starts.
    async fn drain_queued_commands(
        &self,
        turn: &mut Option<Turn>,
        conv: &mut Conversation,
        inbox: &mut mpsc::Receiver<Inbound>,
        notes: &mpsc::Sender<Note>,
    ) {
        while turn.is_none() {
            let Some(next) = conv.queued_commands.pop_front() else {
                break;
            };
            let word = next.text.trim().to_lowercase();
            let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
            let next_no_media = next.images.is_empty() && next.audio.is_empty();
            // A number sent behind a queued `/spaces` picks from the menu that command has
            // just shown; it is not a prompt.
            let menu_choice = next_no_media
                && conv.pending_menu.is_some()
                && !next.text.trim().is_empty()
                && next.text.trim().bytes().all(|b| b.is_ascii_digit());
            if next_no_media && (is_queued_command(&next.text, word) || menu_choice) {
                Box::pin(self.on_message(Inbound::text(next.text), turn, conv, inbox, notes)).await;
            } else {
                // Combine consecutive plain prompts queued behind a command (e.g. after `/new`).
                let mut combined = next.text;
                let mut combined_images = next.images;
                let mut combined_audio = next.audio;
                let mut combined_voice = next.tainted;
                while let Some(front) = conv.queued_commands.front() {
                    let w = front.text.trim().to_lowercase();
                    let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
                    let front_no_media = front.images.is_empty() && front.audio.is_empty();
                    if (front_no_media && is_queued_command(&front.text, w))
                        || combined_images.len() + front.images.len() > omakai_core::image::MAX_IMAGES_PER_TURN
                        || combined_audio.len() + front.audio.len() > omakai_core::audio::MAX_AUDIO_PER_TURN
                    {
                        break;
                    }
                    if let Some(more) = conv.queued_commands.pop_front() {
                        if !more.text.is_empty() {
                            if !combined.is_empty() {
                                combined.push('\n');
                            }
                            combined.push_str(&more.text);
                        }
                        combined_voice |= more.tainted;
                        combined_images.extend(more.images);
                        combined_audio.extend(more.audio);
                    }
                }
                self.start_turn(&combined, combined_images, combined_audio, combined_voice, turn, conv, notes);
            }
        }
    }

    /// Send the chat a picture of the page the agent's browser is on, when there is one,
    /// after `settle`. It runs as a task of its own and gives up after `PREVIEW_LIMIT`. The
    /// task ends with whether a picture carrying the live link reached the chat.
    fn show_page(&self, settle: Duration) -> tokio::task::JoinHandle<bool> {
        let (host, channel, name) = (self.host.clone(), self.channel.clone(), self.name.clone());
        tokio::spawn(async move {
            let work = async {
                tokio::time::sleep(settle).await;
                if host.browser_has_live_viewer(&name) {
                    return false;
                }
                let Some(mut preview) = host.browser_preview(&name).await else { return false };
                preview.live_url = host.browser_live_url(&name);
                // A picture that cannot be sent is not worth a message: the answer still comes.
                // The link counts as sent only once the picture carrying it arrived.
                match channel.send_preview(&preview).await {
                    Ok(()) => preview.live_url.is_some(),
                    Err(e) => {
                        tracing::warn!(channel = %name, "could not send a page preview: {e}");
                        false
                    }
                }
            };
            match tokio::time::timeout(PREVIEW_LIMIT, work).await {
                Ok(sent_link) => sent_link,
                Err(_) => {
                    tracing::warn!(channel = %name, "gave up on a page preview after {}s", PREVIEW_LIMIT.as_secs());
                    false
                }
            }
        })
    }

    /// Remember the numbered choices just sent, on a channel that has no buttons to tap.
    fn text_menu(&self, choices: Vec<String>) -> Option<TextMenu> {
        (!self.channel.menu_buttons()).then(|| TextMenu { choices, shown: tokio::time::Instant::now() })
    }

    async fn handle_spaces_command(&self, space: Option<&str>, pending_menu: &mut Option<TextMenu>) {
        *pending_menu = None;
        match space {
            None => {
                let spaces = self.host.list_spaces();
                if spaces.is_empty() {
                    let _ = self.say("No spaces yet. Ask me to create one, or run: omakai space new <name>").await;
                    return;
                }
                let mut items = Vec::with_capacity(spaces.len());
                let mut next_menu = Vec::with_capacity(spaces.len());
                for sp in spaces {
                    let count = if sp.artifacts == 1 {
                        "1 artifact".to_string()
                    } else {
                        format!("{} artifacts", sp.artifacts)
                    };
                    let label = if sp.description.trim().is_empty() {
                        format!("{} ({count})", sp.name)
                    } else {
                        let desc: String = sp.description.trim().chars().take(40).collect();
                        format!("{} ({count}) — {desc}", sp.name)
                    };
                    let cmd = format!("/spaces {}", sp.name);
                    next_menu.push(cmd.clone());
                    items.push(MenuItem { label, action: MenuAction::Command(cmd) });
                }
                let header = "Spaces — choose one to view its artifacts (or send /spaces <name>):";
                match self.channel.send_menu(header, &items).await {
                    Ok(()) => *pending_menu = self.text_menu(next_menu),
                    Err(e) => tracing::warn!(channel = %self.name, "could not send spaces menu: {e}"),
                }
            }
            Some(slug) => {
                let Some(artifacts) = self.host.list_space_artifacts(slug) else {
                    let _ = self.say(&format!("No space named `{slug}`. Send /spaces to list existing spaces.")).await;
                    return;
                };
                if artifacts.is_empty() {
                    let items = vec![MenuItem {
                        label: "All spaces".into(),
                        action: MenuAction::Command("/spaces".into()),
                    }];
                    if self
                        .channel
                        .send_menu(&format!("Space `{slug}` has no artifacts yet."), &items)
                        .await
                        .is_ok()
                    {
                        *pending_menu = self.text_menu(vec!["/spaces".into()]);
                    }
                    return;
                }
                let mut items = Vec::new();
                let mut has_links = false;
                for art in &artifacts {
                    let fname = format!("{}.{}", art.name, art.format);
                    if let Some(url) = self.host.artifact_view_url(&self.name, slug, Some(&fname)) {
                        has_links = true;
                        items.push(MenuItem {
                            label: format!("{fname} (v{})", art.version),
                            action: MenuAction::OpenUrl(url),
                        });
                    }
                }
                if has_links {
                    items.push(MenuItem {
                        label: "All spaces".into(),
                        action: MenuAction::Command("/spaces".into()),
                    });
                    let header = format!("Space `{slug}` — open an artifact:");
                    // Do not log transport error details here: an upstream rejection can repeat
                    // the HTTPS bearer URL sent in the menu payload.
                    if self.channel.send_menu(&header, &items).await.is_ok() {
                        *pending_menu = self.text_menu(vec!["/spaces".into()]);
                    } else {
                        tracing::warn!(channel = %self.name, "could not send artifacts menu");
                    }
                } else {
                    let mut lines = vec![format!("Space `{slug}` artifacts:")];
                    for art in &artifacts {
                        lines.push(format!("- {}.{} (v{})", art.name, art.format, art.version));
                    }
                    lines.push(format!(
                        "To open them from this chat, set `remote_view = true` under [spaces] in config.toml and start `omakaid --tailscale`. On the computer, run: omakai artifact open {slug} <name>"
                    ));
                    let _ = self.say(&lines.join("\n")).await;
                }
            }
        }
    }

    async fn send_live_desktop_link(&self, conv: &mut Conversation) -> bool {
        let Some(url) = self.host.desktop_view_url(&self.name, !self.read_only) else {
            return false;
        };
        let items = vec![MenuItem {
            label: "Open live desktop".into(),
            action: MenuAction::OpenUrl(url),
        }];
        let header = if self.read_only {
            "Live desktop (watch-only — this channel is read-only):"
        } else {
            "Live desktop — watch, talk, approve, or take control:"
        };
        if self.channel.send_menu(header, &items).await.is_ok() {
            conv.desktop_link_sent = true;
            true
        } else {
            tracing::warn!(channel = %self.name, "could not send live desktop menu");
            false
        }
    }

    async fn handle_screen_command(&self, conv: &mut Conversation) {
        if !self.send_live_desktop_link(conv).await && self.host.desktop_view_url(&self.name, !self.read_only).is_none() {
            let _ = self
                .say("Live desktop view is off. Set `enabled = true` and `remote_view = true` under [computer] in ~/.config/omakai/config.toml and start `omakaid --tailscale`.")
                .await;
        }
    }

    async fn handle_browser_command(&self, conv: &mut Conversation) {
        if self.host.browser_live_busy(&self.name) {
            let _ = self
                .say("Live browser view is busy in another conversation right now.")
                .await;
            return;
        }
        let Some(url) = self.host.ensure_browser_live_url(&self.name, !self.read_only).await else {
            if self.host.browser_live_busy(&self.name) {
                let _ = self
                    .say("Live browser view is busy in another conversation right now.")
                    .await;
            } else {
                let _ = self
                    .say("Live browser view is off. Set `enabled = true` (with `share_mode = \"view\"` or `\"takeover\"`) under [browser] in ~/.config/omakai/config.toml and start `omakaid --tailscale` (or set `live_public_url`).")
                    .await;
            }
            return;
        };
        let items = vec![MenuItem {
            label: "Open live browser".into(),
            action: MenuAction::OpenUrl(url),
        }];
        let header = if self.read_only {
            "Live browser (watch-only — this channel is read-only):"
        } else if self.host.browser_live_watch_only() {
            "Live browser (watch-only — remote takeover is off):"
        } else {
            "Live browser — watch, approve, or take control:"
        };
        if self.channel.send_menu(header, &items).await.is_ok() {
            self.set_live_link(conv, true);
        } else {
            tracing::warn!(channel = %self.name, "could not send live browser menu");
        }
    }

    /// The session to continue: the last one, unless it has been quiet for too long.
    fn session(&self) -> Option<String> {
        let age = std::fs::metadata(&self.session_file).and_then(|m| m.modified()).ok()?;
        if SystemTime::now().duration_since(age).unwrap_or_default() > self.new_session_after {
            return None;
        }
        let id = std::fs::read_to_string(&self.session_file).ok()?;
        let id = id.trim();
        (!id.is_empty()).then(|| id.to_string())
    }

    fn remember(&self, generation: u64, session: &str) {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = live.remember(&self.session_file, generation, session) {
            tracing::warn!(channel = %self.name, "cannot remember the session: {e}");
        }
    }
}

/// Wait for messages over and over, and keep the channel's state up to date.
async fn read(name: String, channel: Arc<dyn Channel>, live: Arc<Mutex<Live>>, max_backoff: Duration, inbox: mpsc::Sender<Inbound>, stop: CancellationToken) {
    let set = |state: &str, detail: Option<String>| {
        let mut live = live.lock().unwrap_or_else(|p| p.into_inner());
        live.state = state.into();
        live.detail = detail;
    };
    let mut backoff = Duration::from_secs(1).min(max_backoff);
    loop {
        let received = tokio::select! {
            _ = stop.cancelled() => return,
            res = channel.receive() => res,
        };
        match received {
            Ok(messages) => {
                backoff = Duration::from_secs(1).min(max_backoff);
                set("connected", None);
                for message in messages {
                    live.lock().unwrap_or_else(|p| p.into_inner()).messages += 1;
                    if inbox.send(message).await.is_err() {
                        return;
                    }
                }
            }
            Err(ChannelError::Unauthorized(why)) => {
                // A wrong key stays wrong: stop asking until the channel is set up again.
                tracing::warn!(channel = %name, "key rejected: {why}");
                set("key rejected", Some(why));
                return;
            }
            Err(ChannelError::Temporary(why)) => {
                tracing::warn!(channel = %name, "cannot reach the service: {why}");
                set("unreachable", Some(why));
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(max_backoff);
            }
        }
    }
}

/// Cut `text` into pieces of at most `max` UTF-16 code units (WhatsApp counts UTF-16
/// units, where emoji count as 2), at a paragraph or line end where one is near.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let max = max.max(2);
    let mut rest: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let utf16_len = |slice: &[char]| -> usize { slice.iter().map(|c| c.len_utf16()).sum() };
    while utf16_len(&rest) > max {
        let mut units = 0usize;
        let mut limit = 0usize;
        for &c in &rest {
            let u = c.len_utf16();
            if units + u > max {
                break;
            }
            units += u;
            limit += 1;
        }
        let limit = limit.max(1);
        let window = &rest[..limit];
        let half = limit / 2;
        let cut = window
            .windows(2)
            .rposition(|w| w == ['\n', '\n'])
            .filter(|&i| i >= half)
            .or_else(|| window.iter().rposition(|&c| c == '\n').filter(|&i| i >= half))
            .or_else(|| window.iter().rposition(|&c| c == ' ').filter(|&i| i >= half))
            .unwrap_or(limit);
        let piece: String = rest[..cut].iter().collect();
        out.push(piece.trim().to_string());
        rest = rest[cut..].iter().skip_while(|c| c.is_whitespace()).copied().collect();
    }
    let last: String = rest.iter().collect();
    if !last.trim().is_empty() || out.is_empty() {
        out.push(last.trim().to_string());
    }
    out.retain(|p| !p.is_empty());
    out
}

fn is_control_word(word: &str) -> bool {
    matches!(word, "stop" | "cancel" | "/stop" | "/new" | "new" | "/clear" | "/mode" | "/screen" | "/browser" | "yes" | "y" | "ok" | "allow" | "always" | "no" | "n" | "deny")
}

/// A word that answers an approval question.
fn is_answer_word(word: &str) -> bool {
    matches!(word, "yes" | "y" | "ok" | "allow" | "always" | "no" | "n" | "deny")
}

fn is_queued_command(text: &str, word: &str) -> bool {
    text.trim_start().starts_with('/') || word == "new"
}

/// How long after a numbered menu a bare number is still read as a choice from it.
const MENU_REPLY_WINDOW: Duration = Duration::from_secs(5 * 60);

/// The choices of the last numbered menu sent, on a channel without buttons.
struct TextMenu {
    choices: Vec<String>,
    shown: tokio::time::Instant,
}

fn parse_spaces_command(text: &str) -> Option<Option<&str>> {
    let trimmed = text.trim();
    let mut parts = trimmed.split_whitespace();
    let head = parts.next()?.to_ascii_lowercase();
    if head != "/spaces" {
        return None;
    }
    let arg = parts.next();
    if parts.next().is_some() {
        return None;
    }
    Some(arg)
}

fn browser_activity_label(tool: &str, summary: &str) -> String {
    match tool {
        "browser__navigate" => {
            if let Some(url) = summary.split_whitespace().last().filter(|u| u.starts_with("http"))
                && let Ok(parsed) = reqwest::Url::parse(url)
                && let Some(host) = parsed.host_str()
            {
                return format!("Opening {host}...");
            }
            "Navigating...".into()
        }
        "browser__click" => "Clicking on page...".into(),
        "browser__type" => "Typing on page...".into(),
        "browser__fill_login" => "Signing in...".into(),
        "browser__press" => {
            if summary.contains("scroll") {
                "Scrolling page...".into()
            } else {
                "Pressing key...".into()
            }
        }
        "browser__history" => "Navigating history...".into(),
        "browser__snapshot" => "Reading page...".into(),
        "browser__tabs" => "Checking tabs...".into(),
        _ => "Browsing...".into(),
    }
}
