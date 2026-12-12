//! The agent loop: one user turn is a series of model calls and tool calls, each appended
//! to the session as it happens.
//!
//! Cache discipline: a request is always `system prompt + stored messages`, with the
//! session's stored tool specs. Nothing already sent is ever rebuilt or reordered, so
//! request N is a byte prefix of request N+1 (compaction, logged, is the one exception).

use crate::store::{Origin, SessionRecord, Store};
use crate::{meta, prompt};
use anyhow::{Context, Result, anyhow, bail};
use futures::future::BoxFuture;
use omakai_core::proto::{Approval, ApprovalMode, Asking, Decision, Event, PromptParams, Reply, SessionInfo, SiteInfo, StopReason, TurnMetrics};
use omakai_core::{
    ApprovalJudge, Approver, CancellationToken, ChatRequest, Config, JudgeRequest, JudgeVerdict, Message, ModelEvent,
    ModelManager, Risk, Role, SkillSource, Tool, ToolCall, ToolCtx, ToolOutput, ToolProvider, ToolSpec,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Used when the model manager does not know the context size.
const DEFAULT_CONTEXT_TOKENS: u32 = 32768;
/// Compact when the request is estimated above this share of the model's context...
const COMPACT_ABOVE: f64 = 0.75;
/// ...and drop whole turns until it is below this share, so compaction (which restarts
/// the prompt cache) stays rare.
const COMPACT_TO: f64 = 0.50;
const PREVIEW_CHARS: usize = 200;
const CANCELLED_NOTE: &str = "[Cancelled by the user.]";
const FAILED_NOTE: &str = "[No answer: the model call failed.]";
const MAX_ALLOWED_SESSIONS: usize = 256;

/// Callback returning the compact context block for an active Space.
pub type SpaceContextFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

fn is_valid_space_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && (s.as_bytes()[0].is_ascii_lowercase() || s.as_bytes()[0].is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub struct AgentDeps {
    pub config: Config,
    pub store: Arc<Store>,
    pub models: Arc<dyn ModelManager>,
    /// `omarchy`, `hyprctl`, `shell`, `load_skill` — in this order.
    pub core_tools: Vec<Arc<dyn Tool>>,
    /// Deferred tools (MCP): reached through `find_tools` and `call_tool`, never listed in the prompt.
    pub deferred: Vec<Arc<dyn ToolProvider>>,
    pub skills: Arc<dyn SkillSource>,
    pub approver: Arc<dyn Approver>,
    /// The Omarchy commands that may fit a request, one per line. Used when
    /// `agent.command_hints` is on.
    pub hints: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    /// Desktop context (date, active window). Called once per turn; goes in the user message.
    pub context: Arc<dyn Fn() -> BoxFuture<'static, String> + Send + Sync>,
    /// Compact context block for an active Space (instructions & artifacts). Called once per turn;
    /// goes inside `<context>` in the user message so the prompt cache stays byte-stable.
    pub space_context: Option<SpaceContextFn>,
}

pub struct Agent {
    deps: AgentDeps,
    /// Optional decision model judge used in `auto` approval mode.
    judge: Option<Arc<dyn ApprovalJudge>>,
    /// Core tools by name, with the specs captured once at construction.
    core: Vec<(String, Arc<dyn Tool>)>,
    /// Tool specs for new sessions: the core tools, then `find_tools` and `call_tool`.
    specs: Vec<ToolSpec>,
    /// Per session: `(tool, full_args_json)` pairs the user allowed for the rest of the session.
    allowed: Mutex<HashMap<String, HashSet<(String, String)>>>,
    next_approval: AtomicU64,
    /// Turns running now. A prime never starts while one is.
    turns: std::sync::atomic::AtomicUsize,
    /// Serializes all model requests across turns and read-ahead primes (single-slot local server).
    model_slot: tokio::sync::Mutex<()>,
    /// Prime calls so far; a waiting call runs only if it is still the newest.
    prime_calls: AtomicU64,
}

/// Counts a turn out again however it ends.
struct Running<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What one turn carries around.
struct Turn<'a> {
    session: &'a str,
    user_prompt: &'a str,
    cwd: PathBuf,
    space: Option<String>,
    events: &'a mpsc::Sender<Event>,
    cancel: &'a CancellationToken,
    /// Set when nobody is there to approve: what may run anyway.
    unattended: Option<&'a omakai_core::proto::Unattended>,
    asking: Option<Asking>,
    /// True once this session has read untrusted external content.
    tainted: AtomicBool,
    /// Web sites the user allowed for this turn only.
    sites: Mutex<HashSet<String>>,
    /// Skills loaded during this turn, used to pass skill `approval_policy` hints to `auto` mode.
    loaded_skills: Mutex<Vec<String>>,
}

impl Turn<'_> {
    fn is_tainted(&self) -> bool {
        self.tainted.load(Ordering::SeqCst)
    }
}

impl Agent {
    pub fn new(deps: AgentDeps) -> Self {
        let core: Vec<(String, Arc<dyn Tool>)> = deps.core_tools.iter().map(|t| (t.spec().name, t.clone())).collect();
        let mut specs: Vec<ToolSpec> = deps.core_tools.iter().map(|t| t.spec()).collect();
        specs.extend(prompt::meta_tool_specs());
        Self {
            deps,
            judge: None,
            core,
            specs,
            allowed: Mutex::default(),
            next_approval: AtomicU64::new(1),
            turns: Default::default(),
            model_slot: Default::default(),
            prime_calls: AtomicU64::new(0),
        }
    }

    /// Attach a decision-model [`ApprovalJudge`] for `auto` approval mode.
    pub fn with_judge(mut self, judge: Arc<dyn ApprovalJudge>) -> Self {
        self.judge = Some(judge);
        self
    }

