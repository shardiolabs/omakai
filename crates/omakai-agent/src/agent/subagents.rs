//! `agent__run`: hand self-contained tasks to sub-agents and give the parent turn only
//! their short results.
//!
//! What it saves is the parent's context: a sub-agent may read a long log or many files,
//! and the parent's history grows by a few lines per task. What it costs is model time:
//! the local server takes one request at a time, so sub-agents only overlap while one of
//! them waits on a tool (a build, a download, a slow command), and each switch between
//! conversations makes the server read the other one's messages again.
//!
//! A sub-agent is an ordinary turn of this agent in a session of its own, run under the
//! rules of the parent's turn: the same asking mode, allow-list, read-only mark, working
//! directory, Space and taint. Every call it makes goes through `guarded` like any other.

use super::{Agent, Turn};
use crate::store::Origin;
use async_trait::async_trait;
use futures::future::BoxFuture;
use omakai_core::proto::{Event, PromptParams, Reply, StopReason};
use omakai_core::{CancellationToken, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// The tool's name, reserved: no MCP server's tool may take it.
pub(crate) const RUN_TOOL: &str = "agent__run";
/// The most of one sub-agent's answer the parent is given. The saving is the point: the
/// parent reads results, not everything the sub-agents read.
pub(crate) const RESULT_BYTES: usize = 1500;
/// Tasks in one call. More would mostly wait for a slot, and the results must still fit.
const MAX_TASKS: usize = 6;
/// The longest task and shared context taken: each goes into every sub-agent's first
/// message, and a small model's window is 32k tokens.
const TASK_BYTES: usize = 4000;
const CONTEXT_BYTES: usize = 2000;
/// How much of a task names its sub-agent in a question and on the tool line.
const LABEL_CHARS: usize = 48;

/// The first line of every sub-agent's first message. The same bytes every time, so the
/// server can reuse what it read of one sub-agent's prompt for the next. The line limit
/// keeps an answer well inside [`RESULT_BYTES`].
pub(crate) const BRIEF: &str = "You are a sub-agent: another assistant gave you the task below and will see nothing of your work but your final answer. Do the task with your tools, then answer with a short result for that assistant: at most 12 lines, facts and paths only, no greeting, no questions, no offers.";

/// What one sub-agent's turn carries beyond an ordinary turn.
pub(crate) struct SubTurn {
    /// From 1, in the order the tasks were given.
    pub(crate) number: u32,
    /// `Sub-agent 2 (find which logs mention…)`: how a question names it.
    pub(crate) label: String,
    pub(crate) parent_session: String,
    /// What the person asked the parent turn: the decision model is shown this, never a
    /// task the model wrote.
    pub(crate) parent_prompt: String,
    /// Shared by the sub-agents of one call, so they ask one question at a time.
    pub(crate) ask_gate: Arc<tokio::sync::Mutex<()>>,
    pub(crate) max_steps: u32,
}

/// Describes `agent__run` to `find_tools`. The loop runs it (`Agent::run_subagents`): it
/// needs the parent turn, which a tool is not given.
pub(crate) struct RunTool;

#[async_trait]
impl Tool for RunTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: RUN_TOOL.into(),
            // Under `find_tools`' 300 characters, so it is shown whole.
            description: "Run sub-agents: each does one task alone with the same tools and returns a short result. Use it for jobs that would read a lot you need not keep (many files, long logs, big output) or for several independent lookups. Each task must stand alone: give paths, names and what to return.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "One complete instruction per sub-agent. A sub-agent sees nothing else of this conversation."
                    },
                    "context": {"type": "string", "description": "Optional facts every sub-agent needs: paths, names."},
                    "max_steps": {"type": "integer", "description": "Optional: fewer steps per sub-agent than the default."}
                },
                "required": ["tasks"]
            }),
        }
    }

    /// It runs nothing by itself: each call a sub-agent makes is classified and asked
    /// about as that call, under the parent turn's rules, like a call made through `call_tool`.
    fn risk(&self, args: &Value) -> RiskDecision {
        RiskDecision::read_only(match parse(args) {
            Ok(run) => summary(&run.tasks),
            Err(_) => RUN_TOOL.to_string(),
        })
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        ToolOutput::error("agent__run runs only inside a turn. Call it through call_tool.")
    }

    /// Its output is the sub-agents' answers: whether they read untrusted text is said by
    /// `ToolOutput::untrusted`, task by task.
    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    /// Stopped, it still hands over what each sub-agent had, which the model must see.
    fn reports_after_stop(&self) -> bool {
        true
    }
}

