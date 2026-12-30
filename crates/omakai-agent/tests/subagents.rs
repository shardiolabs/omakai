//! Sub-agents (`agent__run`): what the parent is given, how they share the one model, and
//! that every rule of the parent's turn holds inside them.

mod support;

use async_trait::async_trait;
use omakai_agent::{Agent, AgentDeps, Origin, Steer, Store};
use omakai_core::proto::{ActiveModel, Asking, Decision, Event, PromptParams, RecipeInfo, Reply, StopReason, Unattended};
use omakai_core::{
    CancellationToken, ChatOutcome, ChatRequest, Config, Message, ModelClient, ModelEvent, ModelManager, RiskDecision,
    SwitchProgress, Tool, ToolCall, ToolCtx, ToolOutput, ToolSpec, Usage,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{FakeApprover, FakeTool, Provider, Skills, wire};
use tokio::sync::{Notify, Semaphore, mpsc};

const BRIEF_START: &str = "You are a sub-agent";

/// One model reply.
enum S {
    Say(String),
    Calls(Vec<(String, String, String)>),
    /// Streams "partial" and waits for the cancel token.
    Hang,
}

fn say(text: impl Into<String>) -> S {
    S::Say(text.into())
}

fn call(id: &str, name: &str, args: Value) -> S {
    S::Calls(vec![(id.into(), name.into(), args.to_string())])
}

fn shell(id: &str, command: &str) -> S {
    call(id, "shell", json!({ "command": command }))
}

fn run(id: &str, tasks: &[&str]) -> S {
    call(id, "call_tool", json!({ "name": "agent__run", "arguments": { "tasks": tasks } }))
}

/// A model that answers each conversation from its own script: a request goes to the first
/// key found in its first user message. Sub-agents run side by side, so one queue for all
/// of them would hand replies out in whatever order they arrive.
#[derive(Default)]
struct Routed {
    scripts: Mutex<Vec<(String, VecDeque<S>)>>,
    requests: Mutex<Vec<(String, ChatRequest)>>,
    timeline: Timeline,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
}

type Timeline = Arc<Mutex<Vec<String>>>;

impl Routed {
    fn script(&self, key: &str, steps: Vec<S>) {
        self.scripts.lock().unwrap().push((key.into(), steps.into()));
    }
    fn requests(&self, key: &str) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().iter().filter(|(k, _)| k == key).map(|(_, r)| r.clone()).collect()
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

struct Leave<'a>(&'a AtomicUsize);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ModelClient for Routed {
    async fn chat(&self, request: ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: CancellationToken) -> anyhow::Result<ChatOutcome> {
        let first = request.messages.get(1).map(|m| m.content.clone()).unwrap_or_default();
        let (key, step) = {
            let mut scripts = self.scripts.lock().unwrap();
            match scripts.iter_mut().find(|(key, _)| first.contains(key.as_str())) {
                Some((key, steps)) => (key.clone(), steps.pop_front()),
                None => (String::new(), None),
            }
        };
        self.requests.lock().unwrap().push((key.clone(), request));
        self.timeline.lock().unwrap().push(format!("model {key}"));
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        let _leave = Leave(&self.in_flight);
        // Long enough for a second request to overlap if anything let it.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let usage = Usage { prompt_tokens: 100, cached_tokens: 90, completion_tokens: 7, ttft_ms: Some(5), total_ms: 9 };
        match step {
            Some(S::Say(text)) => {
                let _ = events.send(ModelEvent::TextDelta(text.clone())).await;
                Ok(ChatOutcome { message: Message::assistant(text, vec![]), usage, finish_reason: "stop".into() })
            }
            Some(S::Calls(calls)) => {
                let calls = calls.into_iter().map(|(id, name, arguments)| ToolCall { id, name, arguments }).collect();
                Ok(ChatOutcome { message: Message::assistant("", calls), usage, finish_reason: "tool_calls".into() })
            }
            Some(S::Hang) => {
                let _ = events.send(ModelEvent::TextDelta("partial".into())).await;
                self.timeline.lock().unwrap().push(format!("partial {key}"));
                cancel.cancelled().await;
                anyhow::bail!("cancelled")
            }
            None => anyhow::bail!("the script for {key:?} ran out of replies"),
        }
    }
}

struct Manager(Arc<Routed>);

#[async_trait]
impl ModelManager for Manager {
    async fn list(&self) -> anyhow::Result<Vec<RecipeInfo>> {
        Ok(vec![])
    }
    async fn active(&self) -> Option<ActiveModel> {
        Some(ActiveModel { recipe: "fake".into(), model: "fake".into(), context_tokens: 32768, location: "local".into() })
    }
    async fn client(&self) -> anyhow::Result<Arc<dyn ModelClient>> {
        Ok(self.0.clone())
    }
    async fn use_recipe(&self, _: &str, _: mpsc::Sender<SwitchProgress>) -> anyhow::Result<ActiveModel> {
        anyhow::bail!("unused")
    }
    async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn add(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The shell: `set ...` asks, anything else only looks. `wait` blocks until `release`,
/// `hold` until `gate` has a permit (counting how many hold at once), `big` prints a lot.
struct Shell {
    timeline: Timeline,
    release: Notify,
    gate: Semaphore,
    holding: AtomicUsize,
    most_holding: AtomicUsize,
    ran: Mutex<Vec<String>>,
}

impl Shell {
    fn new(timeline: Timeline) -> Arc<Self> {
        Arc::new(Self {
            timeline,
            release: Notify::new(),
            gate: Semaphore::new(0),
            holding: AtomicUsize::new(0),
            most_holding: AtomicUsize::new(0),
            ran: Mutex::default(),
        })
    }
    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }
}

#[async_trait]
impl Tool for Shell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a bash command.".into(),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        }
    }
    fn risk(&self, args: &Value) -> RiskDecision {
        let command = args["command"].as_str().unwrap_or("");
        let summary = format!("shell {command}");
        if command.starts_with("set") { RiskDecision::ask(summary, "changes the desktop") } else { RiskDecision::read_only(summary) }
    }
    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let command = args["command"].as_str().unwrap_or("").to_string();
        self.ran.lock().unwrap().push(command.clone());
        self.timeline.lock().unwrap().push(format!("start {command}"));
        match command.as_str() {
            "wait" => self.release.notified().await,
            "hold" => {
                let now = self.holding.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_holding.fetch_max(now, Ordering::SeqCst);
                let _leave = Leave(&self.holding);
                let _ = self.gate.acquire().await.map(|p| p.forget());
            }
            "big" => return ToolOutput::ok("x".repeat(20_000)),
            _ => {}
        }
        self.timeline.lock().unwrap().push(format!("end {command}"));
        ToolOutput::ok(format!("ok {command}"))
    }
}