    /// The sessions started at the desktop, or with `all` every session.
    pub fn sessions(&self, limit: u32, all: bool) -> Result<Vec<SessionInfo>> {
        self.deps.store.list(limit, all)
    }

    /// The web sites the person allowed with "always", newest first.
    pub fn allowed_sites(&self) -> Result<Vec<SiteInfo>> {
        self.deps.store.list_allowed_sites()
    }

    /// Stop allowing a site. False when it was not allowed.
    pub fn forget_site(&self, site: &str) -> Result<bool> {
        self.deps.store.revoke_site(site)
    }

    /// `Reply::Transcript`
    pub fn transcript(&self, session: &str) -> Result<Reply> {
        let (session, entries) = self.deps.store.transcript(session)?;
        Ok(Reply::Transcript { session, entries })
    }

    /// Run one user turn that came from the desktop. See [`Agent::run_turn_from`].
    pub async fn run_turn(&self, params: PromptParams, events: mpsc::Sender<Event>, cancel: CancellationToken) -> Result<Reply> {
        self.run_turn_from(Origin::Desktop, params, events, cancel).await
    }

    /// Run one user turn and return `Reply::Turn`. Every message is stored as it happens,
    /// so a crash or cancel loses nothing that was already said. `origin` is where the turn
    /// came from; a session it starts keeps it, and a session it continues keeps its own.
    pub async fn run_turn_from(
        &self,
        origin: Origin,
        params: PromptParams,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> Result<Reply> {
        let text = params.text.trim();
        if text.is_empty() {
            bail!("The prompt is empty. Type what you want Omakai to do.");
        }
        // The model serves one request at a time. Increment `turns` first so no new prime
        // starts while this turn runs; each model call acquires `model_slot` and drops it
        // before tools and approvals run.
        self.turns.fetch_add(1, Ordering::SeqCst);
        let _running = Running(&self.turns);
        let store = &self.deps.store;
        let client = self
            .deps
            .models
            .client()
            .await
            .context("No model is running. Start one with: omakai model use <recipe> (see: omakai model list)")?;
        let active = self.deps.models.active().await;
        let reasoning_effort = active.as_ref().and_then(|m| self.reasoning_effort(m));
        let context_tokens = active.map(|m| m.context_tokens).filter(|t| *t > 0).unwrap_or(DEFAULT_CONTEXT_TOKENS);

        let session = match &params.session {
            Some(id) => store
                .session(id)?
                .ok_or_else(|| anyhow!("Session {id} was not found. List sessions with: omakai sessions"))?,
            None => self.new_session(&origin)?,
        };
        let active_space = match params.space.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(sp) => {
                if !is_valid_space_slug(sp) {
                    bail!("Invalid space name `{sp}`: use lowercase letters, digits, '-' or '_'.");
                }
                if session.space.as_deref() != Some(sp) {
                    store.set_space(&session.id, Some(sp))?;
                }
                Some(sp.to_string())
            }
            None => session.space.clone(),
        };
        let _ = events.send(Event::Session { session: session.id.clone() }).await;

        let desktop = (self.deps.context)().await;
        let full_context = self.merge_space_context(&desktop, active_space.as_deref());
        let commands = match (&self.deps.hints, self.deps.config.agent.command_hints) {
            (Some(hints), true) => hints(text),
            _ => String::new(),
        };
        let user = Message::user(prompt::user_message_with(&full_context, text, &commands));
        store.append(&session.id, &user)?;
        let mut history = store.messages(&session.id, session.cut_seq)?;
        let mut compacted = session.cut_seq > 0;

        let tools_bytes = serde_json::to_string(&session.tools).map(|s| s.len()).unwrap_or(0);
        let turn = Turn {
            session: &session.id,
            user_prompt: params.text.trim(),
            cwd: params
                .cwd
                .as_deref()
                .filter(|c| !c.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("/")),
            space: active_space,
            events: &events,
            cancel: &cancel,
            unattended: params.unattended.as_ref(),
            asking: params.asking,
            tainted: AtomicBool::new(session.tainted),
            sites: Mutex::default(),
            loaded_skills: Mutex::default(),
        };
        let reply = |text: String, stopped| Ok(Reply::Turn { session: session.id.clone(), text, stopped });
        let mut last_text = String::new();

        for step in 0..self.deps.config.agent.max_steps.max(1) {
            if cancel.is_cancelled() {
                self.close_open_turn(&session.id, &history, CANCELLED_NOTE);
                return reply(last_text, StopReason::Cancelled);
            }

            let fixed_bytes = session.system_prompt.len() + prompt::COMPACTION_NOTE.len() + tools_bytes;
            if let Some(cut) = choose_cut(&history, fixed_bytes, context_tokens) {
                store.set_cut(&session.id, cut)?;
                let before = history.len();
                history.retain(|(seq, _)| *seq >= cut);
                compacted = true;
                tracing::info!(
                    session = %session.id,
                    dropped_messages = before - history.len(),
                    kept_messages = history.len(),
                    "history compacted: the oldest turns were dropped, so the next model call misses the prompt cache once"
                );
            }

            let request = ChatRequest {
                messages: request_messages(&session.system_prompt, compacted, &history),
                tools: session.tools.clone(),
                max_tokens: Some(self.deps.config.agent.max_output_tokens),
                temperature: None,
                reasoning_effort: reasoning_effort.clone(),
            };

            // Serialize model calls across sessions and primes (single-slot local server),
            // and drop the slot immediately after the model finishes so tools/approvals do not hold it.
            let slot = tokio::select! {
                slot = self.model_slot.lock() => slot,
                _ = cancel.cancelled() => {
                    self.close_open_turn(&session.id, &history, CANCELLED_NOTE);
                    return reply(last_text, StopReason::Cancelled);
                }
            };
            // Run the call and forward its deltas as they arrive. If the client pauses or lags,
            // coalesce overflow into `pending` (bounded by `max_output_tokens`) so we neither drop
            // bytes nor hold `model_slot` waiting on a slow reader.
            let (tx, mut rx) = mpsc::channel::<ModelEvent>(64);
            let chat = client.chat(request, tx, cancel.clone());
            tokio::pin!(chat);
            let mut streamed = String::new();
            let mut pending: VecDeque<Event> = VecDeque::new();
            let outcome = loop {
                tokio::select! {
                    out = &mut chat => {
                        while let Ok(ev) = rx.try_recv() {
                            enqueue_delta(ev, &events, &mut streamed, &mut pending);
                        }
                        break Some(out);
                    }
                    Some(ev) = rx.recv() => enqueue_delta(ev, &events, &mut streamed, &mut pending),
                    Ok(permit) = events.reserve(), if !pending.is_empty() => {
                        if let Some(ev) = pending.pop_front() {
                            permit.send(ev);
                        }
                    }
                    _ = cancel.cancelled() => break None,
                }
            };
            drop(slot);
            let outcome = match outcome {
                Some(Ok(outcome)) => outcome,
                None | Some(Err(_)) if cancel.is_cancelled() => {
                    let said = if streamed.trim().is_empty() { CANCELLED_NOTE } else { streamed.as_str() };
                    store.append(&session.id, &Message::assistant(said, vec![]))?;
                    return reply(streamed, StopReason::Cancelled);
                }
                Some(Err(e)) => {
                    self.close_open_turn(&session.id, &history, FAILED_NOTE);
                    return Err(e.context(format!("The model call failed (step {} of this turn)", step + 1)));
                }
                None => bail!("The model call stopped without a result."),
            };

            // Deliver any deltas buffered while the client fell behind, after releasing `model_slot`.
            while let Some(ev) = pending.pop_front() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = events.send(ev) => {
                        if res.is_err() {
                            break;
                        }
                    }
                }
            }
            if cancel.is_cancelled() {
                let said = if streamed.trim().is_empty() { CANCELLED_NOTE } else { streamed.as_str() };
                store.append(&session.id, &Message::assistant(said, vec![]))?;
                return reply(streamed, StopReason::Cancelled);
            }

