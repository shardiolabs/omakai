//! One channel's loop: wait for a message, run it as a turn, send the answer back. While
//! a turn runs the loop keeps listening, because the next message may be the answer to an
//! approval or a request to stop.

use crate::{AfterTurn, Channel, ChannelError, Host, Inbound, MenuAction, MenuItem, ProgressUpdate};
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
    reply_context: Option<String>,
}

impl QueuedItem {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            audio: Vec::new(),
            tainted: false,
            reply_context: None,
        }
    }

    fn from_parts(
        text: impl Into<String>,
        images: Vec<ImageInput>,
        audio: Vec<AudioInput>,
        tainted: bool,
        reply_context: Option<String>,
    ) -> Self {
        Self {
            text: text.into(),
            images,
            audio,
            tainted,
            reply_context,
        }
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
    /// Live plan and step tracker for transports that support in-place progress cards.
    progress: Option<TurnProgress>,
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
/// Maximum pre-tool assistant text bytes forwarded per step for plan extraction.
const PROGRESS_STEP_DELTA_CAP: usize = 600;
/// Delay before opening a progress card on a single-tool turn without pre-tool plan text.
const PROGRESS_INITIAL_DELAY: Duration = Duration::from_millis(800);
/// Minimum interval between non-sealed in-place progress edits (max 20 edits/min).
const PROGRESS_MIN_EDIT_GAP: Duration = Duration::from_millis(3000);
/// Per-call timeout on `Channel::send_progress` so a stalled transport never blocks control flow.
const PROGRESS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const PROGRESS_DISABLE_RETRY_AFTER_SECS: u64 = 15;
const PROGRESS_MAX_RETRY_AFTER_SECS: u64 = 300;
const PROGRESS_MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Brief coalesce window after `ToolFinished` so back-to-back `ToolStarted` / `Done` share one edit.
const PROGRESS_FINISH_COALESCE: Duration = Duration::from_millis(50);
const MAX_PROGRESS_PLAN_NOTES: usize = 3;
const MAX_PLAN_NOTE_CHARS: usize = 220;
const MAX_STEP_LABEL_CHARS: usize = 72;
const MAX_VISIBLE_SEGMENT_STEPS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepState {
    Running,
    Ok,
    Failed,
}

#[derive(Debug, Clone)]
struct ProgressStep {
    call_id: String,
    label: String,
    state: StepState,
}

struct TurnProgress {
    started_at: tokio::time::Instant,
    step_text_buf: String,
    plan_notes: Vec<String>,
    steps: Vec<ProgressStep>,
    segment_start: usize,
    segment_card_open: bool,
    dirty: bool,
    last_sent_at: Option<tokio::time::Instant>,
    next_flush: Option<tokio::time::Instant>,
    backoff_until: Option<tokio::time::Instant>,
    consecutive_failures: u32,
    disabled: bool,
}

impl TurnProgress {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            started_at: now,
            step_text_buf: String::new(),
            plan_notes: Vec::new(),
            steps: Vec::new(),
            segment_start: 0,
            segment_card_open: false,
            dirty: false,
            last_sent_at: None,
            next_flush: None,
            backoff_until: None,
            consecutive_failures: 0,
            disabled: false,
        }
    }

    fn elapsed_secs(&self, now: tokio::time::Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_secs()
    }

    fn step_count(&self) -> usize {
        self.steps.len().max(1)
    }

    fn has_running_segment_step(&self) -> bool {
        self.steps[self.segment_start..]
            .iter()
            .any(|s| s.state == StepState::Running)
    }

    fn on_text_delta(&mut self, delta: &str) {
        if self.step_text_buf.len() >= PROGRESS_STEP_DELTA_CAP || delta.is_empty() {
            return;
        }
        let remaining = PROGRESS_STEP_DELTA_CAP - self.step_text_buf.len();
        self.step_text_buf.push_str(clamp_str_bytes(delta, remaining));
    }

    fn capture_plan_note_from_buf(&mut self) {
        let raw = std::mem::take(&mut self.step_text_buf);
        let collapsed = collapse_whitespace(&raw);
        if collapsed.is_empty() {
            return;
        }
        let sanitized = sanitize_progress_text(&collapsed);
        let note = truncate_chars(sanitized.trim(), MAX_PLAN_NOTE_CHARS);
        if note.is_empty() || self.plan_notes.iter().any(|existing| existing == &note) {
            return;
        }
        if self.plan_notes.len() >= MAX_PROGRESS_PLAN_NOTES {
            self.plan_notes.remove(1);
        }
        self.plan_notes.push(note);
    }

    fn earliest_allowed(&self, now: tokio::time::Instant) -> tokio::time::Instant {
        let mut earliest = self
            .last_sent_at
            .map_or(now, |last| (last + PROGRESS_MIN_EDIT_GAP).max(now));
        if let Some(until) = self.backoff_until {
            earliest = earliest.max(until);
        }
        earliest
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.backoff_until = None;
    }

    fn record_failure(&mut self, err: &ChannelError, now: tokio::time::Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if matches!(err, ChannelError::Unauthorized(_)) {
            self.disabled = true;
            self.next_flush = None;
            return;
        }
        let retry_after = parse_retry_after_secs(&err.to_string());
        if retry_after.is_some_and(|secs| secs >= PROGRESS_DISABLE_RETRY_AFTER_SECS)
            || self.consecutive_failures >= PROGRESS_MAX_CONSECUTIVE_FAILURES
        {
            self.disabled = true;
            self.next_flush = None;
            return;
        }
        let backoff_secs =
            retry_after.unwrap_or(4u64 << self.consecutive_failures.saturating_sub(1));
        let until = now + Duration::from_secs(backoff_secs);
        self.backoff_until = Some(until);
        self.next_flush = Some(until);
    }

    fn on_tool_started(
        &mut self,
        call_id: &str,
        tool: &str,
        summary: &str,
        agent: Option<u32>,
        now: tokio::time::Instant,
    ) {
        self.capture_plan_note_from_buf();
        let label = format_progress_step(tool, summary, agent);
        self.steps.push(ProgressStep {
            call_id: call_id.to_string(),
            label,
            state: StepState::Running,
        });
        if self.disabled {
            self.next_flush = None;
            return;
        }
        self.dirty = true;
        let earliest = self.earliest_allowed(now);
        if !self.plan_notes.is_empty() || self.steps.len() >= 2 || self.segment_card_open {
            self.next_flush = Some(earliest);
        } else {
            let delayed = now + PROGRESS_INITIAL_DELAY;
            self.next_flush = Some(self.next_flush.map_or(delayed, |cur| cur.min(delayed)).max(earliest));
        }
    }

    fn on_tool_finished(&mut self, call_id: &str, ok: bool, now: tokio::time::Instant) {
        if let Some(step) = self.steps.iter_mut().rev().find(|s| s.call_id == call_id) {
            step.state = if ok { StepState::Ok } else { StepState::Failed };
            if self.disabled {
                self.next_flush = None;
                return;
            }
            if self.segment_card_open {
                self.dirty = true;
                let min_gap = self.earliest_allowed(now);
                let target = min_gap.max(now + PROGRESS_FINISH_COALESCE);
                self.next_flush = Some(
                    self.next_flush
                        .map_or(target, |cur| cur.min(target).max(min_gap)),
                );
            }
        }
    }

    fn mark_running_ok(&mut self) {
        for step in &mut self.steps[self.segment_start..] {
            if step.state == StepState::Running {
                step.state = StepState::Ok;
            }
        }
    }

    fn mark_running_failed(&mut self) {
        for step in &mut self.steps[self.segment_start..] {
            if step.state == StepState::Running {
                step.state = StepState::Failed;
            }
        }
    }

    fn seal_segment(&mut self) {
        self.segment_card_open = false;
        self.dirty = false;
        self.last_sent_at = None;
        self.next_flush = None;
        self.segment_start = self
            .steps
            .iter()
            .position(|s| s.state == StepState::Running)
            .unwrap_or(self.steps.len());
    }

    fn render_working(&self, now: tokio::time::Instant) -> String {
        self.render_custom_step_header("Working on it", now, false)
    }

    fn render_custom_step_header(&self, prefix: &str, now: tokio::time::Instant, paused: bool) -> String {
        let header = format!(
            "{prefix} · step {} ({}s)",
            self.step_count(),
            self.elapsed_secs(now)
        );
        self.render_with_header(&header, if paused { '⏸' } else { '⋯' })
    }

    fn render_done(&self, now: tokio::time::Instant) -> String {
        let n = self.step_count();
        let noun = if n == 1 { "1 step".to_string() } else { format!("{n} steps") };
        let header = format!("✓ Done · {noun} ({}s)", self.elapsed_secs(now));
        self.render_with_header(&header, '⋯')
    }

    fn render_cancelled(&self, now: tokio::time::Instant) -> String {
        let header = format!(
            "⏹ Stopped · step {} ({}s)",
            self.step_count(),
            self.elapsed_secs(now)
        );
        self.render_with_header(&header, '⋯')
    }

    fn render_failed(&self, now: tokio::time::Instant) -> String {
        let header = format!(
            "✗ Failed at step {} ({}s)",
            self.step_count(),
            self.elapsed_secs(now)
        );
        self.render_with_header(&header, '⋯')
    }

    fn render_with_header(&self, header: &str, running_icon: char) -> String {
        let mut out = String::from(header);
        for note in &self.plan_notes {
            out.push_str("\nPlan: ");
            out.push_str(note);
        }
        let segment_steps = &self.steps[self.segment_start..];
        if !segment_steps.is_empty() {
            out.push('\n');
            if segment_steps.len() > MAX_VISIBLE_SEGMENT_STEPS {
                let earlier = segment_steps.len() - MAX_VISIBLE_SEGMENT_STEPS;
                let noun = if earlier == 1 { "step" } else { "steps" };
                out.push_str(&format!("\n… {earlier} earlier {noun} completed"));
            }
            let visible_start = segment_steps.len().saturating_sub(MAX_VISIBLE_SEGMENT_STEPS);
            for step in &segment_steps[visible_start..] {
                let icon = match step.state {
                    StepState::Ok => '✓',
                    StepState::Failed => '✗',
                    StepState::Running => running_icon,
                };
                out.push('\n');
                out.push(icon);
                out.push(' ');
                out.push_str(&step.label);
            }
        }
        out
    }
}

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
        if let Some(progress) = &mut self.progress {
            progress.next_flush = None;
        }
    }

    fn resume_progress_after_wait(&mut self) {
        if let Some(progress) = &mut self.progress
            && !progress.disabled
            && !progress.segment_card_open
            && progress.has_running_segment_step()
        {
            let now = tokio::time::Instant::now();
            progress.dirty = true;
            progress.next_flush =
                Some((now + PROGRESS_INITIAL_DELAY).max(progress.earliest_allowed(now)));
        }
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
            let progress_due = turn
                .as_ref()
                .filter(|t| t.actively_working())
                .and_then(|t| t.progress.as_ref())
                .and_then(|p| p.next_flush);
            let progress_wait = async {
                match progress_due {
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
                _ = progress_wait => {
                    if let Some(running) = turn.as_mut() {
                        self.flush_progress_if_due(running).await;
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

    fn on_progress_err(&self, err: ChannelError) {
        tracing::warn!(channel = %self.name, "could not update live turn progress: {err}");
        if let ChannelError::Unauthorized(why) = err {
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            live.state = "key rejected".into();
            live.detail = Some(why);
        }
    }

    async fn send_progress_bounded(&self, text: &str, mode: ProgressUpdate) -> Result<(), ChannelError> {
        match tokio::time::timeout(PROGRESS_SEND_TIMEOUT, self.channel.send_progress(text, mode)).await {
            Ok(res) => res,
            Err(_) => Err(ChannelError::Temporary(format!(
                "timed out after {}s",
                PROGRESS_SEND_TIMEOUT.as_secs()
            ))),
        }
    }

    async fn flush_progress_if_due(&self, running: &mut Turn) {
        if !running.actively_working() {
            return;
        }
        let now = tokio::time::Instant::now();
        let Some(progress) = running.progress.as_mut() else {
            return;
        };
        if progress.disabled || !progress.dirty {
            progress.next_flush = None;
            return;
        }
        let Some(due) = progress.next_flush else {
            return;
        };
        if now < due {
            return;
        }
        let earliest = progress.earliest_allowed(now);
        if now < earliest {
            progress.next_flush = Some(earliest);
            return;
        }
        let text = progress.render_working(now);
        match self.send_progress_bounded(&text, ProgressUpdate::Live).await {
            Ok(()) => {
                let sent_at = tokio::time::Instant::now();
                progress.record_success();
                progress.segment_card_open = true;
                progress.dirty = false;
                progress.last_sent_at = Some(sent_at);
                progress.next_flush = None;
            }
            Err(e) => {
                let fail_at = tokio::time::Instant::now();
                progress.record_failure(&e, fail_at);
                self.on_progress_err(e);
            }
        }
    }

    async fn seal_progress_for_interruption(
        &self,
        running: &mut Turn,
        open_if_meaningful: bool,
        header_prefix: &str,
        paused: bool,
    ) {
        let Some(progress) = running.progress.as_mut() else {
            return;
        };
        progress.step_text_buf.clear();
        if progress.disabled {
            progress.seal_segment();
            return;
        }
        let should_show = progress.segment_card_open
            || (open_if_meaningful && (!progress.plan_notes.is_empty() || progress.steps.len() >= 2));
        if !should_show {
            progress.next_flush = None;
            return;
        }
        let now = tokio::time::Instant::now();
        let text = progress.render_custom_step_header(header_prefix, now, paused);
        let mode = if open_if_meaningful {
            ProgressUpdate::OpenAndSeal
        } else {
            ProgressUpdate::SealOpen
        };
        match self.send_progress_bounded(&text, mode).await {
            Ok(()) => progress.record_success(),
            Err(e) => {
                let fail_at = tokio::time::Instant::now();
                progress.record_failure(&e, fail_at);
                self.on_progress_err(e);
            }
        }
        progress.seal_segment();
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
                running.resume_progress_after_wait();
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
        let reply_context = message.reply_context;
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
                        running.resume_progress_after_wait();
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
                    conv.after_stop.push_back(QueuedItem::from_parts(text, images, audio, is_voice, reply_context));
                }
            } else if !has_media && is_answer_word(word) {
                // No question is waiting, so this answers nothing, and a bare yes or no
                // means nothing to the model either: it stays out of the turn.
                let _ = self.say(STILL_WORKING).await;
            } else if has_media || is_queued_command(text, word) || !conv.queued_commands.is_empty() {
                // Media messages and slash commands wait in FIFO order for the active turn
                // to finish, along with any plain message sent behind them.
                if self.has_room(conv.queued_commands.len()).await {
                    conv.queued_commands.push_back(QueuedItem::from_parts(text, images, audio, is_voice, reply_context));
                }
            } else if let Some(sid) = running.session.clone() {
                // A plain message while busy goes into the running turn. One the turn does
                // not take runs as the next prompt.
                let prompt_text = attach_reply_context(text, reply_context.as_deref());
                if !self.host.steer(&self.name, &sid, &prompt_text) && self.has_room(conv.fallback_prompts.len()).await {
                    conv.fallback_prompts.push(prompt_text);
                }
            } else if self.has_room(running.pending_steers.len()).await {
                running.pending_steers.push(attach_reply_context(text, reply_context.as_deref()));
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
        let mut combined = attach_reply_context(text, reply_context.as_deref());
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
            let next_formatted = if next.tainted && !next_text.contains(omakai_core::voice::VOICE_PREFIX) {
                omakai_core::voice::format_voice_inbound(next_text, None)
            } else {
                next_text.to_string()
            };
            let next_prompt = attach_reply_context(&next_formatted, next.reply_context.as_deref());
            if !next_prompt.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&next_prompt);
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
        let supports_progress = self.channel.supports_progress();
        let (events_tx, mut events) = mpsc::channel::<Event>(256);
        let forward = {
            let notes = notes.clone();
            tokio::spawn(async move {
                let mut step_delta_bytes = 0usize;
                while let Some(event) = events.recv().await {
                    match &event {
                        Event::TextDelta { text } => {
                            if supports_progress && step_delta_bytes < PROGRESS_STEP_DELTA_CAP && !text.is_empty() {
                                step_delta_bytes = step_delta_bytes.saturating_add(text.len());
                                let _ = notes.send(Note::Event(event)).await;
                            }
                        }
                        Event::ToolStarted { .. } | Event::Steered { .. } => {
                            step_delta_bytes = 0;
                            let _ = notes.send(Note::Event(event)).await;
                        }
                        // Only what the chat acts on: the final text arrives whole at the end.
                        Event::Session { .. }
                        | Event::ApprovalRequested { .. }
                        | Event::ApprovalResolved { .. }
                        | Event::SecretRequested { .. }
                        | Event::SecretResolved { .. }
                        | Event::ToolFinished { .. }
                        | Event::SteerReturned { .. } => {
                            let _ = notes.send(Note::Event(event)).await;
                        }
                        _ => {}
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
        let progress = supports_progress.then(|| TurnProgress::new(tokio::time::Instant::now()));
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
            progress,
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
            Note::Event(Event::TextDelta { text }) => {
                if let Some(running) = turn
                    && let Some(progress) = &mut running.progress
                {
                    progress.on_text_delta(&text);
                }
            }
            Note::Event(Event::Steered { answer, .. }) => {
                // The turn goes on after an answer, and its reply will hold only the last
                // one. This one is sent now: the next may refer to it.
                if let Some(running) = turn
                    && let Some(progress) = &mut running.progress
                {
                    progress.step_text_buf.clear();
                }
                let answer = answer.trim();
                if !answer.is_empty() {
                    if let Some(running) = turn {
                        running.drop_typing();
                        if let Some(progress) = &mut running.progress
                            && progress.segment_card_open
                        {
                            if !progress.disabled {
                                let now = tokio::time::Instant::now();
                                progress.mark_running_ok();
                                let sealed_text = progress.render_done(now);
                                match self
                                    .send_progress_bounded(&sealed_text, ProgressUpdate::SealOpen)
                                    .await
                                {
                                    Ok(()) => progress.record_success(),
                                    Err(e) => {
                                        let fail_at = tokio::time::Instant::now();
                                        progress.record_failure(&e, fail_at);
                                        self.on_progress_err(e);
                                    }
                                }
                            }
                            progress.seal_segment();
                        }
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
                    self.seal_progress_for_interruption(running, false, "Waiting for credentials", true).await;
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
                    running.resume_progress_after_wait();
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
                    if let Some(turn) = turn {
                        self.seal_progress_for_interruption(turn, false, "Working on it", false).await;
                    }
                    let _ = self.host.answer(&approval.id, Decision::Deny);
                    let _ = self.say(&format!("Blocked (read-only channel): `{}`.", approval.summary)).await;
                    return;
                }
                if let Some(turn) = turn {
                    self.seal_progress_for_interruption(turn, true, "Waiting for approval", true).await;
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
                        running.resume_progress_after_wait();
                        self.ping_working(running);
                    }
                }
            }
            Note::Event(Event::ToolStarted { call_id, tool, summary, agent }) => {
                if let Some(running) = turn
                    && let Some(progress) = &mut running.progress
                {
                    progress.on_tool_started(&call_id, &tool, &summary, agent, tokio::time::Instant::now());
                }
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
                    if self.host.desktop_view_url(&self.name, !self.read_only).is_some()
                        && let Some(running) = turn
                    {
                        self.seal_progress_for_interruption(running, false, "Working on it", false).await;
                    }
                    self.send_live_desktop_link(conv).await;
                }
                if let Some(running) = turn {
                    self.flush_progress_if_due(running).await;
                }
            }
            Note::Event(Event::ToolFinished { call_id, ok, .. }) => {
                let Some(turn) = turn else { return };
                if let Some(progress) = &mut turn.progress {
                    progress.on_tool_finished(&call_id, ok, tokio::time::Instant::now());
                }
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
                let stopped_cancelled = matches!(
                    &result,
                    Ok(Reply::Turn { stopped: omakai_proto::StopReason::Cancelled, .. })
                );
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
                    if let Some(mut progress) = done.progress.take()
                        && progress.segment_card_open
                        && !progress.disabled
                    {
                        let now = tokio::time::Instant::now();
                        let final_text = if was_cancelled || stopped_cancelled {
                            progress.render_cancelled(now)
                        } else if result.is_err() {
                            progress.mark_running_failed();
                            progress.render_failed(now)
                        } else {
                            progress.mark_running_ok();
                            progress.render_done(now)
                        };
                        if let Err(e) = self
                            .send_progress_bounded(&final_text, ProgressUpdate::SealOpen)
                            .await
                        {
                            self.on_progress_err(e);
                        }
                    }
                }
                let ok_turn = result.is_ok();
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
                        let has_voice = follow_up.contains(omakai_core::voice::VOICE_PREFIX);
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
                let mut combined = attach_reply_context(&next.text, next.reply_context.as_deref());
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
                        let more_prompt = attach_reply_context(&more.text, more.reply_context.as_deref());
                        if !more_prompt.is_empty() {
                            if !combined.is_empty() {
                                combined.push('\n');
                            }
                            combined.push_str(&more_prompt);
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

fn attach_reply_context(text: &str, reply_context: Option<&str>) -> String {
    let Some(ctx) = reply_context.map(str::trim).filter(|c| !c.is_empty()) else {
        return text.to_string();
    };
    if text.is_empty() {
        format!("[Replying to earlier message:\n{ctx}\n]")
    } else {
        format!("[Replying to earlier message:\n{ctx}\n]\n\n{text}")
    }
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

fn clamp_str_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    if keep == 0 {
        return "…".to_string();
    }
    match text.char_indices().nth(keep) {
        Some((idx, _)) => format!("{}…", text[..idx].trim_end()),
        None => text.to_string(),
    }
}

fn is_secret_stop_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '@')
}

fn is_query_stop_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ']' | '>')
}

fn take_secret_token(s: &str) -> usize {
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if is_secret_stop_char(ch) {
            break;
        }
        end = idx + ch.len_utf8();
    }
    end
}

fn take_assignment_value(s: &str) -> usize {
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`') {
            break;
        }
        end = idx + ch.len_utf8();
    }
    end
}

const SECRET_PREFIXES: [&str; 27] = [
    "github_pat_",
    "osk_live_",
    "osk_test_",
    "tsk_live_",
    "tsk_test_",
    "csk_live_",
    "csk_test_",
    "thk_live_",
    "thk_test_",
    "dpl_live_",
    "dpl_test_",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "glpat-",
    "xoxb-",
    "xoxa-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
];

fn parse_retry_after_secs(msg: &str) -> Option<u64> {
    let lower = msg.to_ascii_lowercase();
    for needle in ["retry after", "retry_after"] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(needle) {
            let after = &lower[search_from + pos + needle.len()..];
            let trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '=');
            let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(secs) = digits.parse::<u64>()
                && secs > 0
            {
                return Some(secs.min(PROGRESS_MAX_RETRY_AFTER_SECS));
            }
            search_from += pos + needle.len();
        }
    }
    None
}

fn match_uri_scheme_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut k = 1;
    while k < bytes.len()
        && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'+' | b'.' | b'-'))
    {
        k += 1;
    }
    (bytes.get(k..k + 3) == Some(b"://")).then_some(k + 3)
}

fn consume_quoted_value(s: &str, quote: char) -> usize {
    let mut cur = 0;
    let mut escaped = false;
    for (off, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            cur = off + ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            escaped = true;
            cur = off + ch.len_utf8();
            continue;
        }
        if ch == quote {
            return off + ch.len_utf8();
        }
        if ch == '\n' || ch == '\r' {
            return off;
        }
        cur = off + ch.len_utf8();
    }
    cur
}

fn is_sensitive_header_name(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    if lower == "authorization" {
        return Some("Authorization");
    }
    if lower == "x-api-key" {
        return Some("X-Api-Key");
    }
    if lower == "api-key" {
        return Some("Api-Key");
    }
    if lower.ends_with("-authorization")
        || lower.ends_with("-api-key")
        || lower == "apikey"
        || lower.ends_with("-apikey")
        || lower == "auth-token"
        || lower.ends_with("-auth-token")
        || lower == "x-token"
        || lower == "cookie"
        || lower == "set-cookie"
    {
        return Some(name);
    }
    None
}

fn match_sensitive_header(text: &str, i: usize, out: &mut String) -> Option<usize> {
    let rest = &text[i..];
    let prev = text[..i].chars().next_back();
    if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    if name_len == 0 {
        return None;
    }
    let canonical = is_sensitive_header_name(&rest[..name_len])?;

    let mut cur = name_len;
    let mut matching_key_quote: Option<char> = None;
    if let Some(q) = rest[cur..].chars().next().filter(|&c| c == '"' || c == '\'') {
        if prev == Some(q) {
            matching_key_quote = Some(q);
        }
        cur += 1;
    }
    while rest[cur..].starts_with(' ') || rest[cur..].starts_with('\t') {
        cur += 1;
    }
    if !rest[cur..].starts_with(':') {
        return None;
    }
    cur += 1;
    while rest[cur..].starts_with(' ') || rest[cur..].starts_with('\t') {
        cur += 1;
    }

    if let Some(val_q) = rest[cur..].chars().next().filter(|&c| c == '"' || c == '\'') {
        cur += 1;
        let inner_len = consume_quoted_value(&rest[cur..], val_q);
        cur += inner_len;
        if let Some(kq) = matching_key_quote {
            out.push_str(canonical);
            out.push(kq);
            out.push_str(": ");
            out.push(val_q);
            out.push_str("<redacted>");
            out.push(val_q);
        } else {
            out.push_str(canonical);
            out.push_str(": <redacted>");
        }
        return Some(cur);
    }

    let val_slice = &rest[cur..];
    let mut val_len = 0;
    for (off, ch) in val_slice.char_indices() {
        if matches!(ch, '\n' | '\r' | '"' | '\'' | '`' | ';' | ',' | '}' | ')' | ']') {
            break;
        }
        if (ch == ' ' || ch == '\t') && val_len > 0 {
            let after_ws = val_slice[off..].trim_start_matches([' ', '\t']);
            if after_ws.starts_with("--")
                || after_ws
                    .as_bytes()
                    .get(..7)
                    .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
                || after_ws
                    .as_bytes()
                    .get(..8)
                    .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
            {
                break;
            }
        }
        val_len = off + ch.len_utf8();
    }
    let trimmed_len = val_slice[..val_len].trim_end_matches([' ', '\t']).len();
    if trimmed_len == 0 {
        return None;
    }
    if let Some(kq) = matching_key_quote {
        out.push_str(canonical);
        out.push(kq);
        out.push_str(": <redacted>");
    } else {
        out.push_str(canonical);
        out.push_str(": <redacted>");
    }
    Some(cur + trimmed_len)
}