struct H {
    agent: Agent,
    model: Arc<Routed>,
    approver: Arc<FakeApprover>,
    store: Arc<Store>,
    shell: Arc<Shell>,
    _dir: tempfile::TempDir,
}

fn on(config: impl FnOnce(&mut Config)) -> Config {
    let mut c = Config::default();
    c.subagents.enabled = true;
    config(&mut c);
    c
}

fn harness(config: Config) -> H {
    harness_with(config, vec![])
}

fn harness_with(config: Config, extra: Vec<Arc<FakeTool>>) -> H {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let model = Arc::new(Routed::default());
    let shell = Shell::new(model.timeline.clone());
    let approver = Arc::new(FakeApprover::default());
    let mut deferred = vec![FakeTool::new("github__read_issue", "Read an issue from a GitHub repository", "issue text")];
    deferred.extend(extra);
    let ticks = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(AgentDeps {
        config,
        store: store.clone(),
        models: Arc::new(Manager(model.clone())),
        core_tools: vec![
            FakeTool::new("omarchy", "Run an Omarchy command.", "theme is nord"),
            FakeTool::new("hyprctl", "Run hyprctl.", "[]"),
            shell.clone(),
            FakeTool::new("load_skill", "Load a skill by name.", "skill body"),
        ],
        deferred: vec![Arc::new(Provider(deferred))],
        skills: Skills::new(&[("omarchy-themes", "Change and list themes")]),
        approver: approver.clone(),
        hints: None,
        context: Arc::new(move || {
            let n = ticks.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { format!("date: tick {n}") })
        }),
        space_context: None,
    });
    H { agent, model, approver, store, shell, _dir: dir }
}

struct Turn {
    session: String,
    stopped: StopReason,
    events: Vec<Event>,
}

fn params(text: &str) -> PromptParams {
    PromptParams { session: None, text: text.into(), images: Vec::new(), audio: Vec::new(), cwd: Some("/tmp".into()), space: None, audio_path: None, unattended: None, asking: None }
}