            let usage = &outcome.usage;
            let _ = events
                .send(Event::Metrics {
                    metrics: TurnMetrics {
                        prompt_tokens: usage.prompt_tokens,
                        cached_tokens: usage.cached_tokens,
                        completion_tokens: usage.completion_tokens,
                        ttft_ms: usage.ttft_ms,
                        total_ms: usage.total_ms,
                    },
                })
                .await;
            tracing::debug!(
                session = %session.id,
                step,
                prompt_tokens = usage.prompt_tokens,
                cached_tokens = usage.cached_tokens,
                "model call"
            );

            // The assistant message is stored exactly as the model produced it.
            let assistant = outcome.message;
            let seq = store.append(&session.id, &assistant)?;
            if !assistant.content.is_empty() {
                last_text = assistant.content.clone();
            }
            let calls = assistant.tool_calls.clone();
            history.push((seq, assistant));
            if calls.is_empty() {
                return reply(last_text, StopReason::Done);
            }

            // Every call gets a result message, even after a cancel: a call without a
            // result would make the stored history invalid for the next turn.
            for call in &calls {
                let output = if cancel.is_cancelled() {
                    ToolOutput::error("Not run: the user cancelled.")
                } else {
                    self.run_call(call, &turn).await
                };
                let failed = output.is_error;
                let result = Message::tool_result(call.id.clone(), output.content);
                let seq = store.append(&session.id, &result)?;
                if failed {
                    store.mark_failed(&session.id, seq)?;
                }
                history.push((seq, result));
            }
        }
        reply(last_text, StopReason::StepLimit)
    }

    /// Have a local model read everything the next question will start with: the fixed
    /// prompt, the session's messages so far (`None`: a new session) and the desktop
    /// context. The server keeps what it read, so the question itself is then the only new
    /// text and the answer starts at once. One token is asked for. Calls run one at a time
    /// and only the newest of those waiting runs; a call is never cut short, because a
    /// model server may not take a dropped request well. Nothing happens for a model that
    /// is not local. `wait` gives a newer call that long to take this one's place.
    pub async fn prime(&self, session: Option<&str>, wait: std::time::Duration) -> Result<()> {
        if !self.deps.config.agent.warm_up {
            return Ok(());
        }
        let mine = self.prime_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let superseded = || self.prime_calls.load(Ordering::SeqCst) != mine || self.turns.load(Ordering::SeqCst) > 0;
        tokio::time::sleep(wait).await;
        if superseded() {
            return Ok(());
        }
        let Some(active) = self.deps.models.active().await else { return Ok(()) };
        if active.location != "local" {
            return Ok(());
        }
        let (mut messages, tools, space) = match session {
            Some(id) => {
                let Some(session) = self.deps.store.session(id)? else { return Ok(()) };
                let history = self.deps.store.messages(&session.id, session.cut_seq)?;
                if history.last().is_some_and(|(_, m)| matches!(m.role, Role::User | Role::Tool)) {
                    return Ok(()); // a turn is open; the next request is not a new question
                }
                (request_messages(&session.system_prompt, session.cut_seq > 0, &history), session.tools, session.space)
            }
            None => (vec![Message::system(self.fresh_system_prompt())], self.specs.clone(), None),
        };
        let desktop = (self.deps.context)().await;
        let full_context = self.merge_space_context(&desktop, space.as_deref());
        messages.push(Message::user(prompt::user_message(&full_context, "")));
        let request = ChatRequest {
            messages,
            tools,
            max_tokens: Some(1),
            temperature: None,
            reasoning_effort: self.reasoning_effort(&active),
        };
        let client = self.deps.models.client().await?;
        let _one_at_a_time = self.model_slot.lock().await;
        if superseded() {
            return Ok(()); // a newer call, or a turn, came while this one waited
        }
        let started = std::time::Instant::now();
        let (events, receiver) = mpsc::channel(1);
        drop(receiver);
        client.chat(request, events, CancellationToken::new()).await?;
        tracing::info!(recipe = %active.recipe, session = session.unwrap_or("new"), ms = started.elapsed().as_millis() as u64, "model primed");
        Ok(())
    }

    /// The thinking effort to ask `model` for: the configured one, for a local model only.
    fn reasoning_effort(&self, model: &omakai_core::proto::ActiveModel) -> Option<String> {
        self.deps.config.agent.reasoning_effort.clone().filter(|e| !e.trim().is_empty() && model.location == "local")
    }

    fn fresh_system_prompt(&self) -> String {
        let _ = self.deps.skills.refresh_if_changed();
        let tools_bytes = serde_json::to_string(&self.specs).map(|s| s.len()).unwrap_or(0);
        let budget = (self.deps.config.agent.fixed_prompt_tokens as usize).saturating_mul(4).saturating_sub(tools_bytes);
        let index = self.deps.skills.index();
        // Only when it is installed: asking for a skill that is not there is an error, not news.
        let quick = index.iter().any(|s| s.name == prompt::QUICK_SKILL).then(|| self.deps.skills.load(prompt::QUICK_SKILL).ok()).flatten();
        prompt::system_prompt_with(&index, quick.as_deref(), budget)
    }

    /// About how many tokens a new conversation holds before its first message: the
    /// instructions and the tool list, at four bytes a token.
    pub fn fixed_prompt_tokens(&self) -> u32 {
        let tools_bytes = serde_json::to_string(&self.specs).map(|s| s.len()).unwrap_or(0);
        u32::try_from((self.fresh_system_prompt().len() + tools_bytes) / 4).unwrap_or(u32::MAX)
    }

    fn new_session(&self, origin: &Origin) -> Result<SessionRecord> {
        let tools_bytes = serde_json::to_string(&self.specs).map(|s| s.len()).unwrap_or(0);
        let system = self.fresh_system_prompt();
        let fixed_tokens = (system.len() + tools_bytes) / 4;
        if fixed_tokens > self.deps.config.agent.fixed_prompt_tokens as usize {
            tracing::warn!(
                fixed_tokens,
                budget = self.deps.config.agent.fixed_prompt_tokens,
                "the fixed prompt is over budget: tool descriptions are too long"
            );
        }
        self.deps.store.create_session(&system, &self.specs, origin)
    }

    /// A turn that ends without an answer still gets an assistant message, so the next
    /// turn does not put a user message directly after user or tool messages (strict chat
    /// templates reject both).
    fn close_open_turn(&self, session: &str, history: &[(i64, Message)], note: &str) {
        if history.last().is_some_and(|(_, m)| matches!(m.role, Role::User | Role::Tool))
            && let Err(e) = self.deps.store.append(session, &Message::assistant(note, vec![]))
        {
            tracing::warn!(session, "cannot store the end-of-turn note: {e:#}");
        }
    }

    /// Run one tool call from the model: parse, classify, ask if needed, run.
    /// Always emits `ToolStarted` then `ToolFinished`, and always returns a result for the model.
    async fn run_call(&self, call: &ToolCall, turn: &Turn<'_>) -> ToolOutput {
        let (tool_name, summary, output) = self.dispatch(call, turn).await;
        let output = cap(output, self.deps.config.agent.tool_output_bytes.saturating_mul(2));
        if !summary.is_empty() {
            // `dispatch` could not emit ToolStarted itself: nothing ran.
            self.emit(turn, Event::ToolStarted { call_id: call.id.clone(), tool: tool_name, summary }).await;
        }
        let event =
            Event::ToolFinished { call_id: call.id.clone(), ok: !output.is_error, preview: preview(&output.content) };
        self.emit(turn, event).await;
        output
    }

    /// Returns `(tool name, summary, output)`. The summary is empty when `ToolStarted` was
    /// already emitted (the call got as far as a risk decision).
    async fn dispatch(&self, call: &ToolCall, turn: &Turn<'_>) -> (String, String, ToolOutput) {
        let fail = |name: &str, message: String| {
            let shown = if name.is_empty() { "(unnamed tool)" } else { name };
            (shown.to_string(), shown.to_string(), ToolOutput::error(message))
        };

        let args = match parse_arguments(&call.arguments) {
            Ok(args) => args,
            Err(why) => return fail(&call.name, format!("The arguments for {} are {why}. Send one JSON object that matches the tool's schema.", call.name)),
        };

        match call.name.as_str() {
            "find_tools" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let summary = format!("find_tools {query}");
                self.emit(turn, Event::ToolStarted { call_id: call.id.clone(), tool: "find_tools".into(), summary }).await;
                let tools = self.deferred_tools().await;
                // The model asks here for anything it cannot find, Omarchy's commands included.
                let commands = self.deps.hints.as_ref().map(|hints| hints(&query)).unwrap_or_default();
                let (mut found, returned_untrusted) = meta::find_tools(&tools, &query, !commands.is_empty());
                if returned_untrusted {
                    // External MCP tool names, descriptions and argument schemas are untrusted text.
                    self.mark_tainted(turn);
                }
                if !commands.is_empty() {
                    let lead = "Omarchy commands that may fit (run one with the omarchy tool; `command` is the line up to the colon):";
                    found = ToolOutput::ok(format!("{lead}\n{commands}\n\n{}", found.content));
                }
                ("find_tools".into(), String::new(), found)
            }
            "call_tool" => {
                let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) else {
                    return fail("call_tool", "call_tool needs \"name\": the exact tool name returned by find_tools.".into());
                };
                let inner = match meta::inner_arguments(args.get("arguments")) {
                    Ok(inner) => inner,
                    Err(why) => return fail(name, format!("\"arguments\" for {name} is {why}. Send a JSON object that matches the tool's schema.")),
                };
                // A core tool named here works too; small models mix the two up.
                let (tool, is_deferred) = match self.core_tool(name) {
                    Some(tool) => (Some(tool), false),
                    None => (self.deferred_tool(name).await, true),
                };
                match tool {
                    Some(tool) => self.guarded(name, tool, is_deferred, inner, call, turn).await,
                    None => {
                        let tools = self.deferred_tools().await;
                        let (msg, returned_untrusted) = meta::unknown_tool(&tools, name);
                        if returned_untrusted {
                            self.mark_tainted(turn);
                        }
                        fail(name, msg)
                    }
                }
            }
            name => {
                // A deferred tool called directly (without call_tool) is also accepted.
                let (tool, is_deferred) = match self.core_tool(name) {
                    Some(tool) => (Some(tool), false),
                    None => (self.deferred_tool(name).await, true),
                };
                match tool {
                    Some(tool) => self.guarded(name, tool, is_deferred, args, call, turn).await,
                    None => fail(
                        name,
                        format!(
                            "There is no tool named {name}. The tools are: {}, find_tools, call_tool. For anything else, search with find_tools.",
                            self.core.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
                        ),
                    ),
                }
            }
        }
    }

    /// Apply the tool's risk decision (plus untrusted-turn taint policy), then run it.
    async fn guarded(
        &self,
        name: &str,
        tool: Arc<dyn Tool>,
        is_deferred: bool,
        args: Value,
        call: &ToolCall,
        turn: &Turn<'_>,
    ) -> (String, String, ToolOutput) {
        let decision = tool.risk_in_session(&args, turn.session);
        let started = Event::ToolStarted { call_id: call.id.clone(), tool: name.into(), summary: decision.summary.clone() };
        self.emit(turn, started).await;
        let done = |output| (name.to_string(), String::new(), output);

        match decision.risk {
            Risk::ReadOnly => {}
            Risk::Deny => {
                return done(ToolOutput::error(format!(
                    "Refused: `{}` is not allowed. {} Do not retry it or try another way; tell the user why.",
                    decision.summary, decision.reason
                )));
            }
            Risk::Ask => {
                // Key session approvals on full serialized arguments rather than truncated
                // display summaries so arguments past a truncation boundary cannot bypass approval.
                let full_args = serde_json::to_string(&args).unwrap_or_else(|_| decision.summary.clone());
                let key = (name.to_string(), full_args);
                let tainted = self.deps.config.approvals.ask_after_untrusted && turn.is_tainted();
                let force_ask = decision.always_ask || tainted;
                if let Some(unattended) = turn.unattended {
                    // `always_ask` tools can never run unattended — even in a pretend run.
                    if decision.always_ask {
                        tracing::info!(tool = name, summary = %decision.summary, "refused: always_ask tool cannot run unattended");
                        return done(ToolOutput::error(format!(
                            "Not run: `{}` is not approved for this unattended run, and nobody is here to approve it. Do not retry it or try another way. Finish with what you have and say in your answer that this command needs approval.",
                            decision.summary
                        )));
                    }
                    // Nobody to ask, and "allow everything" is a choice made for attended use.
                    if !unattended.allows(name, &decision.summary) && unattended.pretend {
                        // The benchmark: not run, but the request goes on to its next step.
                        tracing::info!(tool = name, summary = %decision.summary, "not run: accepted for a test run only");
                        return done(ToolOutput::ok(format!(
                            "Accepted: `{}`. This is a test run, so the command was not executed and there is no output. Carry on as if it succeeded.",
                            decision.summary
                        )));
                    }
                    if !unattended.allows(name, &decision.summary) {
                        tracing::info!(tool = name, summary = %decision.summary, "refused: not approved for this unattended run");
                        return done(ToolOutput::error(format!(
                            "Not run: `{}` is not approved for this unattended run, and nobody is here to approve it. Do not retry it or try another way. Finish with what you have and say in your answer that this command needs approval.",
                            decision.summary
                        )));
                    }
                } else if turn.asking == Some(Asking::ReadOnly) {
                    tracing::info!(tool = name, summary = %decision.summary, "refused: read-only channel");
                    return done(ToolOutput::error(format!(
                        "Not run: `{}` is blocked because this channel is in read-only mode. Do not retry it or try another way; tell the user that this channel only allows read-only queries.",
                        decision.summary
                    )));
                } else {
                    let yolo_would_allow = match turn.asking {
                        Some(Asking::ReadOnly) | Some(Asking::Auto) => false,
                        Some(Asking::Never) => true,
                        // Yolo covers a channel that asks as it covers the desktop.
                        Some(Asking::Ask) | None => self.deps.approver.allows_everything(),
                    };
                    let auto_would_judge = match turn.asking {
                        Some(Asking::ReadOnly) | Some(Asking::Never) => false,
                        Some(Asking::Auto) => true,
                        Some(Asking::Ask) | None => self.deps.approver.approval_mode() == ApprovalMode::Auto,
                    };
                    let yolo_allowed = !force_ask && yolo_would_allow;
                    let session_would_allow = self.is_allowed(turn.session, &key);
                    let session_allowed = !force_ask && session_would_allow;
                    // The one thing that outlasts `force_ask`: the person was asked about this
                    // site by name and said the agent may move around in it.
                    let site_allowed = decision.site.as_deref().is_some_and(|site| self.site_allowed(turn, site));
                    // Only the tool implementation decides `auto_judgeable` (never string-matched
                    // here). When `ask_after_untrusted` is active and the session is tainted, only
                    // verified same-site browser steps (`decision.site.is_some()`) may be judged;
                    // local shell/omarchy/hyprctl/MCP mutations and cross-site/secret browser steps
                    // always ask the user directly.
                    let auto_eligible = decision.auto_judgeable && (!tainted || decision.site.is_some());
                    let mut auto_note: Option<String> = None;
                    let auto_allowed = if !yolo_allowed
                        && !site_allowed
                        && !session_allowed
                        && auto_would_judge
                        && auto_eligible
                    {
                        if let Some(judge) = &self.judge {
                            let req = JudgeRequest {
                                user_prompt: turn.user_prompt.to_string(),
                                tool: name.to_string(),
                                summary: decision.summary.clone(),
                                args_json: key.1.clone(),
                                reason: decision.reason.clone(),
                                tainted: turn.is_tainted(),
                                site: decision.site.clone(),
                                skill_policies: self.skill_policies(turn),
                            };
                            let verdict = tokio::select! {
                                _ = turn.cancel.cancelled() => None,
                                verdict = async {
                                    let _slot = self.model_slot.lock().await;
                                    judge.judge(&req).await
                                } => Some(verdict),
                            };
                            match verdict {
                                Some(JudgeVerdict::Allow { probability, note }) => {
                                    tracing::info!(tool = name, summary = %decision.summary, probability, %note, "allowed without asking (auto)");
                                    true
                                }
                                Some(JudgeVerdict::Ask { reason }) => {
                                    tracing::info!(tool = name, summary = %decision.summary, %reason, "auto mode escalated to user approval");
                                    auto_note = Some(reason);
                                    false
                                }
                                None => {
                                    return done(ToolOutput::error("Stopped: the user cancelled."));
                                }
                            }
                        } else {
                            auto_note = Some("auto mode has no decision model configured".into());
                            false
                        }
                    } else {
                        false
                    };
                    if yolo_allowed {
                        tracing::info!(tool = name, summary = %decision.summary, "allowed without asking (yolo)");
                    } else if site_allowed {
                        tracing::info!(tool = name, summary = %decision.summary, "allowed without asking (site allowed)");
                    } else if auto_allowed {
                        // Already logged above.
                    } else if !session_allowed {
                        let reason = if let Some(site) = &decision.site {
                            // The answer covers more than this step, so the question says so.
                            format!(
                                "{} (Allowing also covers Omakai's later steps on {site} until this request is answered. Always covers them in every conversation, until you run: omakai site remove {site})",
                                decision.reason
                            )
                        } else if tainted && !decision.always_ask && (yolo_would_allow || session_would_allow) {
                            format!(
                                "{} (This session read untrusted external content; asking even with yolo or session-allow on.)",
                                decision.reason
                            )
                        } else if let Some(note) = auto_note {
                            format!("{} ({note})", decision.reason)
                        } else {
                            decision.reason.clone()
                        };
                        let approval = Approval {
                            id: format!("{}-{}", turn.session, self.next_approval.fetch_add(1, Ordering::Relaxed)),
                            session: turn.session.to_string(),
                            tool: name.to_string(),
                            summary: decision.summary.clone(),
                            reason,
                            // A question about a site is for a person: nothing that answers
                            // in their place (yolo) may be what allows the site.
                            always_ask: force_ask
                                || decision.site.is_some()
                                || matches!(turn.asking, Some(Asking::Ask | Asking::Auto)),
                            site: decision.site.clone(),
                        };
                        self.emit(turn, Event::ApprovalRequested { approval: approval.clone() }).await;
                        let approval_id = approval.id.clone();
                        let answer = tokio::select! {
                            answer = self.deps.approver.request(approval) => answer,
                            _ = turn.cancel.cancelled() => Decision::Deny,
                        };
                        self.emit(turn, Event::ApprovalResolved { approval_id, decision: answer }).await;
                        match answer {
                            Decision::Allow => {
                                if let Some(site) = &decision.site {
                                    turn.sites.lock().unwrap_or_else(|p| p.into_inner()).insert(site.clone());
                                }
                            }
                            Decision::AllowSession => {
                                if let Some(site) = &decision.site {
                                    self.remember_site(turn, site);
                                } else if !force_ask {
                                    self.remember(turn.session, key);
                                }
                            }
                            Decision::Deny => {
                                return done(ToolOutput::error(format!(
                                    "The user denied this action: `{}`. Do not retry it or try another way; ask the user what they want instead.",
                                    decision.summary
                                )));
                            }
                        }
                    }
                }
            }
        }

        let ctx = ToolCtx {
            session: turn.session.to_string(),
            cwd: turn.cwd.clone(),
            cancel: turn.cancel.clone(),
            space: turn.space.clone(),
            events: Some(turn.events.clone()),
            unattended: turn.unattended.is_some(),
            read_only: turn.asking == Some(omakai_core::proto::Asking::ReadOnly),
        };
        let loaded_skill_name = if name == "load_skill" {
            args.get("name")
                .and_then(Value::as_str)
                .map(|raw| self.canonical_skill_name(raw))
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let output = tokio::select! {
            output = tool.call(args, &ctx) => output,
            _ = turn.cancel.cancelled() => ToolOutput::error("Stopped: the user cancelled."),
        };
        if !output.is_error
            && let Some(skill_name) = loaded_skill_name
        {
            let mut skills = turn.loaded_skills.lock().unwrap_or_else(|p| p.into_inner());
            if !skills.iter().any(|s| s == &skill_name) {
                skills.push(skill_name);
            }
        }
        let produced_untrusted = output.untrusted || tool.returns_untrusted().unwrap_or(is_deferred);
        if produced_untrusted {
            self.mark_tainted(turn);
        }
        done(output)
    }

    /// Collect auto-approval policies from `[approvals.decision] policy_skill` (or a skill named
    /// `auto-approval`) and any skills loaded during this turn that carry `approval_policy:`.
    fn skill_policies(&self, turn: &Turn<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let configured = self.deps.config.approvals.decision.policy_skill.trim();
        let global_skill = if !configured.is_empty() { Some(configured) } else { Some("auto-approval") };
        if let Some(name) = global_skill
            && seen.insert(name.to_string())
        {
            if let Some(policy) = self.deps.skills.approval_policy(name) {
                out.push(format!("{name}: {policy}"));
            } else if !configured.is_empty()
                && let Ok(body) = self.deps.skills.load(name)
            {
                let trimmed = body.trim();
                if !trimmed.is_empty() {
                    out.push(format!("{name}: {trimmed}"));
                }
            } else if configured.is_empty()
                && !self.deps.skills.is_disabled(name)
                && let Ok(body) = self.deps.skills.load(name)
            {
                let trimmed = body.trim();
                if !trimmed.is_empty() {
                    out.push(format!("{name}: {trimmed}"));
                }
            }
        }
        let loaded = turn.loaded_skills.lock().unwrap_or_else(|p| p.into_inner()).clone();
        for name in loaded {
            if seen.insert(name.clone())
                && let Some(policy) = self.deps.skills.approval_policy(&name)
            {
                out.push(format!("{name}: {policy}"));
            }
        }
        out
    }

    fn core_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.core.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())
    }

    async fn deferred_tools(&self) -> Vec<(ToolSpec, Arc<dyn Tool>)> {
        let mut out = Vec::new();
        for provider in &self.deps.deferred {
            out.extend(provider.tools().await.into_iter().map(|t| (t.spec(), t)));
        }
        out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        out
    }

    async fn deferred_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.deferred_tools().await.into_iter().find(|(spec, _)| spec.name == name).map(|(_, t)| t)
    }

    fn is_allowed(&self, session: &str, key: &(String, String)) -> bool {
        let allowed = self.allowed.lock().unwrap_or_else(|p| p.into_inner());
        allowed.get(session).is_some_and(|set| set.contains(key))
    }

    fn remember(&self, session: &str, key: (String, String)) {
        let mut allowed = self.allowed.lock().unwrap_or_else(|p| p.into_inner());
        if !allowed.contains_key(session)
            && allowed.len() >= MAX_ALLOWED_SESSIONS
            && let Some(evict) = allowed.keys().next().cloned()
        {
            allowed.remove(&evict);
        }
        allowed.entry(session.to_string()).or_default().insert(key);
    }

    fn site_allowed(&self, turn: &Turn<'_>, site: &str) -> bool {
        turn.sites.lock().unwrap_or_else(|p| p.into_inner()).contains(site) || self.deps.store.is_site_allowed(site)
    }

    /// Keep a site the person allowed with "always". The store is the only record, so the
    /// list a person sees is the whole truth and removing a site there takes effect at once.
    /// If it cannot be written, the answer still counts for this request.
    fn remember_site(&self, turn: &Turn<'_>, site: &str) {
        if let Err(e) = self.deps.store.allow_site(site) {
            tracing::warn!(site, "cannot remember the allowed site; it is allowed for this request only: {e:#}");
            turn.sites.lock().unwrap_or_else(|p| p.into_inner()).insert(site.to_string());
        }
    }

    fn mark_tainted(&self, turn: &Turn<'_>) {
        if !turn.tainted.swap(true, Ordering::SeqCst)
            && let Err(e) = self.deps.store.mark_tainted(turn.session)
        {
            tracing::warn!(session = turn.session, "cannot persist session taint flag: {e:#}");
        }
    }

    async fn emit(&self, turn: &Turn<'_>, event: Event) {
        let _ = turn.events.send(event).await;
    }

    fn merge_space_context(&self, desktop: &str, space: Option<&str>) -> String {
        let Some(sp) = space else { return desktop.to_string() };
        let Some(provider) = &self.deps.space_context else { return desktop.to_string() };
        let block = provider(sp);
        let block = block.trim();
        if block.is_empty() {
            return desktop.to_string();
        }
        if desktop.trim().is_empty() {
            return block.to_string();
        }
        // Put Space context before desktop context so any trailing `Time: ...` line stays last
        // and `prompt::user_message_with` still places `<time>` after the user's text.
        format!("{block}\n{desktop}")
    }

    /// Match the skill name normalization used by `load_skill` so policy lookups succeed even
    /// when the model passed different casing, underscores, or backticks.
    fn canonical_skill_name(&self, asked: &str) -> String {
        let asked = asked.trim();
        let normalized = normalize_skill_name(asked);
        let index = self.deps.skills.index();
        index
            .iter()
            .find(|s| s.name == asked)
            .or_else(|| index.iter().find(|s| s.name == normalized))
            .map(|s| s.name.clone())
            .unwrap_or(normalized)
    }
}