#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) tasks: Vec<String>,
    context: String,
    max_steps: Option<u32>,
}

pub(crate) fn parse(args: &Value) -> Result<Run, String> {
    // A small model sometimes sends one task as a string.
    let tasks: Vec<String> = match args.get("tasks") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect(),
        Some(Value::String(one)) if !one.trim().is_empty() => vec![one.trim().to_string()],
        _ => Vec::new(),
    };
    if tasks.is_empty() {
        return Err("agent__run needs \"tasks\": a list of one or more complete instructions, for example {\"tasks\": [\"Find which files in ~/logs mention timeout and list their paths.\"]}".into());
    }
    if tasks.len() > MAX_TASKS {
        return Err(format!("agent__run takes at most {MAX_TASKS} tasks in one call; you sent {}. Merge some, or call it again for the rest.", tasks.len()));
    }
    if let Some(long) = tasks.iter().position(|t| t.len() > TASK_BYTES) {
        return Err(format!("Task {} is longer than {TASK_BYTES} bytes. Say what to do in a few sentences; put shared facts in \"context\".", long + 1));
    }
    let context = args.get("context").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if context.len() > CONTEXT_BYTES {
        return Err(format!("\"context\" is longer than {CONTEXT_BYTES} bytes. Keep it to the facts every task needs: paths and names."));
    }
    let max_steps = args.get("max_steps").and_then(Value::as_u64).map(|n| u32::try_from(n).unwrap_or(u32::MAX));
    Ok(Run { tasks, context, max_steps })
}

/// The tool line: how many tasks, and the start of each.
fn summary(tasks: &[String]) -> String {
    let named: Vec<String> = tasks.iter().map(|t| short(t, LABEL_CHARS)).collect();
    let count = if tasks.len() == 1 { "1 task".to_string() } else { format!("{} tasks", tasks.len()) };
    format!("{RUN_TOOL} {count}: {}", named.join(" | "))
}

fn short(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text,
    }
}

/// The first message of a sub-agent: the fixed brief, the shared facts, the task.
pub(crate) fn first_message(task: &str, context: &str) -> String {
    if context.is_empty() { format!("{BRIEF}\n\nTask: {task}") } else { format!("{BRIEF}\n\nFacts: {context}\n\nTask: {task}") }
}

#[derive(Debug, Clone, PartialEq)]
enum Status {
    Finished,
    Failed(String),
    StepLimit,
    Stopped,
    TimedOut,
}

impl Status {
    fn words(&self) -> String {
        match self {
            Self::Finished => "finished".into(),
            Self::Failed(why) => format!("failed ({why})"),
            Self::StepLimit => "hit its step limit before it finished".into(),
            Self::Stopped => "stopped by the user".into(),
            Self::TimedOut => "ran out of time".into(),
        }
    }
}

struct Outcome {
    status: Status,
    text: String,
    /// The sub-agent's session read untrusted content.
    tainted: bool,
}

impl Outcome {
    fn without_answer(status: Status) -> Self {
        Self { status, text: String::new(), tainted: false }
    }
}

/// One result as the parent reads it, cut to [`RESULT_BYTES`].
fn capped(text: &str) -> String {
    let text = text.trim();
    if text.len() <= RESULT_BYTES {
        return text.to_string();
    }
    let mut at = RESULT_BYTES;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    format!("{}\n[... {} more bytes not shown]", &text[..at], text.len() - at)
}

fn report(tasks: &[String], outcomes: &[Outcome]) -> ToolOutput {
    let mut out = String::from("Sub-agent results:");
    for (i, (task, outcome)) in tasks.iter().zip(outcomes).enumerate() {
        let answer = if outcome.text.trim().is_empty() { "(no answer)".to_string() } else { capped(&outcome.text) };
        out.push_str(&format!("\n\n[{}] {}: {}\n{answer}", i + 1, outcome.status.words(), short(task, LABEL_CHARS)));
    }
    let failed = outcomes.iter().all(|o| matches!(o.status, Status::Failed(_)));
    // Untrusted text a sub-agent read may have shaped its answer, so the parent counts as
    // having read it too.
    let untrusted = outcomes.iter().any(|o| o.tainted);
    ToolOutput { content: out, is_error: failed, untrusted, images: Vec::new() }
}