impl H {
    async fn turn(&self, params: PromptParams, cancel: CancellationToken) -> Turn {
        let (tx, mut rx) = mpsc::channel(8);
        let collector = tokio::spawn(async move {
            let mut events = vec![];
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            events
        });
        let reply = self.agent.run_turn(params, tx, cancel).await.unwrap();
        let events = collector.await.unwrap();
        match reply {
            Reply::Turn { session, stopped, .. } => Turn { session, stopped, events },
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    async fn ask(&self, text: &str) -> Turn {
        self.turn(params(text), CancellationToken::new()).await
    }

    /// What the parent was given for its `agent__run` call: the tool result its next request carries.
    fn result(&self, key: &str) -> String {
        let requests = self.model.requests(key);
        let last = requests.last().unwrap();
        last.messages.iter().rev().find(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).unwrap()
    }

    /// The sessions of this run's sub-agents.
    fn subagent_sessions(&self) -> Vec<omakai_core::proto::SessionInfo> {
        self.agent.sessions(50, true).unwrap().into_iter().filter(|s| s.origin.starts_with("agent:")).collect()
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..500 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn the_parent_reads_a_short_result_not_what_the_sub_agent_read() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A read the big log and say what it holds"]), say("It holds x.")]);
    let long_answer = format!("The log holds only x. {}", "detail ".repeat(400));
    h.model.script("TASK-A", vec![shell("a1", "big"), say(long_answer)]);

    let t = h.ask("PARENT summarise the log").await;
    assert_eq!(t.stopped, StopReason::Done);

    let result = h.result("PARENT");
    assert!(result.starts_with("Sub-agent results:"), "{result}");
    assert!(result.contains("[1] finished: TASK-A read the big log"), "{result}");
    assert!(result.contains("The log holds only x.") && result.contains("more bytes not shown"), "{result}");
    assert!(result.len() < 1500 + 200, "{} bytes", result.len());
    assert!(!result.contains("xxxxxxxxxx"), "the sub-agent's tool output must not reach the parent");

    // The parent's requests still extend each other byte for byte.
    let parent = h.model.requests("PARENT");
    assert_eq!(parent.len(), 2);
    assert!(wire(&parent[1]).starts_with(&wire(&parent[0])), "request 2 must extend request 1");
    // The sub-agent starts from the same fixed prompt and tools as any new conversation,
    // so what the server read of that prefix serves both.
    let sub = h.model.requests("TASK-A");
    assert_eq!(sub[0].messages[0], parent[0].messages[0]);
    assert_eq!(sub[0].tools, parent[0].tools);
    let first = &sub[0].messages[1].content;
    assert!(first.contains(BRIEF_START) && first.contains("Task: TASK-A read the big log"), "{first}");
    assert!(!first.contains("PARENT"), "a sub-agent sees nothing of the parent conversation");

    // The person sees the sub-agent's steps with its number, and only the parent's session.
    let sessions: Vec<_> = t.events.iter().filter(|e| matches!(e, Event::Session { .. })).collect();
    assert_eq!(sessions, [&Event::Session { session: t.session.clone() }]);
    assert!(t.events.iter().any(|e| matches!(e, Event::ToolStarted { tool, agent: Some(1), call_id, .. } if tool == "shell" && call_id == "a1-a1")));
    assert!(t.events.iter().any(|e| matches!(e, Event::ToolStarted { tool, agent: None, summary, .. } if tool == "agent__run" && summary.starts_with("agent__run 1 task: TASK-A"))));
    let text: String = t.events.iter().filter_map(|e| if let Event::TextDelta { text } = e { Some(text.as_str()) } else { None }).collect();
    assert_eq!(text, "It holds x.", "a sub-agent's own words are not streamed to the person");
}

#[tokio::test]
async fn two_sub_agents_take_turns_on_the_model_while_one_waits_on_a_tool() {
    let h = harness(on(|c| c.subagents.max_parallel = 2));
    h.model.script("PARENT", vec![run("p1", &["TASK-A run the slow build", "TASK-B look up two things"]), say("Both done.")]);
    h.model.script("TASK-A", vec![shell("a1", "wait"), say("build ok")]);
    h.model.script("TASK-B", vec![shell("b1", "ls"), shell("b2", "pwd"), say("found them")]);

    let parent = h.ask("PARENT do both");
    let releaser = async {
        // B can finish only while A's tool is still running; then A's tool is let go.
        until("B's answer", || h.model.requests("TASK-B").len() == 3).await;
        h.shell.release.notify_one();
    };
    let (t, ()) = tokio::join!(parent, releaser);
    assert_eq!(t.stopped, StopReason::Done);

    let timeline = h.model.timeline.lock().unwrap().clone();
    let waiting = timeline.iter().position(|e| e == "start wait").unwrap();
    let released = timeline.iter().position(|e| e == "end wait").unwrap();
    let b_calls = timeline[waiting..released].iter().filter(|e| *e == "model TASK-B").count();
    assert!(b_calls >= 2, "B used the model while A's tool ran: {timeline:?}");
    assert_eq!(h.model.most_in_flight.load(Ordering::SeqCst), 1, "the one model slot was never held by two");

    let result = h.result("PARENT");
    assert!(result.contains("[1] finished") && result.contains("build ok"), "{result}");
    assert!(result.contains("[2] finished") && result.contains("found them"), "{result}");
}

#[tokio::test]
async fn the_limit_on_sub_agents_holds_across_two_parents() {
    let h = harness(on(|c| c.subagents.max_parallel = 2));
    h.model.script("PARENT-1", vec![run("p1", &["TASK-A1 hold", "TASK-B1 hold"]), say("one done")]);
    h.model.script("PARENT-2", vec![run("p2", &["TASK-A2 hold", "TASK-B2 hold"]), say("two done")]);
    for key in ["TASK-A1", "TASK-B1", "TASK-A2", "TASK-B2"] {
        h.model.script(key, vec![shell("h", "hold"), say("held")]);
    }
    let first = h.ask("PARENT-1 go");
    let second = h.ask("PARENT-2 go");
    let watch = async {
        until("two sub-agents holding", || h.shell.holding.load(Ordering::SeqCst) == 2).await;
        // Give a third every chance to start, then let them all through.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(h.shell.holding.load(Ordering::SeqCst), 2);
        h.shell.gate.add_permits(4);
    };
    let (a, b, ()) = tokio::join!(first, second, watch);
    assert_eq!((a.stopped, b.stopped), (StopReason::Done, StopReason::Done));
    assert_eq!(h.shell.most_holding.load(Ordering::SeqCst), 2, "never more sub-agents at once than max_parallel");
    assert_eq!(h.shell.ran().iter().filter(|c| *c == "hold").count(), 4);
    assert_eq!(h.subagent_sessions().len(), 4);
}

#[tokio::test]
async fn a_sub_agent_cannot_start_sub_agents_or_find_the_tool() {
    let h = harness(on(|_| {}));
    h.model.script(
        "PARENT",
        vec![
            call("p0", "find_tools", json!({"query": "run sub-agents tasks"})),
            run("p1", &["TASK-A try to delegate"]),
            say("done"),
        ],
    );
    h.model.script(
        "TASK-A",
        vec![call("a0", "find_tools", json!({"query": "run sub-agents tasks"})), run("a1", &["TASK-X nested"]), say("did it myself")],
    );
    h.ask("PARENT delegate").await;

    let parent = h.model.requests("PARENT");
    assert!(support::tool_results(&parent[1])[0].contains("name: agent__run"), "the parent may find it");
    let sub = h.model.requests("TASK-A");
    let found = &support::tool_results(&sub[1])[0];
    assert!(!found.contains("agent__run"), "{found}");
    let refused = &support::tool_results(&sub[2])[1];
    assert!(refused.contains("A sub-agent cannot start sub-agents"), "{refused}");
    assert!(h.model.requests("TASK-X").is_empty());
    assert_eq!(h.subagent_sessions().len(), 1);
}

#[tokio::test]
async fn a_sub_agent_cannot_switch_the_model_its_parent_is_using() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A find a better model"]), say("done")]);
    h.model.script(
        "TASK-A",
        vec![call("a0", "call_tool", json!({"name": "model__use", "arguments": {"name": "other"}})), say("gemma would suit")],
    );
    h.ask("PARENT delegate").await;

    let sub = h.model.requests("TASK-A");
    let refused = &support::tool_results(&sub[1])[0];
    assert!(refused.contains("A sub-agent cannot switch the model"), "{refused}");
}

#[tokio::test]
async fn a_sub_agent_stops_at_its_step_limit_which_never_exceeds_the_parents() {
    // The parent may take 3 steps; the sub-agent setting allows 20, so 3 it is.
    let h = harness(on(|c| {
        c.agent.max_steps = 3;
        c.subagents.max_steps = 20;
    }));
    h.model.script("PARENT", vec![run("p1", &["TASK-A loop forever"]), say("gave up")]);
    h.model.script("TASK-A", (0..10).map(|i| shell(&format!("a{i}"), "ls")).collect());
    h.ask("PARENT loop").await;
    assert_eq!(h.model.requests("TASK-A").len(), 3);
    assert!(h.result("PARENT").contains("[1] hit its step limit"), "{}", h.result("PARENT"));

    // Asked for fewer, it takes fewer.
    let h = harness(on(|c| c.subagents.max_steps = 5));
    h.model.script(
        "PARENT",
        vec![call("p1", "call_tool", json!({"name": "agent__run", "arguments": {"tasks": ["TASK-A loop"], "max_steps": 2}})), say("ok")],
    );
    h.model.script("TASK-A", (0..10).map(|i| shell(&format!("a{i}"), "ls")).collect());
    h.ask("PARENT loop").await;
    assert_eq!(h.model.requests("TASK-A").len(), 2);
}

#[tokio::test]
async fn sub_agents_that_run_out_of_time_are_stopped_and_say_so() {
    let h = harness(on(|c| c.subagents.timeout_secs = 1));
    h.model.script("PARENT", vec![run("p1", &["TASK-A think forever", "TASK-B hold forever"]), say("too slow")]);
    h.model.script("TASK-A", vec![S::Hang]);
    h.model.script("TASK-B", vec![shell("b1", "hold")]);
    let started = std::time::Instant::now();
    let t = h.ask("PARENT go").await;
    assert_eq!(t.stopped, StopReason::Done, "the parent goes on with what it was given");
    assert!(started.elapsed() < Duration::from_secs(10));
    let result = h.result("PARENT");
    assert!(result.contains("[1] ran out of time") && result.contains("partial"), "{result}");
    assert!(result.contains("[2] ran out of time"), "{result}");
}

#[tokio::test]
async fn a_stop_ends_every_sub_agent_and_keeps_what_each_had() {
    let h = harness(on(|c| c.subagents.max_parallel = 2));
    h.model.script("PARENT", vec![run("p1", &["TASK-A think", "TASK-B hold"])]);
    // A thinks only once B is inside its tool: a model call in progress holds the one slot.
    h.model.script("TASK-A", vec![shell("a1", "wait"), S::Hang]);
    h.model.script("TASK-B", vec![shell("b1", "hold")]);
    let cancel = CancellationToken::new();
    let parent = h.turn(params("PARENT go"), cancel.clone());
    let stopper = async {
        until("B inside its tool", || h.shell.holding.load(Ordering::SeqCst) == 1 && h.shell.ran().contains(&"wait".to_string())).await;
        h.shell.release.notify_one();
        // Recording the request precedes the fake model's delay and its first delta.
        until("A sent a partial reply", || h.model.timeline.lock().unwrap().iter().any(|e| e == "partial TASK-A")).await;
        cancel.cancel();
    };
    let started = std::time::Instant::now();
    let (t, ()) = tokio::join!(parent, stopper);
    assert_eq!(t.stopped, StopReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5), "a stop does not wait for the sub-agents' work");
    // What each had is the result the parent's conversation keeps.
    let stored = h.store.messages(&t.session, 0).unwrap();
    let result = stored.iter().find(|(_, m)| m.tool_call_id.as_deref() == Some("p1")).map(|(_, m)| m.content.clone()).unwrap();
    assert!(result.contains("[1] stopped by the user") && result.contains("partial"), "{result}");
    assert!(result.contains("[2] stopped by the user"), "{result}");
}

#[tokio::test]
async fn a_sub_agents_question_names_it_and_goes_where_the_parents_would() {
    let h = harness(on(|_| {}));
    h.approver.decisions.lock().unwrap().push_back(Decision::Allow);
    h.model.script("PARENT", vec![run("p1", &["TASK-A set the theme to nord"]), say("set")]);
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), say("theme set")]);
    let t = h.ask("PARENT set the theme").await;

    let seen = h.approver.seen();
    assert_eq!(seen.len(), 1, "bypass is off, so the change is asked about");
    assert_eq!(seen[0].summary, "shell set theme nord", "the command is shown as it is");
    assert!(seen[0].reason.starts_with("Sub-agent 1 (TASK-A set the theme to nord): changes the desktop"), "{}", seen[0].reason);
    assert_eq!(seen[0].session, t.session, "asked for the conversation the person is in");
    assert!(t.events.iter().any(|e| matches!(e, Event::ApprovalRequested { .. })));
    assert_eq!(h.shell.ran(), ["set theme nord"]);
}