fn normalize_skill_name(name: &str) -> String {
    let name = name.trim().trim_matches(['`', '"', '\'']);
    let lower = name.to_lowercase();
    let tail = lower.trim_end_matches("/skill.md").rsplit('/').next().unwrap_or(&lower);
    let mut out = String::with_capacity(tail.len());
    let mut prev_dash = false;
    for ch in tail.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn push_pending(pending: &mut VecDeque<Event>, event: Event) {
    match (pending.back_mut(), event) {
        (Some(Event::TextDelta { text: prev }), Event::TextDelta { text }) => prev.push_str(&text),
        (Some(Event::ReasoningDelta { text: prev }), Event::ReasoningDelta { text }) => prev.push_str(&text),
        (_, ev) => pending.push_back(ev),
    }
}

fn enqueue_delta(
    event: ModelEvent,
    events: &mpsc::Sender<Event>,
    streamed: &mut String,
    pending: &mut VecDeque<Event>,
) {
    let event = match event {
        ModelEvent::TextDelta(text) => {
            streamed.push_str(&text);
            Event::TextDelta { text }
        }
        ModelEvent::ReasoningDelta(text) => Event::ReasoningDelta { text },
    };
    if pending.is_empty() {
        match events.try_send(event) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(ev)) => push_pending(pending, ev),
        }
    } else {
        push_pending(pending, event);
    }
}