/// A sub-agent's event as the parent's client is shown it, or nothing. Its own text and
/// model figures stay with it: the parent's answer is what the person reads, and the
/// figures are the parent conversation's. Its steps are shown with its number.
fn shown(event: Event, number: u32) -> Option<Event> {
    match event {
        Event::ToolStarted { call_id, tool, summary, .. } => {
            Some(Event::ToolStarted { call_id: format!("a{number}-{call_id}"), tool, summary, agent: Some(number) })
        }
        Event::ToolFinished { call_id, ok, preview, .. } => {
            Some(Event::ToolFinished { call_id: format!("a{number}-{call_id}"), ok, preview, agent: Some(number) })
        }
        // A question, a form for a secret and what a tool reports must reach the person.
        event @ (Event::ApprovalRequested { .. }
        | Event::ApprovalResolved { .. }
        | Event::SecretRequested { .. }
        | Event::SecretResolved { .. }
        | Event::Progress { .. }
        | Event::AuthUrl { .. }
        | Event::ArtifactUpdated { .. }
        | Event::Status { .. }) => Some(event),
        // Its session is never the client's to continue, prime or steer.
        Event::Session { .. }
        | Event::Steered { .. }
        | Event::SteerReturned { .. }
        | Event::TextDelta { .. }
        | Event::ReasoningDelta { .. }
        | Event::Metrics { .. } => None,
    }
}

impl Agent {
    /// Why `agent__run` may not run in this turn, or `None` when it may.
    pub(super) fn subagent_refusal(&self, turn: &Turn<'_>) -> Option<String> {
        if !self.deps.config.subagents.enabled {
            return Some("Sub-agents are turned off on this machine. Do the task yourself, step by step.".into());
        }
        if turn.sub.is_some() {
            return Some("A sub-agent cannot start sub-agents. Do the task yourself with your tools.".into());
        }
        None
    }