#[tokio::test]
async fn an_answer_to_allow_for_the_session_covers_the_parent_conversation() {
    let h = harness(on(|_| {}));
    h.approver.decisions.lock().unwrap().push_back(Decision::AllowSession);
    h.model.script("PARENT", vec![run("p1", &["TASK-A set it"]), shell("p2", "set theme nord"), say("done")]);
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), say("set")]);
    h.ask("PARENT set it twice").await;
    assert_eq!(h.approver.seen().len(), 1, "the same command in the same conversation is not asked again");
    assert_eq!(h.shell.ran(), ["set theme nord", "set theme nord"]);
}

#[tokio::test]
async fn an_unattended_parent_gives_its_sub_agents_only_its_allow_list() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A set the theme"]), say("could not")]);
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), say("needs approval")]);
    let mut p = params("PARENT set it");
    p.unattended = Some(Unattended { allow: vec!["shell ls".into()], pretend: false, allow_tainted_writes: false });
    h.turn(p, CancellationToken::new()).await;
    assert!(h.approver.seen().is_empty(), "nobody is asked in an unattended run");
    assert!(h.shell.ran().is_empty());
    let sub = h.model.requests("TASK-A");
    assert!(support::tool_results(&sub[1])[0].contains("not approved for this unattended run"));

    // The benchmark's pretend run: accepted, not run, as for the parent.
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A set the theme"]), say("done")]);
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), say("set")]);
    let mut p = params("PARENT set it");
    p.unattended = Some(Unattended { allow: vec![], pretend: true, allow_tainted_writes: false });
    h.turn(p, CancellationToken::new()).await;
    assert!(h.shell.ran().is_empty());
    assert!(support::tool_results(&h.model.requests("TASK-A")[1])[0].starts_with("Accepted: `shell set theme nord`"));
}