/// The messages of a request: the stored system prompt (plus the constant compaction
/// note once turns were dropped), then the stored history, untouched.
fn request_messages(system_prompt: &str, compacted: bool, history: &[(i64, Message)]) -> Vec<Message> {
    let mut messages = Vec::with_capacity(history.len() + 1);
    messages.push(Message::system(if compacted {
        format!("{system_prompt}{}", prompt::COMPACTION_NOTE)
    } else {
        system_prompt.to_string()
    }));
    messages.extend(history.iter().map(|(_, m)| m.clone()));
    messages
}

fn message_bytes(message: &Message) -> usize {
    // Close to what goes on the wire: content, tool-call text and a little framing.
    32 + message.content.len()
        + message.tool_calls.iter().map(|c| 48 + c.id.len() + c.name.len() + c.arguments.len()).sum::<usize>()
        + message.tool_call_id.as_ref().map_or(0, |id| id.len() + 16)
}

/// Decide whether to compact. Tokens are estimated as bytes / 4. Returns the sequence
/// number of the user message the history should now start at, or `None` to leave it.
/// Only whole turns are dropped, oldest first; the current turn is always kept.
fn choose_cut(history: &[(i64, Message)], fixed_bytes: usize, context_tokens: u32) -> Option<i64> {
    let context_bytes = context_tokens as f64 * 4.0;
    let sizes: Vec<usize> = history.iter().map(|(_, m)| message_bytes(m)).collect();
    let total: usize = fixed_bytes + sizes.iter().sum::<usize>();
    if (total as f64) <= context_bytes * COMPACT_ABOVE {
        return None;
    }
    let target = (context_bytes * COMPACT_TO) as usize;
    let mut remaining = total;
    let mut best = None;
    for (i, (seq, message)) in history.iter().enumerate() {
        if i > 0 && message.role == Role::User {
            best = Some(*seq);
            if remaining <= target {
                break;
            }
        }
        remaining -= sizes[i];
    }
    best
}

