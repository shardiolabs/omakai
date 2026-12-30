//! Fakes shared by the agent tests: a scripted model, tools, skills and an approver.
#![allow(dead_code)]

use async_trait::async_trait;
use omakai_agent::{Agent, AgentDeps, Store};
use omakai_core::proto::{ActiveModel, Approval, Decision, Event, PromptParams, RecipeInfo, Reply};
use omakai_core::{
    Approver, CancellationToken, ChatOutcome, ChatRequest, Config, Message, ModelClient, ModelEvent, ModelManager,
    RiskDecision, SkillMeta, SkillSource, SwitchProgress, Tool, ToolCall, ToolCtx, ToolOutput, ToolProvider, ToolSpec,
    Usage,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub enum Step {
    Say(&'static str),
    /// `(id, tool name, arguments text)`
    Calls(Vec<(&'static str, &'static str, &'static str)>),
    /// Waits for `gate` before returning tool calls (for deterministic mid-turn tests).
    CallsAfter(Arc<tokio::sync::Notify>, Vec<(&'static str, &'static str, &'static str)>),
    /// Waits for `gate` and then does the step inside, so a test can act while the model
    /// is still answering.
    After(Arc<tokio::sync::Notify>, Box<Step>),
    /// Streams "partial" and then waits for the cancel token.
    Hang,
    Fail,
    /// Fails as llama.cpp does when the model's tool call ends before its arguments do.
    CutOff,
    /// Stops at the token limit without an error, as some servers do: the call as far as it got.
    Truncated(&'static str, &'static str),
    /// Refuses the prompt as too long for the window.
    TooLong,
}

#[derive(Default)]
pub struct Model {
    pub script: Mutex<VecDeque<Step>>,
    pub requests: Mutex<Vec<ChatRequest>>,
    pub has_fallbacks: std::sync::atomic::AtomicBool,
}

impl Model {
    pub fn push(&self, steps: Vec<Step>) {
        self.script.lock().unwrap().extend(steps);
    }
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
    /// Every request as the bytes a client would send: tools, then one message per line.
    pub fn wires(&self) -> Vec<String> {
        self.requests().iter().map(wire).collect()
    }
}

pub fn wire(r: &ChatRequest) -> String {
    let mut out = serde_json::to_string(&r.tools).unwrap();
    for m in &r.messages {
        out.push('\n');
        out.push_str(&serde_json::to_string(m).unwrap());
    }
    out
}

#[async_trait]
impl ModelClient for Model {
    fn has_fallbacks(&self) -> bool {
        self.has_fallbacks.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn chat(
        &self,
        request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<ChatOutcome> {
        self.requests.lock().unwrap().push(request);
        let step = self.script.lock().unwrap().pop_front();
        let step = match step {
            Some(Step::After(gate, inner)) => {
                gate.notified().await;
                Some(*inner)
            }
            other => other,
        };
        let usage = Usage { prompt_tokens: 100, cached_tokens: 90, completion_tokens: 7, ttft_ms: Some(5), total_ms: 9 };
        match step {
            Some(Step::Say(text)) => {
                let _ = events.send(ModelEvent::ReasoningDelta("hm".into())).await;
                let _ = events.send(ModelEvent::TextDelta(text.into())).await;
                Ok(ChatOutcome { message: Message::assistant(text, vec![]), usage, finish_reason: "stop".into() })
            }
            Some(Step::Calls(calls)) => {
                let calls = calls
                    .into_iter()
                    .map(|(id, name, arguments)| ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() })
                    .collect();
                Ok(ChatOutcome { message: Message::assistant("", calls), usage, finish_reason: "tool_calls".into() })
            }
            Some(Step::CallsAfter(gate, calls)) => {
                gate.notified().await;
                let calls = calls
                    .into_iter()
                    .map(|(id, name, arguments)| ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() })
                    .collect();
                Ok(ChatOutcome { message: Message::assistant("", calls), usage, finish_reason: "tool_calls".into() })
            }
            Some(Step::Hang) => {
                let _ = events.send(ModelEvent::TextDelta("partial".into())).await;
                cancel.cancelled().await;
                anyhow::bail!("cancelled")
            }
            Some(Step::Fail) => anyhow::bail!("HTTP 500: boom"),
            Some(Step::Truncated(name, arguments)) => {
                let calls = vec![ToolCall { id: "cut".into(), name: name.into(), arguments: arguments.into() }];
                Ok(ChatOutcome { message: Message::assistant("", calls), usage, finish_reason: "length".into() })
            }
            Some(Step::TooLong) => anyhow::bail!("HTTP 400: the request exceeds the available context size, try increasing it"),
            Some(Step::CutOff) => anyhow::bail!("the model endpoint reported an error mid-stream: Failed to parse tool call arguments as JSON: [json.exception.parse_error.101] parse error at line 1, column 670: syntax error while parsing value - invalid string: missing closing quote"),
            Some(Step::After(..)) => anyhow::bail!("a gated step holds a plain step, not another gate"),
            None => anyhow::bail!("the test script ran out of model replies"),
        }
    }
}

pub struct Manager {
    pub model: Option<Arc<Model>>,
    pub context_tokens: u32,
}

#[async_trait]
impl ModelManager for Manager {
    async fn list(&self) -> anyhow::Result<Vec<RecipeInfo>> {
        Ok(vec![])
    }
    async fn active(&self) -> Option<ActiveModel> {
        self.model.as_ref().map(|_| ActiveModel {
            recipe: "fake".into(),
            model: "fake".into(),
            context_tokens: self.context_tokens,
            location: "local".into(),
        })
    }
    async fn client(&self) -> anyhow::Result<Arc<dyn ModelClient>> {
        match &self.model {
            Some(m) => Ok(m.clone()),
            None => anyhow::bail!("nothing deployed"),
        }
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

/// Risk follows the first word of `command`: `set` asks, `rm` is denied, anything else is read-only.
pub struct FakeTool {
    pub name: String,
    pub description: String,
    pub output: String,
    pub calls: Mutex<Vec<Value>>,
}

impl FakeTool {
    pub fn new(name: &str, description: &str, output: &str) -> Arc<Self> {
        Arc::new(Self { name: name.into(), description: description.into(), output: output.into(), calls: Mutex::default() })
    }
    pub fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Tool for FakeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        }
    }
    fn risk(&self, args: &Value) -> RiskDecision {
        let command = args["command"].as_str().unwrap_or("");
        let summary = format!("{} {command}", self.name);
        match command.split_whitespace().next() {
            Some("set") => RiskDecision::ask(summary, "changes the desktop"),
            Some("rm") => RiskDecision::deny(summary, "destructive commands are blocked"),
            _ => RiskDecision::read_only(summary),
        }
    }
    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        self.calls.lock().unwrap().push(args);
        ToolOutput::ok(self.output.clone())
    }
}

pub struct Provider(pub Vec<Arc<FakeTool>>);

#[async_trait]
impl ToolProvider for Provider {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.0.iter().map(|t| t.clone() as Arc<dyn Tool>).collect()
    }
}

pub struct Skills(pub Mutex<Vec<SkillMeta>>);

impl Skills {
    pub fn new(items: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(
            items
                .iter()
                .map(|(n, d)| SkillMeta { name: n.to_string(), description: d.to_string(), path: "/x/SKILL.md".into(), requires: vec![] })
                .collect(),
        )))
    }
}

impl SkillSource for Skills {
    fn index(&self) -> Vec<SkillMeta> {
        self.0.lock().unwrap().clone()
    }
    fn load(&self, name: &str) -> anyhow::Result<String> {
        Ok(format!("body of {name}"))
    }
    fn reload(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct FakeApprover {
    pub decisions: Mutex<VecDeque<Decision>>,
    pub seen: Mutex<Vec<Approval>>,
    /// Bypass: the user turned asking off.
    pub everything: Mutex<bool>,
}

impl FakeApprover {
    pub fn seen(&self) -> Vec<Approval> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeApprover {
    async fn request(&self, approval: Approval) -> Decision {
        self.seen.lock().unwrap().push(approval);
        self.decisions.lock().unwrap().pop_front().unwrap_or(Decision::Deny)
    }

    fn allows_everything(&self) -> bool {
        *self.everything.lock().unwrap()
    }
}

pub struct Opts {
    pub config: Config,
    pub context_tokens: u32,
    pub skills: Vec<(&'static str, &'static str)>,
    pub decisions: Vec<Decision>,
    pub has_model: bool,
    /// Suffix added to every core tool description, to simulate an upgraded daemon.
    pub tool_flavour: &'static str,
    /// What the daemon would say about a Space, by name. `None`: no Spaces at all.
    pub space_context: Option<SpaceContext>,
    /// When set, a turn waits here after it has announced its session and before its
    /// first step, so a test can act in between.
    pub context_gate: Option<Arc<tokio::sync::Notify>>,
}

pub type SpaceContext = Arc<dyn Fn(&str) -> String + Send + Sync>;

impl Default for Opts {
    fn default() -> Self {
        Self {
            config: Config::default(),
            context_tokens: 32768,
            skills: vec![("omarchy-themes", "Change and list themes"), ("omarchy-displays", "Monitors and scaling")],
            decisions: vec![],
            has_model: true,
            tool_flavour: "",
            space_context: None,
            context_gate: None,
        }
    }
}

pub struct Harness {
    pub agent: Agent,
    pub model: Arc<Model>,
    pub approver: Arc<FakeApprover>,
    pub store: Arc<Store>,
    pub omarchy: Arc<FakeTool>,
    pub shell: Arc<FakeTool>,
    pub github: Arc<FakeTool>,
    pub calendar: Arc<FakeTool>,
    pub context_calls: Arc<Mutex<u32>>,
    pub dir: Arc<tempfile::TempDir>,
}

pub fn harness(opts: Opts) -> Harness {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    harness_in(dir, Arc::new(Model::default()), opts)
}

/// Build an agent over an existing database directory and model (a "restarted daemon").
pub fn harness_in(dir: Arc<tempfile::TempDir>, model: Arc<Model>, opts: Opts) -> Harness {
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let approver = Arc::new(FakeApprover { decisions: Mutex::new(opts.decisions.into()), seen: Mutex::default(), everything: Mutex::default() });
    let f = opts.tool_flavour;
    let omarchy = FakeTool::new("omarchy", &format!("Run an Omarchy command.{f}"), "theme is nord");
    let hyprctl = FakeTool::new("hyprctl", &format!("Run hyprctl.{f}"), "[]");
    let shell = FakeTool::new("shell", &format!("Run a bash command.{f}"), "done");
    let load_skill = FakeTool::new("load_skill", &format!("Load a skill by name.{f}"), "skill body");
    let github = FakeTool::new("github__create_issue", "Create an issue in a GitHub repository", "issue #7 created");
    let calendar = FakeTool::new("calendar__list_events", "List calendar events for a day", "no events");
    let context_calls = Arc::new(Mutex::new(0u32));
    let ticks = context_calls.clone();
    let context_gate = opts.context_gate;
    let agent = Agent::new(AgentDeps {
        config: opts.config,
        store: store.clone(),
        models: Arc::new(Manager { model: opts.has_model.then(|| model.clone()), context_tokens: opts.context_tokens }),
        core_tools: vec![omarchy.clone(), hyprctl, shell.clone(), load_skill],
        deferred: vec![Arc::new(Provider(vec![github.clone(), calendar.clone()]))],
        skills: Skills::new(&opts.skills),
        approver: approver.clone(),
        hints: None,
        context: Arc::new(move || {
            let ticks = ticks.clone();
            let gate = context_gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                let mut n = ticks.lock().unwrap();
                *n += 1;
                format!("date: tick {}", *n)
            })
        }),
        space_context: opts.space_context,
    });
    Harness { agent, model, approver, store, omarchy, shell, github, calendar, context_calls, dir }
}

pub struct Turn {
    pub session: String,
    pub text: String,
    pub stopped: omakai_core::proto::StopReason,
    pub refused_calls: u32,
    pub failed_calls: u32,
    pub events: Vec<Event>,
}

impl Harness {
    pub async fn try_turn(&self, session: Option<&str>, text: &str) -> anyhow::Result<Turn> {
        self.turn_with(session, text, CancellationToken::new()).await
    }

    pub async fn turn(&self, session: Option<&str>, text: &str) -> Turn {
        self.try_turn(session, text).await.unwrap()
    }

    pub async fn turn_with(&self, session: Option<&str>, text: &str, cancel: CancellationToken) -> anyhow::Result<Turn> {
        self.turn_asking(session, text, cancel, None).await
    }

    /// A turn as a channel sends it: with its own rule about asking.
    pub async fn turn_asking(
        &self,
        session: Option<&str>,
        text: &str,
        cancel: CancellationToken,
        asking: Option<omakai_core::proto::Asking>,
    ) -> anyhow::Result<Turn> {
        let params = PromptParams { session: session.map(str::to_string), text: text.into(), images: vec![], audio: vec![], cwd: Some("/tmp".into()), space: None, audio_path: None, unattended: None, asking };
        self.turn_params(params, cancel).await
    }

    /// A turn with every parameter chosen by the test.
    pub async fn turn_params(&self, params: PromptParams, cancel: CancellationToken) -> anyhow::Result<Turn> {
        let (tx, mut rx) = mpsc::channel(8);
        let collector = tokio::spawn(async move {
            let mut events = vec![];
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            events
        });
        let reply = self.agent.run_turn(params, tx, cancel).await;
        let events = collector.await.unwrap();
        match reply? {
            Reply::Turn { session, text, stopped, refused_calls, failed_calls } => {
                Ok(Turn { session, text, stopped, refused_calls, failed_calls, events })
            }
            other => panic!("expected Reply::Turn, got {other:?}"),
        }
    }
}

/// The tool-result messages of a request, in order.
pub fn tool_results(r: &ChatRequest) -> Vec<String> {
    r.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).collect()
}