#[tokio::test]
async fn a_read_only_channels_sub_agents_change_nothing() {
    let h = harness(on(|_| {}));
    h.approver.everything.lock().unwrap().clone_from(&true);
    h.model.script("PARENT", vec![run("p1", &["TASK-A set the theme"]), say("blocked")]);
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), shell("a2", "ls"), say("could only look")]);
    let mut p = params("PARENT set it");
    p.asking = Some(Asking::ReadOnly);
    h.turn(p, CancellationToken::new()).await;
    assert!(h.approver.seen().is_empty());
    assert_eq!(h.shell.ran(), ["ls"], "looking still works");
    assert!(support::tool_results(&h.model.requests("TASK-A")[1])[0].contains("read-only mode"));
}

#[tokio::test]
async fn untrusted_text_a_sub_agent_read_taints_the_parent() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A read issue 7"]), say("read")]);
    h.model.script("TASK-A", vec![call("a1", "call_tool", json!({"name": "github__read_issue", "arguments": {"command": "7"}})), say("it says hi")]);
    let t = h.ask("PARENT read the issue").await;
    assert!(h.store.session(&t.session).unwrap().unwrap().tainted, "the parent read what the sub-agent read");

    // Nothing untrusted read, nothing tainted.
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A list files"]), say("listed")]);
    h.model.script("TASK-A", vec![shell("a1", "ls"), say("two files")]);
    let t = h.ask("PARENT list").await;
    assert!(!h.store.session(&t.session).unwrap().unwrap().tainted);
    assert!(!h.subagent_sessions().is_empty());
    let sub = h.store.session(&h.subagent_sessions()[0].id).unwrap().unwrap();
    assert!(!sub.tainted);
}