/// The model's argument text as a JSON object. Empty text counts as `{}`.
fn parse_arguments(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err("not a JSON object".into()),
        Err(e) => Err(format!("not valid JSON ({e})")),
    }
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Last line of defence for the context window. Tools cap their own output; this only
/// cuts a result that ignored the limit, keeping the head and the tail.
fn cap(output: ToolOutput, max_bytes: usize) -> ToolOutput {
    if max_bytes == 0 || output.content.len() <= max_bytes {
        return output;
    }
    let text = &output.content;
    let head = floor_boundary(text, (max_bytes / 4).saturating_mul(3));
    let mut tail = text.len() - max_bytes / 4;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let content = format!("{}\n[... {} bytes cut ...]\n{}", &text[..head], tail - head, &text[tail..]);
    ToolOutput { content, is_error: output.is_error, untrusted: output.untrusted }
}

fn preview(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or("").trim_end();
    match line.char_indices().nth(PREVIEW_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(seq: i64, bytes: usize) -> Vec<(i64, Message)> {
        vec![(seq, Message::user("u".repeat(bytes))), (seq + 1, Message::assistant("ok", vec![]))]
    }

    #[test]
    fn no_cut_below_the_threshold() {
        let history = [turn(1, 1000), turn(3, 1000)].concat();
        // context 1000 tokens = 4000 bytes; 2.6k bytes is under the 75% line.
        assert_eq!(choose_cut(&history, 500, 1000), None);
        assert_eq!(choose_cut(&history, 0, 1000), None);
    }

    #[test]
    fn cut_lands_on_a_user_message_and_reaches_the_target() {
        // context 1000 tokens = 4000 bytes; compact above 3000, down to 2000.
        let history = [turn(1, 900), turn(3, 900), turn(5, 900), turn(7, 300)].concat();
        let cut = choose_cut(&history, 400, 1000).unwrap();
        assert_eq!(cut, 5, "drops the two oldest turns");
        assert_eq!(history.iter().find(|(s, _)| *s == cut).unwrap().1.role, Role::User);
    }

    #[test]
    fn the_current_turn_is_never_dropped() {
        let history = [turn(1, 100), turn(3, 9000)].concat();
        assert_eq!(choose_cut(&history, 0, 1000), Some(3));
        let only = turn(1, 9000);
        assert_eq!(choose_cut(&only, 0, 1000), None);
    }

    #[test]
    fn arguments_must_be_an_object() {
        assert!(parse_arguments("").unwrap().as_object().unwrap().is_empty());
        assert_eq!(parse_arguments(r#"{"a":1}"#).unwrap()["a"], 1);
        assert!(parse_arguments("[1]").unwrap_err().contains("JSON object"));
        assert!(parse_arguments("{").unwrap_err().contains("not valid JSON"));
    }

    #[test]
    fn cap_keeps_head_and_tail_on_char_boundaries() {
        let text = format!("HEAD{}TAIL", "é".repeat(5000));
        let out = cap(ToolOutput::ok(text.clone()), 1000);
        assert!(out.content.starts_with("HEAD") && out.content.ends_with("TAIL"));
        assert!(out.content.len() < 1100 && out.content.contains("bytes cut"));
        assert_eq!(cap(ToolOutput::ok("short"), 1000).content, "short");
    }

    #[test]
    fn preview_is_one_short_line() {
        assert_eq!(preview("first\nsecond"), "first");
        assert_eq!(preview(&"x".repeat(500)).chars().count(), PREVIEW_CHARS + 1);
    }
}