fn is_sensitive_assignment_key(raw_key: &str) -> bool {
    let key = raw_key.trim_start_matches('-').to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    if key.ends_with("password")
        || key.ends_with("passwd")
        || key.contains("secret")
        || key.contains("api_key")
        || key.contains("api-key")
        || key.contains("apikey")
        || key.ends_with("token")
    {
        return true;
    }
    let has_delim = key.contains('_') || key.contains('-');
    let mut last_seg = "";
    for seg in key.split(['_', '-']) {
        if matches!(seg, "password" | "passwd" | "secret" | "token" | "apikey") {
            return true;
        }
        last_seg = seg;
    }
    has_delim && matches!(last_seg, "pwd" | "pass")
}

fn match_sensitive_assignment(text: &str, i: usize, out: &mut String) -> Option<usize> {
    let prev = text[..i].chars().next_back();
    if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let rest = &text[i..];
    let key_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        .count();
    if key_len == 0 {
        return None;
    }
    let key = &rest[..key_len];
    if !is_sensitive_assignment_key(key) {
        return None;
    }
    if rest.as_bytes().get(key_len) == Some(&b'=')
        && rest.as_bytes().get(key_len + 1) != Some(&b'=')
    {
        let val_rest = &rest[key_len + 1..];
        if let Some(q) = val_rest.chars().next().filter(|&c| c == '"' || c == '\'') {
            let inner = consume_quoted_value(&val_rest[1..], q);
            out.push_str(key);
            out.push_str("=<redacted>");
            return Some(key_len + 1 + 1 + inner);
        }
        let val_len = take_assignment_value(val_rest);
        if val_len == 0 {
            return None;
        }
        out.push_str(key);
        out.push_str("=<redacted>");
        return Some(key_len + 1 + val_len);
    }
    if key.starts_with("--")
        && matches!(rest.as_bytes().get(key_len), Some(b' ' | b'\t'))
    {
        let mut ws_len = 0;
        while matches!(rest.as_bytes().get(key_len + ws_len), Some(b' ' | b'\t')) {
            ws_len += 1;
        }
        let val_rest = &rest[key_len + ws_len..];
        if val_rest.is_empty() || val_rest.starts_with('-') {
            return None;
        }
        if let Some(q) = val_rest.chars().next().filter(|&c| c == '"' || c == '\'') {
            let inner = consume_quoted_value(&val_rest[1..], q);
            out.push_str(key);
            out.push_str(" <redacted>");
            return Some(key_len + ws_len + 1 + inner);
        }
        let val_len = take_assignment_value(val_rest);
        if val_len == 0 {
            return None;
        }
        out.push_str(key);
        out.push_str(" <redacted>");
        return Some(key_len + ws_len + val_len);
    }
    None
}