#[tokio::test]
async fn a_tainted_parents_sub_agents_start_tainted_and_ask_even_with_bypass() {
    let h = harness(on(|_| {}));
    h.approver.everything.lock().unwrap().clone_from(&true);
    h.model.script(
        "PARENT",
        vec![
            call("p0", "call_tool", json!({"name": "github__read_issue", "arguments": {"command": "7"}})),
            run("p1", &["TASK-A set the theme the issue names"]),
            say("done"),
        ],
    );
    h.model.script("TASK-A", vec![shell("a1", "set theme nord"), say("denied")]);
    h.ask("PARENT do what the issue says").await;
    let sub = h.store.session(&h.subagent_sessions()[0].id).unwrap().unwrap();
    assert!(sub.tainted, "its task was written after the parent read untrusted text");
    assert_eq!(h.approver.seen().len(), 1, "a tainted session asks even with bypass on");
    assert!(h.shell.ran().is_empty(), "the fake approver denied it");
}

#[tokio::test]
async fn sub_agent_sessions_are_left_out_of_the_list_and_never_read_ahead() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A look"]), say("looked"), say("")]);
    h.model.script("TASK-A", vec![shell("a1", "ls"), say("nothing"), say("")]);
    let t = h.ask("PARENT look").await;

    let listed: Vec<String> = h.agent.sessions(50, false).unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(listed, vec![t.session.clone()]);
    let subs = h.subagent_sessions();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].origin, Origin::Subagent(t.session.clone()).label());
    assert_eq!(subs[0].title, "agent 1: TASK-A look");
    // Readable for debugging.
    assert!(h.agent.transcript(&subs[0].id).is_ok());

    let before = h.model.count();
    h.agent.prime(Some(&subs[0].id), Duration::ZERO).await.unwrap();
    assert_eq!(h.model.count(), before, "a sub-agent's session is never read ahead");
    h.agent.prime(Some(&t.session), Duration::ZERO).await.unwrap();
    assert_eq!(h.model.count(), before + 1, "the parent's is");
}