    /// Run the tasks of one `agent__run` call and return their results as one tool result.
    /// Boxed, since a sub-agent's turn runs this same loop.
    pub(super) fn run_subagents<'s>(&'s self, args: Value, turn: &'s Turn<'_>) -> BoxFuture<'s, ToolOutput> {
        Box::pin(async move {
            let run = match parse(&args) {
                Ok(run) => run,
                Err(why) => return ToolOutput::error(why),
            };
            let settings = &self.deps.config.subagents;
            let ceiling = settings.max_steps.min(self.deps.config.agent.max_steps).max(1);
            let max_steps = run.max_steps.map_or(ceiling, |n| n.clamp(1, ceiling));
            // A stop of the parent turn reaches every sub-agent through this token; so does
            // the end of the time allowed.
            let all = turn.cancel.child_token();
            let timed_out = AtomicBool::new(false);
            let ask_gate = Arc::new(tokio::sync::Mutex::new(()));
            let jobs = run.tasks.iter().enumerate().map(|(i, task)| {
                let number = u32::try_from(i + 1).unwrap_or(u32::MAX);
                let sub = SubTurn {
                    number,
                    label: format!("Sub-agent {number} ({})", short(task, LABEL_CHARS)),
                    parent_session: turn.session.to_string(),
                    parent_prompt: turn.user_prompt.to_string(),
                    ask_gate: ask_gate.clone(),
                    max_steps,
                };
                self.run_one(sub, task, &run.context, turn, &all, &timed_out)
            });
            let deadline = std::time::Duration::from_secs(settings.timeout_secs.max(1));
            let timer = async {
                tokio::time::sleep(deadline).await;
                timed_out.store(true, Ordering::SeqCst);
                tracing::info!(session = turn.session, "sub-agents ran out of time; stopping them");
                all.cancel();
                // The sub-agents end on the token and hand in what they have.
                std::future::pending::<()>().await
            };
            let outcomes = tokio::select! {
                outcomes = futures::future::join_all(jobs) => outcomes,
                () = timer => Vec::new(),
            };
            report(&run.tasks, &outcomes)
        })
    }

    /// One sub-agent, from waiting for a slot to its answer.
    async fn run_one(
        &self,
        sub: SubTurn,
        task: &str,
        context: &str,
        parent: &Turn<'_>,
        all: &CancellationToken,
        timed_out: &AtomicBool,
    ) -> Outcome {
        let cancel = all.child_token();
        let ended = || if timed_out.load(Ordering::SeqCst) { Status::TimedOut } else { Status::Stopped };
        // Across every turn of the daemon: two parents must not start four.
        let _slot = tokio::select! {
            slot = self.subagent_slots.clone().acquire_owned() => match slot {
                Ok(slot) => slot,
                Err(_) => return Outcome::without_answer(Status::Failed("the daemon is stopping".into())),
            },
            _ = cancel.cancelled() => return Outcome::without_answer(ended()),
        };
        let store = &self.deps.store;
        let origin = Origin::Subagent(parent.session.to_string());
        let session = match self.new_session(&origin) {
            Ok(session) => session,
            Err(e) => return Outcome::without_answer(Status::Failed(format!("no session: {e:#}"))),
        };
        // Every first message starts with the same brief, which would name them all alike.
        let _ = store.set_title(&session.id, &format!("agent {}: {}", sub.number, short(task, LABEL_CHARS)));
        // Its task was written under the influence of what the parent read.
        if parent.is_tainted()
            && let Err(e) = store.mark_tainted(&session.id)
        {
            return Outcome::without_answer(Status::Failed(format!("cannot mark the session: {e:#}")));
        }
        let params = PromptParams {
            session: Some(session.id.clone()),
            text: first_message(task, context),
            images: Vec::new(),
            audio: Vec::new(),
            cwd: Some(parent.cwd.to_string_lossy().into_owned()),
            space: parent.space.clone(),
            audio_path: None,
            unattended: parent.unattended.cloned(),
            asking: parent.asking,
        };
        let number = sub.number;
        let (events, mut seen) = mpsc::channel::<Event>(64);
        let forward = async {
            while let Some(event) = seen.recv().await {
                if let Some(event) = shown(event, number) {
                    let _ = parent.events.send(event).await;
                }
            }
        };
        let mut no_inbox = None;
        let (result, ()) = tokio::join!(self.turn(origin, params, events, cancel.clone(), &mut no_inbox, Some(sub)), forward);
        let tainted = store.session(&session.id).ok().flatten().is_some_and(|s| s.tainted);
        let (status, text) = match result {
            Ok(Reply::Turn { text, stopped: StopReason::Done, .. }) => (Status::Finished, text),
            Ok(Reply::Turn { text, stopped: StopReason::StepLimit, .. }) => (Status::StepLimit, text),
            Ok(Reply::Turn { text, stopped: StopReason::Cancelled, .. }) => (ended(), text),
            Ok(_) => (Status::Failed("no answer".into()), String::new()),
            Err(e) => {
                tracing::warn!(session = %session.id, "a sub-agent failed: {e:#}");
                (Status::Failed(short(&format!("{e:#}"), 160)), String::new())
            }
        };
        tracing::info!(parent = parent.session, session = %session.id, number, status = ?status, "sub-agent ended");
        Outcome { status, text, tainted }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_are_a_list_of_instructions_within_limits() {
        assert_eq!(parse(&json!({"tasks": ["a", " ", "b"]})).unwrap().tasks, ["a", "b"]);
        assert_eq!(parse(&json!({"tasks": "only one"})).unwrap().tasks, ["only one"]);
        assert!(parse(&json!({})).unwrap_err().contains("needs \"tasks\""));
        assert!(parse(&json!({"tasks": vec!["x"; MAX_TASKS + 1]})).unwrap_err().contains("at most"));
        assert!(parse(&json!({"tasks": ["x".repeat(TASK_BYTES + 1)]})).unwrap_err().contains("longer than"));
        assert!(parse(&json!({"tasks": ["x"], "context": "y".repeat(CONTEXT_BYTES + 1)})).unwrap_err().contains("context"));
    }

    #[test]
    fn find_tools_shows_the_whole_description() {
        assert!(RunTool.spec().description.chars().count() <= 300);
    }

    #[test]
    fn a_long_answer_is_cut_and_says_so() {
        let out = capped(&"é".repeat(RESULT_BYTES));
        assert!(out.len() < RESULT_BYTES + 60 && out.contains("more bytes not shown"), "{out}");
        assert_eq!(capped(" short "), "short");
    }

    #[test]
    fn the_first_message_starts_with_the_same_brief_every_time() {
        let a = first_message("find x", "");
        let b = first_message("find y", "paths: ~/logs");
        assert!(a.starts_with(BRIEF) && b.starts_with(BRIEF));
        assert!(b.contains("Facts: paths: ~/logs") && b.ends_with("Task: find y"));
    }

    #[test]
    fn a_sub_agents_text_and_figures_stay_with_it() {
        assert!(shown(Event::TextDelta { text: "x".into() }, 1).is_none());
        assert!(shown(Event::Session { session: "s".into() }, 1).is_none());
        let started = Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "ls".into(), agent: None };
        assert_eq!(
            shown(started, 2),
            Some(Event::ToolStarted { call_id: "a2-c1".into(), tool: "shell".into(), summary: "ls".into(), agent: Some(2) })
        );
    }
}
