//! One channel's loop: wait for a message, run it as a turn, send the answer back. While
//! a turn runs the loop keeps listening, because the next message may be the answer to an
//! approval or a request to stop.

use crate::{Channel, ChannelError, Host, Inbound, MenuAction, MenuItem};
use omakai_core::CancellationToken;
use omakai_proto::{Approval, Asking, Decision, Event, PromptParams, Reply};
use std::collections::HashSet;
use std::path::PathBuf;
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
}

pub struct Runner {
    pub name: String,
    pub channel: Arc<dyn Channel>,
    pub host: Arc<dyn Host>,
    pub yolo: bool,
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
}

enum Note {
    Event(Event),
    Done(Result<Reply, String>),
}

struct Turn {
    cancel: CancellationToken,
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
        let mut pending_menu: Option<TextMenu> = None;
        // Whether this conversation's chat was sent a link to the live view. Only then does
        // an idle `stop` mean "close it".
        let mut live_link_sent = false;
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
                Some(note) = notes.recv() => self.on_note(note, &mut turn, &mut live_link_sent, &mut inbox).await,
                Some(message) = inbox.recv() => self.on_message(message, &mut turn, &mut pending_menu, &mut live_link_sent, &notes_tx).await,
                _ = typing_wait => {
                    if let Some(running) = turn.as_mut() {
                        self.ping_working(running);
                    }
                }
            }
        }
        reader.abort();
        // The loop ends when the channel is removed or disabled, or the daemon stops: a link
        // to a Space must not outlive the chat it was sent to.
        self.host.revoke_artifact_links(&self.name);
        if let Some(mut turn) = turn {
            turn.stop();
            for id in &turn.pending_secrets {
                self.host.revoke_secret_url(id);
            }
            self.host.browser_turn_ended(&self.name);
        }
        if self.previews {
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

    async fn on_message(
        &self,
        message: Inbound,
        turn: &mut Option<Turn>,
        pending_menu: &mut Option<TextMenu>,
        live_link_sent: &mut bool,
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
                self.handle_spaces_command(arg, pending_menu).await;
            }
            return;
        }
        let text = message.text.trim();
        if text.is_empty() {
            return;
        }
        let word = text.to_lowercase();
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');

        if let Some(running) = turn {
            if let Some(approval) = &running.asking {
                let decision = match word {
                    "yes" | "y" | "ok" | "allow" => Some(Decision::Allow),
                    "always" => Some(Decision::AllowSession),
                    "no" | "n" | "deny" => Some(Decision::Deny),
                    _ => None,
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
                    None if matches!(word, "stop" | "cancel" | "/stop") => {
                        running.stop();
                        let _ = self.say("Stopping.").await;
                    }
                    None => {
                        let hint = if approval.always_ask { "Reply yes or no." } else { "Reply yes, always, or no." };
                        let _ = self.say(&format!("Waiting for your answer about `{}`. {hint}", approval.summary)).await;
                    }
                }
            } else if matches!(word, "stop" | "cancel" | "/stop") {
                running.stop();
                let _ = self.say("Stopping.").await;
            } else {
                let _ = self.say("Still working on your last message. Send stop to cancel it.").await;
            }
            return;
        }

        // A numbered menu is answered by the very next message, soon after it was shown, or
        // not at all: a number sent later is an ordinary message again.
        let menu = pending_menu.take().filter(|m| m.shown.elapsed() < MENU_REPLY_WINDOW);

        if matches!(word, "/new" | "new") {
            self.host.revoke_artifact_links(&self.name);
            let _ = std::fs::remove_file(&self.session_file);
            if self.previews {
                self.host.browser_session_ended(&self.name);
            }
            *live_link_sent = false;
            let _ = self.say("Started a new conversation.").await;
            return;
        }

        if let Some(menu) = menu
            && text.bytes().all(|b| b.is_ascii_digit())
        {
            match text.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| menu.choices.get(i)) {
                Some(chosen) => {
                    let chosen = chosen.clone();
                    Box::pin(self.on_message(Inbound::text(chosen), turn, pending_menu, live_link_sent, notes)).await;
                }
                None => {
                    let _ = self.say(&format!("Choose a number from 1 to {}, or send /spaces.", menu.choices.len())).await;
                    // Still the same menu and the same deadline: a mistyped number gets another try.
                    *pending_menu = Some(menu);
                }
            }
            return;
        }

        if let Some(arg) = parse_spaces_command(text) {
            self.handle_spaces_command(arg, pending_menu).await;
            return;
        }

        // Nothing runs, so `stop` can only mean the live view this chat was sent a link to.
        // With no such link the word is an answer to the model, as on a channel without one.
        if self.previews && *live_link_sent && matches!(word, "stop" | "cancel" | "/stop") {
            self.host.browser_session_ended(&self.name);
            *live_link_sent = false;
            let _ = self.say("Closed the live browser view.").await;
            return;
        }

        self.channel.begin_turn();
        let cancel = CancellationToken::new();
        let session = self.session();
        // Only a channel that shows the page gets a way to watch it, and a read-only one
        // can watch and stop but not act: taking control changes things. A fresh conversation
        // drops any previous live-view link first.
        if self.previews {
            if session.is_none() {
                self.host.browser_session_ended(&self.name);
                *live_link_sent = false;
            }
            self.host.browser_turn_started(&self.name, cancel.clone(), !self.read_only);
        }
        let params = PromptParams {
            session,
            text: text.to_string(),
            cwd: std::env::var("HOME").ok(),
            space: None,
            unattended: None,
            asking: Some(if self.read_only {
                Asking::ReadOnly
            } else if self.yolo {
                Asking::Never
            } else {
                Asking::Ask
            }),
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
            cancel,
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
        live_link_sent: &mut bool,
        inbox: &mut mpsc::Receiver<Inbound>,
    ) {
        match note {
            Note::Event(Event::Session { session }) => self.remember(&session),
            Note::Event(Event::SecretRequested { request }) => {
                // A read-only channel changes nothing, so it is never handed a way to store a
                // secret (the tool refuses there before it asks; this holds even if it did not).
                let url = if self.read_only { None } else { self.host.secret_entry_url(&self.name, &request) };
                if let Some(running) = turn {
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
                let prompt = match &approval.site {
                    Some(site) => format!(
                        "Let Omakai browse {site}?\n`{}`\nReply yes for this request, always to remember {site}, or no. It still asks before a password or a code, and before leaving {site}. To take an always back, run on the computer: omakai site remove {site}",
                        approval.summary
                    ),
                    None if approval.always_ask => format!("Allow this?\n`{}`\n{}\nReply yes or no.", approval.summary, approval.reason),
                    None => format!(
                        "Allow this?\n`{}`\n{}\nReply yes, always (for this chat), or no.",
                        approval.summary, approval.reason
                    ),
                };
                let sent = match self.channel.send_approval(&approval.id, &prompt).await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        tracing::warn!(channel = %self.name, "could not send approval prompt: {e}");
                        Err(e)
                    }
                };
                if sent.is_ok() {
                    // Drain any messages queued before the prompt finished sending (including while
                    // rate-paced) so an earlier "yes" cannot approve a command the user never saw,
                    // while still honoring any queued "stop" / "cancel".
                    let mut cancelled = false;
                    let mut dropped = 0usize;
                    while let Ok(stale) = inbox.try_recv() {
                        let w = stale.text.trim().to_ascii_lowercase();
                        if matches!(w.as_str(), "stop" | "cancel" | "/stop") {
                            cancelled = true;
                        } else if !w.is_empty() {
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
            Note::Event(Event::ToolStarted { call_id, tool, summary }) => {
                if self.previews
                    && tool.starts_with("browser__")
                    && let Some(turn) = turn
                {
                    self.host.set_browser_activity(&browser_activity_label(&tool, &summary));
                    turn.used_browser = true;
                    if tool == "browser__close_live" {
                        turn.close_live_calls.insert(call_id);
                    } else if PAGE_CHANGING.contains(&tool.as_str()) {
                        turn.browsing.insert(call_id);
                    }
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
                *live_link_sent |= turn.sent_live_link().await;
                turn.last_preview = Some(Instant::now());
                turn.preview_due = false;
                turn.picture = Some(self.show_page(PREVIEW_SETTLE));
            }
            Note::Event(_) => {}
            Note::Done(result) => {
                let was_cancelled = turn.as_ref().is_some_and(|t| t.cancel.is_cancelled());
                let close_live = turn.as_ref().is_some_and(|t| t.close_live);
                if self.previews {
                    if was_cancelled {
                        self.host.browser_session_ended(&self.name);
                        *live_link_sent = false;
                        self.host.set_browser_activity("Stopped");
                    } else {
                        self.host.browser_turn_ended(&self.name);
                        self.host.set_browser_activity("Completed");
                    }
                }
                if let Some(mut done) = turn.take() {
                    for id in &done.pending_secrets {
                        self.host.revoke_secret_url(id);
                    }
                    done.drop_typing();
                    // A turn that was stopped or failed shows nothing more.
                    if done.cancel.is_cancelled() || result.is_err() {
                        done.stop();
                    } else {
                        // The answer must not arrive before the page it is about. No turn
                        // is running now, and each picture gives up after `PREVIEW_LIMIT`.
                        let mut sent = false;
                        if let Some(picture) = done.picture.take() {
                            sent |= picture.await.unwrap_or(false);
                        }
                        if done.preview_due && !self.host.browser_has_live_viewer(&self.name) {
                            sent |= self.show_page(Duration::ZERO).await.unwrap_or(false);
                        }
                        *live_link_sent |= sent;
                    }
                    // A turn that failed keeps its live view, and the link an earlier
                    // picture of it carried.
                    if !was_cancelled {
                        *live_link_sent |= done.sent_live_link().await;
                    }
                }
                let ok_turn = result.is_ok();
                match result {
                    Ok(Reply::Turn { session, text, .. }) => {
                        self.remember(&session);
                        let text = text.trim();
                        let _ = self.say(if text.is_empty() { "Done." } else { text }).await;
                    }
                    Ok(_) => {}
                    Err(why) => {
                        let _ = self.say(&format!("That did not work: {why}")).await;
                    }
                }
                if self.previews && close_live && ok_turn && !was_cancelled {
                    self.host.browser_session_ended(&self.name);
                    *live_link_sent = false;
                }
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
                let Some(mut preview) = host.browser_preview().await else { return false };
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

    fn remember(&self, session: &str) {
        if let Some(dir) = self.session_file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&self.session_file, session) {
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