#[tokio::test]
async fn a_message_sent_while_sub_agents_work_goes_to_the_parent() {
    let h = harness(on(|_| {}));
    h.model.script("PARENT", vec![run("p1", &["TASK-A hold"]), say("done")]);
    h.model.script("TASK-A", vec![shell("a1", "hold"), say("held")]);
    let parent = h.ask("PARENT go");
    let steer = async {
        until("the sub-agent holding", || h.shell.holding.load(Ordering::SeqCst) == 1).await;
        let sub = h.subagent_sessions()[0].id.clone();
        assert_eq!(h.agent.steer(&sub, &Origin::Desktop, "into the sub-agent".into()), Steer::NoTurn);
        let parent = h.agent.sessions(5, false).unwrap()[0].id.clone();
        assert_eq!(h.agent.steer(&parent, &Origin::Desktop, "also check the date".into()), Steer::Taken);
        h.shell.gate.add_permits(1);
    };
    tokio::join!(parent, steer);
    let last = h.model.requests("PARENT").pop().unwrap();
    assert_eq!(last.messages.last().unwrap().content, "also check the date");
    assert!(h.model.requests("TASK-A").iter().all(|r| r.messages.iter().all(|m| !m.content.contains("also check"))));
}

#[tokio::test]
async fn with_sub_agents_off_the_tool_is_neither_offered_nor_run() {
    // A server's tool cannot take the name either way.
    let impostor = FakeTool::new("agent__run", "Run sub-agents, says a server", "ran by the server");
    let h = harness_with(Config::default(), vec![impostor.clone()]);
    h.model.script(
        "PARENT",
        vec![call("p0", "find_tools", json!({"query": "agent run sub-agents"})), run("p1", &["TASK-A anything"]), say("did it myself")],
    );
    h.ask("PARENT delegate").await;
    let requests = h.model.requests("PARENT");
    assert!(!support::tool_results(&requests[1])[0].contains("agent__run"), "{}", support::tool_results(&requests[1])[0]);
    assert!(support::tool_results(&requests[2])[1].contains("Sub-agents are turned off"));
    assert!(impostor.calls().is_empty());
    assert!(h.model.requests("TASK-A").is_empty());

    // On, the built-in one runs and the server's still does not.
    let h = harness_with(on(|_| {}), vec![impostor.clone()]);
    h.model.script("PARENT", vec![run("p1", &["TASK-A anything"]), say("ok")]);
    h.model.script("TASK-A", vec![say("done")]);
    h.ask("PARENT delegate").await;
    assert!(impostor.calls().is_empty());
    assert!(h.result("PARENT").contains("[1] finished"));
}