/// Redact credentials, API keys, bearer/auth headers, URI userinfo, Telegram bot URLs,
/// env/CLI secret assignments, and URL query/token fragments before displaying them in chat.
pub(crate) fn sanitize_progress_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let prev_alnum = text[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());

        if !prev_alnum && let Some(scheme_len) = match_uri_scheme_len(rest) {
            let after_scheme = &rest[scheme_len..];
            let authority_end = after_scheme
                .char_indices()
                .find(|&(_, c)| {
                    matches!(c, '/' | '?' | '#' | ',' | ';' | '}') || is_query_stop_char(c)
                })
                .map_or(after_scheme.len(), |(idx, _)| idx);
            if let Some(at_pos) = after_scheme[..authority_end].rfind('@')
                && at_pos > 0
            {
                out.push_str(&rest[..scheme_len]);
                out.push_str("<redacted>@");
                i += scheme_len + at_pos + 1;
                continue;
            }
        }

        if let Some(consumed) = match_sensitive_header(text, i, &mut out) {
            i += consumed;
            continue;
        }

        if let Some(consumed) = match_sensitive_assignment(text, i, &mut out) {
            i += consumed;
            continue;
        }

        if !prev_alnum
            && rest
                .as_bytes()
                .get(..3)
                .is_some_and(|b| b.eq_ignore_ascii_case(b"bot"))
        {
            let digits_len = rest.as_bytes()[3..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits_len > 0 && rest.as_bytes().get(3 + digits_len) == Some(&b':') {
                let secret_start = 3 + digits_len + 1;
                let secret_len = rest.as_bytes()[secret_start..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-')
                    .count();
                if secret_len > 0 {
                    out.push_str("bot<redacted>");
                    i += secret_start + secret_len;
                    continue;
                }
            }
        }

        if !prev_alnum
            && rest.starts_with("Bearer")
            && (rest[6..].starts_with(' ') || rest[6..].starts_with('\t'))
        {
            let mut cur = 6;
            while rest[cur..].starts_with(' ') || rest[cur..].starts_with('\t') {
                cur += 1;
            }
            let tok_len = take_secret_token(&rest[cur..]);
            if tok_len > 0 {
                out.push_str("Bearer <redacted>");
                i += cur + tok_len;
                continue;
            }
        }

        if !prev_alnum {
            if let Some(prefix) = SECRET_PREFIXES.iter().copied().find(|p| rest.starts_with(p)) {
                let tok_len = take_secret_token(&rest[prefix.len()..]);
                if tok_len > 0 {
                    out.push_str("<redacted>");
                    i += prefix.len() + tok_len;
                    continue;
                }
            }
            if let Some(after_akia) = rest.strip_prefix("AKIA") {
                let key_len = after_akia
                    .bytes()
                    .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    .count();
                let next_alnum = after_akia
                    .as_bytes()
                    .get(key_len)
                    .is_some_and(u8::is_ascii_alphanumeric);
                if key_len == 16 && !next_alnum {
                    out.push_str("<redacted>");
                    i += 4 + key_len;
                    continue;
                }
            }
            if let Some(after_sk) = rest.strip_prefix("sk-") {
                let key_len = after_sk
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                    .count();
                if key_len >= 12 {
                    out.push_str("<redacted>");
                    i += 3 + key_len;
                    continue;
                }
            }
        }

        if let Some(after_q) = rest.strip_prefix('?') {
            let mut q_len = 0;
            for (idx, ch) in after_q.char_indices() {
                if is_query_stop_char(ch) {
                    break;
                }
                q_len = idx + ch.len_utf8();
            }
            let query = &after_q[..q_len];
            if !query.is_empty()
                && query
                    .chars()
                    .any(|c| c.is_ascii_alphanumeric() || matches!(c, '=' | '&' | '%'))
            {
                out.push_str("?<redacted>");
                i += 1 + q_len;
                continue;
            }
        }

        if let Some(after_hash) = rest.strip_prefix('#') {
            let mut frag_len = 0;
            for (idx, ch) in after_hash.char_indices() {
                if is_query_stop_char(ch) || matches!(ch, ',' | ';' | '}') {
                    break;
                }
                frag_len = idx + ch.len_utf8();
            }
            let frag = &after_hash[..frag_len];
            if !frag.is_empty() {
                let lower = frag.to_ascii_lowercase();
                if lower.contains("token") || lower.contains("secret") || lower.contains("key") {
                    out.push_str("#<redacted>");
                    i += 1 + frag_len;
                    continue;
                }
            }
        }

        let ch = rest.chars().next().unwrap_or_default();
        if ch == '\0' && !rest.starts_with('\0') {
            break;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_shell_body_args(collapsed: &str) -> String {
    let is_body_flag_tail = |tail: &str| -> bool {
        if tail.is_empty() || tail.starts_with(' ') || tail.starts_with('=') {
            return true;
        }
        if let Some(after_file) = tail.strip_prefix("-file") {
            return after_file.is_empty() || after_file.starts_with(' ') || after_file.starts_with('=');
        }
        false
    };
    if let Some(tail) = collapsed.strip_prefix("--body")
        && is_body_flag_tail(tail)
    {
        return "…".to_string();
    }
    let mut search_from = 0;
    while let Some(rel) = collapsed[search_from..].find(" --body") {
        let idx = search_from + rel;
        let tail = &collapsed[idx + " --body".len()..];
        if is_body_flag_tail(tail) {
            let head = collapsed[..idx].trim_end();
            return if head.is_empty() { "…".to_string() } else { format!("{head} …") };
        }
        search_from = idx + " --body".len();
    }
    collapsed.to_string()
}

/// Format a phone-friendly, secret-safe single-line label for a running or finished tool step.
pub(crate) fn format_progress_step(tool: &str, summary: &str, agent: Option<u32>) -> String {
    let base = match tool {
        "load_skill" => {
            let collapsed = collapse_whitespace(summary);
            let name = collapsed
                .strip_prefix("load_skill")
                .map(str::trim)
                .unwrap_or(collapsed.as_str());
            if name.is_empty() {
                "Load skill".to_string()
            } else {
                let clean = sanitize_progress_text(name);
                truncate_chars(&format!("Load skill {clean}"), MAX_STEP_LABEL_CHARS)
            }
        }
        "find_tools" => {
            let collapsed = collapse_whitespace(summary);
            let query = collapsed
                .strip_prefix("find_tools")
                .map(str::trim)
                .unwrap_or(collapsed.as_str());
            if query.is_empty() {
                "Search tools".to_string()
            } else {
                let clean = sanitize_progress_text(query);
                truncate_chars(&format!("Search tools: {clean}"), MAX_STEP_LABEL_CHARS)
            }
        }
        "shell" => {
            let first_line = summary.lines().next().unwrap_or("");
            let before_pipe = first_line.split('|').next().unwrap_or("");
            let primary = collapse_whitespace(before_pipe);
            let raw_cmd = if primary.is_empty() {
                let fallback = collapse_whitespace(first_line);
                if fallback.is_empty() { "shell".to_string() } else { fallback }
            } else {
                primary
            };
            let stripped = strip_shell_body_args(&raw_cmd);
            let sanitized = sanitize_progress_text(&stripped);
            let capped_cmd = truncate_chars(sanitized.trim(), MAX_STEP_LABEL_CHARS);
            format!("Run: {capped_cmd}")
        }
        t if t.starts_with("browser__") => browser_activity_label(t, summary),
        _ => {
            let collapsed = collapse_whitespace(summary);
            let raw = if collapsed.is_empty() { tool } else { collapsed.as_str() };
            let sanitized = sanitize_progress_text(raw);
            truncate_chars(sanitized.trim(), MAX_STEP_LABEL_CHARS)
        }
    };
    match agent {
        Some(n) => format!("[agent #{n}] {base}"),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use omakai_proto::{Approval, SecretRequest, StopReason};

    #[test]
    fn sanitize_and_format_progress_steps_redact_secrets_strip_pipes_and_bodies_and_cap_length() {
        let raw_plan = concat!(
            "Call https://api.example.com/v1/hooks?token=secret_q&id=7 with ",
            "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig, ",
            "Authorization: Basic dXNlcjpwYXNz, ",
            "Authorization: JWT eyJ_JWT_SECRET.sig, ",
            "Authorization: OAuth SECRET_OAUTH_TOKEN, ",
            "Authorization:\"Basic dXNlcl9xdW90ZWQ=\", ",
            "{\"Authorization\": \"token SECRET_JSON_TOK\"}, ",
            "X-Api-Key: secret_x_api_key, ",
            "postgres://admin:PG_URI_PW@db.internal:5432/app, ",
            "HTTPS://u:UPPER_URI_PW@host.example/p, ",
            "https://api.telegram.org/bot12345:AAHsecret_tg_bot/getMe, ",
            "https://app.example.com/cb#access_token=frag_tok_99, ",
            "sk_live_1111, rk_live_1212, osk_test_2222, tsk_live_3333, csk_test_4444, ",
            "thk_live_5555, dpl_test_6666, sk-proj-1234567890abcdef, ",
            "ghp_7777, gho_7878, ghs_7979, glpat-gitlab_8080, xoxb-slack-8181, ",
            "AKIAIOSFODNN7EXAMPLE, PGPASSWORD=pg_env_secret, ",
            "github_pat_8888, and whsec_9999 while keeping sk-learn, --max-tokens=512, https://docs.rs/tokio#examples, and Check?"
        );
        let cleaned = sanitize_progress_text(raw_plan);
        for leaked in [
            "secret_q",
            "eyJhbGciOiJIUzI1NiJ9",
            "dXNlcjpwYXNz",
            "eyJ_JWT_SECRET",
            "SECRET_OAUTH_TOKEN",
            "dXNlcl9xdW90ZWQ=",
            "SECRET_JSON_TOK",
            "secret_x_api_key",
            "PG_URI_PW",
            "UPPER_URI_PW",
            "12345:AAHsecret_tg_bot",
            "AAHsecret_tg_bot",
            "frag_tok_99",
            "sk_live_1111",
            "rk_live_1212",
            "osk_test_2222",
            "tsk_live_3333",
            "csk_test_4444",
            "thk_live_5555",
            "dpl_test_6666",
            "1234567890abcdef",
            "ghp_7777",
            "gho_7878",
            "ghs_7979",
            "glpat-gitlab_8080",
            "xoxb-slack-8181",
            "AKIAIOSFODNN7EXAMPLE",
            "pg_env_secret",
            "github_pat_8888",
            "whsec_9999",
        ] {
            assert!(!cleaned.contains(leaked), "leaked `{leaked}` in `{cleaned}`");
        }
        assert!(cleaned.contains("https://api.example.com/v1/hooks?<redacted>"), "{cleaned}");
        assert!(cleaned.contains("postgres://<redacted>@db.internal:5432/app"), "{cleaned}");
        assert!(cleaned.contains("HTTPS://<redacted>@host.example/p"), "{cleaned}");
        assert!(cleaned.contains("https://api.telegram.org/bot<redacted>/getMe"), "{cleaned}");
        assert!(cleaned.contains("https://app.example.com/cb#<redacted>"), "{cleaned}");
        assert!(cleaned.contains("{\"Authorization\": \"<redacted>\"}"), "{cleaned}");
        assert!(cleaned.contains("X-Api-Key: <redacted>"), "{cleaned}");
        assert!(cleaned.contains("PGPASSWORD=<redacted>"), "{cleaned}");
        assert!(cleaned.contains("sk-learn"), "short non-key `sk-learn` should stay readable: {cleaned}");
        assert!(cleaned.contains("--max-tokens=512"), "non-secret numeric flag should stay readable: {cleaned}");
        assert!(cleaned.contains("https://docs.rs/tokio#examples"), "non-secret URL anchor should stay readable: {cleaned}");
        assert!(cleaned.ends_with("Check?"), "{cleaned}");

        // Unquoted assignment values with `@`, `,`, `;`, `)` plus suffix headers (`X-Goog-Api-Key`) and space-separated `--password`.
        assert_eq!(
            format_progress_step(
                "shell",
                "PGPASSWORD=p@ssw0rd,a;b)c psql --password hunter2 PWD=/t",
                None
            ),
            "Run: PGPASSWORD=<redacted> psql --password <redacted> PWD=/t"
        );
        let punct_redacted = sanitize_progress_text(
            "MYSQL_PWD=m@pw --password=a,SECRET1 PASSWORD=a;SECRET2 PASSWORD=a)SECRET3 X-Goog-Api-Key: GOOG_SEC_4 --max-tokens 512 PWD=/tmp"
        );
        for s in ["ssw0rd", "m@pw", "SECRET1", "SECRET2", "SECRET3", "GOOG_SEC_4"] {
            assert!(!punct_redacted.contains(s), "leaked `{s}` in `{punct_redacted}`");
        }
        assert!(punct_redacted.contains("X-Goog-Api-Key: <redacted>"), "{punct_redacted}");
        assert!(punct_redacted.contains("--max-tokens 512 PWD=/tmp"), "{punct_redacted}");

        // Shell: primary command before `|` or newline, `--body` / `--body-file` stripped, whitespace collapsed, <= 72 chars.
        let gh_cmd = "gh   issue   create --repo org/repo --title \"Fix crash\" --body \"sensitive body text ghp_leak\" | jq .url\nrm -rf /tmp/x";
        assert_eq!(
            format_progress_step("shell", gh_cmd, None),
            "Run: gh issue create --repo org/repo --title \"Fix crash\" …"
        );
        let body_file_cmd = "gh pr create --draft --body-file=/tmp/pr.md";
        assert_eq!(
            format_progress_step("shell", body_file_cmd, Some(2)),
            "[agent #2] Run: gh pr create --draft …"
        );
        let long_shell = format!("python3 scripts/run_check.py --flag {}", "α".repeat(90));
        let formatted_long = format_progress_step("shell", &long_shell, None);
        assert!(formatted_long.starts_with("Run: python3 scripts/run_check.py"));
        assert!(
            formatted_long.strip_prefix("Run: ").unwrap().chars().count() <= MAX_STEP_LABEL_CHARS,
            "{formatted_long}"
        );

        // Other humanized tools.
        assert_eq!(
            format_progress_step("load_skill", "load_skill omarchy-themes", None),
            "Load skill omarchy-themes"
        );
        assert_eq!(
            format_progress_step("find_tools", "find_tools create github issue", None),
            "Search tools: create github issue"
        );
        assert_eq!(
            format_progress_step("browser__navigate", "navigate https://docs.example.org/path?secret=1", None),
            "Opening docs.example.org..."
        );
    }

    #[test]
    fn turn_progress_truncates_long_step_lists_with_earlier_summary() {
        let t0 = tokio::time::Instant::now();
        let mut p = TurnProgress::new(t0);
        p.on_text_delta("Inspect 10 endpoints and report health.");
        for i in 1..=10 {
            let cid = format!("c{i}");
            p.on_tool_started(&cid, "shell", &format!("echo step {i}"), None, t0);
            p.on_tool_finished(&cid, i != 9, t0);
        }
        let rendered = p.render_done(t0 + Duration::from_secs(4));
        assert!(rendered.starts_with("✓ Done · 10 steps (4s)\nPlan: Inspect 10 endpoints and report health.\n\n… 2 earlier steps completed\n"), "{rendered}");
        assert!(!rendered.contains("echo step 1\n") && !rendered.contains("echo step 2\n"), "{rendered}");
        assert!(rendered.contains("✓ Run: echo step 3"), "{rendered}");
        assert!(rendered.contains("✗ Run: echo step 9"), "{rendered}");
        assert!(rendered.contains("✓ Run: echo step 10"), "{rendered}");
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum OutEvent {
        Progress { card_id: usize, is_edit: bool, sealed: bool, text: String },
        Approval(String),
        Secret(String),
        Message(String),
    }

    struct MockProgressChannel {
        rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Inbound>>,
        events: Mutex<Vec<OutEvent>>,
        active_card: Mutex<Option<usize>>,
        next_card_id: Mutex<usize>,
        progress_attempts: std::sync::atomic::AtomicUsize,
        fail_with: Mutex<Option<String>>,
        hang_progress: Mutex<Option<Duration>>,
        notify: tokio::sync::Notify,
    }

    impl MockProgressChannel {
        fn new(rx: mpsc::UnboundedReceiver<Inbound>) -> Self {
            Self {
                rx: tokio::sync::Mutex::new(rx),
                events: Mutex::new(Vec::new()),
                active_card: Mutex::new(None),
                next_card_id: Mutex::new(0),
                progress_attempts: std::sync::atomic::AtomicUsize::new(0),
                fail_with: Mutex::new(None),
                hang_progress: Mutex::new(None),
                notify: tokio::sync::Notify::new(),
            }
        }

        fn snapshot(&self) -> Vec<OutEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Channel for MockProgressChannel {
        async fn receive(&self) -> Result<Vec<Inbound>, ChannelError> {
            match self.rx.lock().await.recv().await {
                Some(m) => Ok(vec![m]),
                None => std::future::pending().await,
            }
        }

        async fn send(&self, text: &str) -> Result<(), ChannelError> {
            self.events.lock().unwrap().push(OutEvent::Message(text.to_string()));
            self.notify.notify_waiters();
            Ok(())
        }

        async fn send_approval_with_options(
            &self,
            _approval_id: &str,
            text: &str,
            _allows_always: bool,
        ) -> Result<(), ChannelError> {
            self.events.lock().unwrap().push(OutEvent::Approval(text.to_string()));
            self.notify.notify_waiters();
            Ok(())
        }

        async fn send_secret_card(&self, request: &SecretRequest, _url: Option<&str>) -> Result<(), ChannelError> {
            self.events.lock().unwrap().push(OutEvent::Secret(request.prompt.clone()));
            self.notify.notify_waiters();
            Ok(())
        }

        fn supports_progress(&self) -> bool {
            true
        }

        fn begin_turn(&self) {
            *self.active_card.lock().unwrap() = None;
        }

        async fn send_progress(&self, text: &str, mode: ProgressUpdate) -> Result<(), ChannelError> {
            self.progress_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let delay = *self.hang_progress.lock().unwrap();
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(err_msg) = self.fail_with.lock().unwrap().clone() {
                return Err(ChannelError::Temporary(err_msg));
            }
            let seals = matches!(mode, ProgressUpdate::SealOpen | ProgressUpdate::OpenAndSeal);
            let mut active = self.active_card.lock().unwrap();
            let (card_id, is_edit) = match *active {
                Some(id) => (id, true),
                None if mode == ProgressUpdate::SealOpen => return Ok(()),
                None => {
                    let mut next = self.next_card_id.lock().unwrap();
                    *next += 1;
                    if mode == ProgressUpdate::Live {
                        *active = Some(*next);
                    }
                    (*next, false)
                }
            };
            if seals {
                *active = None;
            }
            drop(active);
            self.events.lock().unwrap().push(OutEvent::Progress {
                card_id,
                is_edit,
                sealed: seals,
                text: text.to_string(),
            });
            self.notify.notify_waiters();
            Ok(())
        }
    }

    struct ScriptedHost {
        answered: tokio::sync::Notify,
    }

    #[async_trait]
    impl Host for ScriptedHost {
        async fn prompt(
            &self,
            _channel: &str,
            params: PromptParams,
            events: mpsc::Sender<Event>,
            cancel: CancellationToken,
        ) -> Result<Reply, String> {
            let session = "s-prog".to_string();
            let _ = events.send(Event::Session { session: session.clone() }).await;
            match params.text.as_str() {
                "quick" => {
                    for chunk in ["Hello! ", "No tools needed for this quick answer. ".repeat(30).as_str()] {
                        let _ = events.send(Event::TextDelta { text: chunk.to_string() }).await;
                    }
                    Ok(Reply::Turn {
                        session,
                        text: "Hello! Quick answer.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "three-steps" => {
                    let _ = events
                        .send(Event::TextDelta {
                            text: "I will load the skill, inspect disk usage, and clean the cache.".into(),
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "load_skill".into(),
                            summary: "load_skill disk-cleanup".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c1".into(),
                            ok: true,
                            preview: "SENSITIVE_SKILL_PREVIEW_NEVER_SHOW".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c2".into(),
                            tool: "shell".into(),
                            summary: "curl -H 'Authorization: Bearer sk_live_SECRET99' https://api.io/s?api_key=leak | head -n 5".into(),
                            agent: None,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(3100)).await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c2".into(),
                            ok: true,
                            preview: "SENSITIVE_STDOUT_PREVIEW_NEVER_SHOW".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c3".into(),
                            tool: "find_tools".into(),
                            summary: "find_tools notify desktop".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c3".into(),
                            ok: true,
                            preview: "SENSITIVE_TOOLS_PREVIEW_NEVER_SHOW".into(),
                            agent: None,
                        })
                        .await;
                    // Long final answer text deltas with no trailing ToolStarted must never enter plan_notes.
                    let _ = events
                        .send(Event::TextDelta {
                            text: "FINAL_ANSWER_DELTA_SHOULD_NOT_BE_A_PLAN ".repeat(30),
                        })
                        .await;
                    Ok(Reply::Turn {
                        session,
                        text: "Cleaned the cache and freed 1.2 GiB.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "approval-mid-turn" => {
                    let _ = events
                        .send(Event::TextDelta {
                            text: "I will check the directory, remove the old archive, and verify.".into(),
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "shell".into(),
                            summary: "ls -la /tmp/archive".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c1".into(),
                            ok: true,
                            preview: "archive.tar".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c2".into(),
                            tool: "shell".into(),
                            summary: "rm /tmp/archive/old.tar".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ApprovalRequested {
                            approval: Approval {
                                id: "ap-1".into(),
                                session: session.clone(),
                                tool: "shell".into(),
                                summary: "rm /tmp/archive/old.tar".into(),
                                reason: "deletes a file".into(),
                                always_ask: false,
                                once_only: true,
                                site: None,
                                channel: None,
                            },
                        })
                        .await;
                    self.answered.notified().await;
                    let _ = events
                        .send(Event::ApprovalResolved {
                            approval_id: "ap-1".into(),
                            decision: Decision::Allow,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c2".into(),
                            ok: true,
                            preview: "removed".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c3".into(),
                            tool: "shell".into(),
                            summary: "ls /tmp/archive".into(),
                            agent: None,
                        })
                        .await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c3".into(),
                            ok: true,
                            preview: "clean".into(),
                            agent: None,
                        })
                        .await;
                    Ok(Reply::Turn {
                        session,
                        text: "Removed old.tar and verified the directory.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "fast-single" => {
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "shell".into(),
                            summary: "date".into(),
                            agent: None,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c1".into(),
                            ok: true,
                            preview: "today".into(),
                            agent: None,
                        })
                        .await;
                    Ok(Reply::Turn {
                        session,
                        text: "It is Friday.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "slow-single" => {
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "shell".into(),
                            summary: "du -sh /var".into(),
                            agent: None,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    let _ = events
                        .send(Event::ToolFinished {
                            call_id: "c1".into(),
                            ok: true,
                            preview: "4.0G".into(),
                            agent: None,
                        })
                        .await;
                    Ok(Reply::Turn {
                        session,
                        text: "/var uses 4.0 GiB.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "slow-cancel" => {
                    let _ = events
                        .send(Event::TextDelta { text: "Checking network.".into() })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "shell".into(),
                            summary: "ping -c 10 example.org".into(),
                            agent: None,
                        })
                        .await;
                    cancel.cancelled().await;
                    Ok(Reply::Turn {
                        session,
                        text: String::new(),
                        stopped: StopReason::Cancelled,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                "fail-after-plan" => {
                    let _ = events
                        .send(Event::TextDelta { text: "Running migration.".into() })
                        .await;
                    let _ = events
                        .send(Event::ToolStarted {
                            call_id: "c1".into(),
                            tool: "shell".into(),
                            summary: "sqlx migrate run".into(),
                            agent: None,
                        })
                        .await;
                    Err("endpoint unreachable".into())
                }
                "long-flaky" => {
                    let _ = events
                        .send(Event::TextDelta { text: "Running 6 diagnostic checks.".into() })
                        .await;
                    for i in 1..=6 {
                        let cid = format!("c{i}");
                        let _ = events
                            .send(Event::ToolStarted {
                                call_id: cid.clone(),
                                tool: "shell".into(),
                                summary: format!("echo check {i}"),
                                agent: None,
                            })
                            .await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let _ = events
                            .send(Event::ToolFinished {
                                call_id: cid,
                                ok: true,
                                preview: "ok".into(),
                                agent: None,
                            })
                            .await;
                    }
                    Ok(Reply::Turn {
                        session,
                        text: "All 6 checks completed.".into(),
                        stopped: StopReason::Done,
                        refused_calls: 0,
                        failed_calls: 0,
                    })
                }
                _ => unreachable!(),
            }
        }

        fn answer(&self, _approval_id: &str, _decision: Decision) -> bool {
            self.answered.notify_one();
            true
        }
    }

    async fn wait_for_final_message(ch: &MockProgressChannel, expected: &str) {
        for _ in 0..100 {
            if ch
                .snapshot()
                .iter()
                .any(|e| matches!(e, OutEvent::Message(m) if m == expected))
            {
                return;
            }
            ch.notify.notified().await;
        }
        panic!("timed out waiting for `{expected}`, got: {:?}", ch.snapshot());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_tool_turn_sends_zero_progress_cards_and_multi_step_turn_edits_and_finalizes_in_place() {
        let (tx, rx) = mpsc::unbounded_channel();
        let ch = Arc::new(MockProgressChannel::new(rx));
        let host = Arc::new(ScriptedHost { answered: tokio::sync::Notify::new() });
        let dir = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let runner = Runner {
            name: "tg".into(),
            channel: ch.clone(),
            host,
            mode: ApprovalMode::Ask,
            read_only: false,
            previews: false,
            session_file: dir.path().join("s"),
            new_session_after: Duration::from_secs(3600),
            live: Arc::new(Mutex::new(Live::default())),
            max_backoff: Duration::from_millis(20),
            on_mode: None,
        };
        tokio::spawn(runner.run(stop.clone()));

        // 1. 0-tool quick answer sends ZERO progress cards.
        tx.send(Inbound::text("quick")).unwrap();
        wait_for_final_message(&ch, "Hello! Quick answer.").await;
        assert_eq!(ch.snapshot(), vec![OutEvent::Message("Hello! Quick answer.".into())]);
        ch.events.lock().unwrap().clear();

        // 2. Multi-step turn with pre-tool plan + 3 tools:
        //    creates 1 card (`is_edit: false`), edits it in place (`is_edit: true`, same `card_id: 1`),
        //    never leaks secrets or `ToolFinished.preview` or final-answer deltas, and finalizes to
        //    `✓ Done · 3 steps` BEFORE the final answer message!
        tx.send(Inbound::text("three-steps")).unwrap();
        wait_for_final_message(&ch, "Cleaned the cache and freed 1.2 GiB.").await;
        let log = ch.snapshot();
        assert!(log.len() >= 4, "{log:?}");

        // First event creates card 1 with Plan + running step 1.
        match &log[0] {
            OutEvent::Progress { card_id: 1, is_edit: false, sealed: false, text } => {
                assert!(text.starts_with("Working on it · step 1"), "{text}");
                assert!(text.contains("Plan: I will load the skill, inspect disk usage, and clean the cache."), "{text}");
                assert!(text.contains("⋯ Load skill disk-cleanup"), "{text}");
            }
            other => panic!("expected initial progress creation, got {other:?}"),
        }

        // Mid-turn in-place edit on card 1 shows completed step 1 (`✓`) and redacted running step 2 (`⋯`).
        assert!(
            log.iter().any(|e| matches!(
                e,
                OutEvent::Progress { card_id: 1, is_edit: true, sealed: false, text }
                    if text.contains("✓ Load skill disk-cleanup")
                        && text.contains("⋯ Run: curl -H 'Authorization: <redacted>' https://api.io/s?<redacted>")
            )),
            "expected mid-turn in-place edit on card 1, got: {log:?}"
        );

        // Second-to-last event seals card 1 to `✓ Done · 3 steps`, immediately before the final answer.
        match &log[log.len() - 2] {
            OutEvent::Progress { card_id: 1, is_edit: true, sealed: true, text } => {
                assert!(text.starts_with("✓ Done · 3 steps ("), "{text}");
                assert!(text.contains("✓ Load skill disk-cleanup"), "{text}");
                assert!(text.contains("✓ Search tools: notify desktop"), "{text}");
            }
            other => panic!("expected sealed final progress card before answer, got {other:?}"),
        }
        assert_eq!(log.last(), Some(&OutEvent::Message("Cleaned the cache and freed 1.2 GiB.".into())));

        // Verify ToolFinished.preview, unredacted secrets, and final-answer deltas NEVER appeared anywhere.
        for ev in &log {
            if let OutEvent::Progress { text, .. } = ev {
                assert!(!text.contains("NEVER_SHOW"), "ToolFinished.preview leaked into progress: {text}");
                assert!(!text.contains("sk_live_SECRET99"), "secret leaked into progress: {text}");
                assert!(!text.contains("api_key=leak"), "query string leaked into progress: {text}");
                assert!(!text.contains("FINAL_ANSWER_DELTA"), "final answer delta entered plan_notes: {text}");
            }
        }
        stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn approval_seals_progress_card_above_prompt_and_opens_fresh_card_below_approval() {
        let (tx, rx) = mpsc::unbounded_channel();
        let ch = Arc::new(MockProgressChannel::new(rx));
        let host = Arc::new(ScriptedHost { answered: tokio::sync::Notify::new() });
        let dir = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let runner = Runner {
            name: "tg".into(),
            channel: ch.clone(),
            host,
            mode: ApprovalMode::Ask,
            read_only: false,
            previews: false,
            session_file: dir.path().join("s"),
            new_session_after: Duration::from_secs(3600),
            live: Arc::new(Mutex::new(Live::default())),
            max_backoff: Duration::from_millis(20),
            on_mode: None,
        };
        tokio::spawn(runner.run(stop.clone()));

        tx.send(Inbound::text("approval-mid-turn")).unwrap();
        for _ in 0..50 {
            if ch.snapshot().iter().any(|e| matches!(e, OutEvent::Approval(_))) {
                break;
            }
            ch.notify.notified().await;
        }
        let before_answer = ch.snapshot();
        let approval_idx = before_answer
            .iter()
            .position(|e| matches!(e, OutEvent::Approval(_)))
            .expect("approval prompt sent");
        // Immediately above `Allow this?`, card 1 was sealed with `Waiting for approval · step 2` and `⏸`.
        match &before_answer[approval_idx - 1] {
            OutEvent::Progress { card_id: 1, is_edit: true, sealed: true, text } => {
                assert!(text.starts_with("Waiting for approval · step 2 ("), "{text}");
                assert!(text.contains("✓ Run: ls -la /tmp/archive"), "{text}");
                assert!(text.contains("⏸ Run: rm /tmp/archive/old.tar"), "{text}");
            }
            other => panic!("expected sealed card 1 above approval prompt, got {other:?}"),
        }

        // User approves; post-approval tool call opens a brand-new card (`card_id: 2`, `is_edit: false`)
        // below the approval prompt and seals it before the final answer!
        tx.send(Inbound::text("yes")).unwrap();
        wait_for_final_message(&ch, "Removed old.tar and verified the directory.").await;
        let full = ch.snapshot();
        let post_approval = &full[approval_idx + 1..];
        assert!(
            post_approval.iter().any(|e| matches!(
                e,
                OutEvent::Progress { card_id: 2, is_edit: false, sealed: false, .. }
            )),
            "expected fresh post-approval card 2 below approval prompt, got: {post_approval:?}"
        );
        match &post_approval[post_approval.len() - 2] {
            OutEvent::Progress { card_id: 2, is_edit: true, sealed: true, text } => {
                assert!(text.starts_with("✓ Done · 3 steps ("), "{text}");
                assert!(text.contains("✓ Run: rm /tmp/archive/old.tar"), "{text}");
                assert!(text.contains("✓ Run: ls /tmp/archive"), "{text}");
            }
            other => panic!("expected card 2 to finalize before answer, got {other:?}"),
        }
        assert_eq!(
            post_approval.last(),
            Some(&OutEvent::Message("Removed old.tar and verified the directory.".into()))
        );
        stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn initial_delay_skips_fast_single_tool_and_finalizes_stopped_or_failed_turns() {
        let (tx, rx) = mpsc::unbounded_channel();
        let ch = Arc::new(MockProgressChannel::new(rx));
        let host = Arc::new(ScriptedHost { answered: tokio::sync::Notify::new() });
        let dir = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let runner = Runner {
            name: "tg".into(),
            channel: ch.clone(),
            host,
            mode: ApprovalMode::Ask,
            read_only: false,
            previews: false,
            session_file: dir.path().join("s"),
            new_session_after: Duration::from_secs(3600),
            live: Arc::new(Mutex::new(Live::default())),
            max_backoff: Duration::from_millis(20),
            on_mode: None,
        };
        tokio::spawn(runner.run(stop.clone()));

        // 1. Ultra-fast (<0.8s) single-tool turn with no plan note sends ZERO progress cards.
        tx.send(Inbound::text("fast-single")).unwrap();
        wait_for_final_message(&ch, "It is Friday.").await;
        assert_eq!(ch.snapshot(), vec![OutEvent::Message("It is Friday.".into())]);
        ch.events.lock().unwrap().clear();

        // 2. Multi-second (>=0.8s) single-tool turn posts live card at 0.8s and finalizes to `✓ Done · 1 step`.
        tx.send(Inbound::text("slow-single")).unwrap();
        wait_for_final_message(&ch, "/var uses 4.0 GiB.").await;
        let slow_log = ch.snapshot();
        assert!(
            slow_log.iter().any(|e| matches!(
                e,
                OutEvent::Progress { is_edit: false, sealed: false, text, .. }
                    if text.starts_with("Working on it · step 1 (") && text.contains("⋯ Run: du -sh /var")
            )),
            "{slow_log:?}"
        );
        assert!(
            slow_log.iter().any(|e| matches!(
                e,
                OutEvent::Progress { is_edit: true, sealed: true, text, .. }
                    if text.starts_with("✓ Done · 1 step (") && text.contains("✓ Run: du -sh /var")
            )),
            "{slow_log:?}"
        );
        ch.events.lock().unwrap().clear();

        // 3. Cancelled turn finalizes open card to `⏹ Stopped · step 1`.
        tx.send(Inbound::text("slow-cancel")).unwrap();
        for _ in 0..50 {
            if ch.snapshot().iter().any(|e| matches!(e, OutEvent::Progress { .. })) {
                break;
            }
            ch.notify.notified().await;
        }
        tx.send(Inbound::text("stop")).unwrap();
        wait_for_final_message(&ch, "Stopped.").await;
        let cancel_log = ch.snapshot();
        assert!(
            cancel_log.iter().any(|e| matches!(
                e,
                OutEvent::Progress { is_edit: true, sealed: true, text, .. }
                    if text.starts_with("⏹ Stopped · step 1 (")
            )),
            "{cancel_log:?}"
        );
        ch.events.lock().unwrap().clear();

        // 4. Failed turn finalizes open card to `✗ Failed at step 1` and marks running step `✗`.
        tx.send(Inbound::text("fail-after-plan")).unwrap();
        wait_for_final_message(&ch, "That did not work: endpoint unreachable").await;
        let fail_log = ch.snapshot();
        assert!(
            fail_log.iter().any(|e| matches!(
                e,
                OutEvent::Progress { is_edit: true, sealed: true, text, .. }
                    if text.starts_with("✗ Failed at step 1 (") && text.contains("✗ Run: sqlx migrate run")
            )),
            "{fail_log:?}"
        );
        stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn progress_honors_retry_after_backs_off_gives_up_after_three_failures_and_caps_hung_sends() {
        use std::sync::atomic::Ordering;

        let (tx, rx) = mpsc::unbounded_channel();
        let ch = Arc::new(MockProgressChannel::new(rx));
        let host = Arc::new(ScriptedHost { answered: tokio::sync::Notify::new() });
        let dir = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let runner = Runner {
            name: "tg".into(),
            channel: ch.clone(),
            host,
            mode: ApprovalMode::Ask,
            read_only: false,
            previews: false,
            session_file: dir.path().join("s"),
            new_session_after: Duration::from_secs(3600),
            live: Arc::new(Mutex::new(Live::default())),
            max_backoff: Duration::from_millis(20),
            on_mode: None,
        };
        tokio::spawn(runner.run(stop.clone()));

        // (a) `Too Many Requests: retry after 30` (>= 15s) disables progress immediately for the
        //     remainder of the 30s turn (`1` attempt total), while still delivering the final answer!
        *ch.fail_with.lock().unwrap() = Some("Telegram returned Too Many Requests: retry after 30".into());
        ch.progress_attempts.store(0, Ordering::SeqCst);
        tx.send(Inbound::text("long-flaky")).unwrap();
        wait_for_final_message(&ch, "All 6 checks completed.").await;
        assert_eq!(
            ch.progress_attempts.load(Ordering::SeqCst),
            1,
            "retry_after >= 15s must stop retrying progress immediately for the rest of the turn"
        );
        assert_eq!(ch.snapshot(), vec![OutEvent::Message("All 6 checks completed.".into())]);
        ch.events.lock().unwrap().clear();

        // (b) Transient `502 Bad Gateway` backs off (`4s`, `8s`) and gives up after 3 consecutive
        //     failures across a 30s 6-step turn (exactly 3 attempts, never hammering every 2-3s).
        *ch.fail_with.lock().unwrap() = Some("Telegram returned 502 Bad Gateway".into());
        ch.progress_attempts.store(0, Ordering::SeqCst);
        tx.send(Inbound::text("long-flaky")).unwrap();
        wait_for_final_message(&ch, "All 6 checks completed.").await;
        assert_eq!(
            ch.progress_attempts.load(Ordering::SeqCst),
            3,
            "transient errors must back off and disable progress after 3 consecutive failures"
        );
        assert_eq!(ch.snapshot(), vec![OutEvent::Message("All 6 checks completed.".into())]);
        ch.events.lock().unwrap().clear();

        // (c) Hung `send_progress` (40s) times out at 5s (`PROGRESS_SEND_TIMEOUT`) and gives up after
        //     3 timeouts without blocking the final answer.
        *ch.fail_with.lock().unwrap() = None;
        *ch.hang_progress.lock().unwrap() = Some(Duration::from_secs(40));
        ch.progress_attempts.store(0, Ordering::SeqCst);
        tx.send(Inbound::text("long-flaky")).unwrap();
        wait_for_final_message(&ch, "All 6 checks completed.").await;
        assert_eq!(ch.progress_attempts.load(Ordering::SeqCst), 3);
        assert_eq!(ch.snapshot(), vec![OutEvent::Message("All 6 checks completed.".into())]);
        stop.cancel();
    }
}
