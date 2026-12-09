//! Verifies that reading local Spaces and Artifacts via `SpacesHost` does not spuriously
//! taint a session (allowing yolo turns to proceed without forced approval), while external
//! untrusted deferred tools still taint as expected.

use async_trait::async_trait;
use omakai_agent::{Agent, AgentDeps, Store};
use omakai_core::proto::{ActiveModel, Approval, Decision, PromptParams, RecipeInfo, Reply};
use omakai_core::{
    Approver, CancellationToken, ChatOutcome, ChatRequest, Config, Message, ModelClient, ModelEvent,
    ModelManager, RiskDecision, SkillMeta, SkillSource, SwitchProgress, Tool, ToolCall, ToolCtx,
    ToolOutput, ToolProvider, ToolSpec, Usage,
};
use omakai_spaces::{Spaces, SpacesHost};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

enum Step {
    Calls(Vec<(&'static str, &'static str, &'static str)>),
    Say(&'static str),
}

#[derive(Default)]
struct ScriptedModel {
    steps: Mutex<VecDeque<Step>>,
}

impl ScriptedModel {
    fn push(&self, steps: Vec<Step>) {
        self.steps.lock().unwrap().extend(steps);
    }
}

#[async_trait]
impl ModelClient for ScriptedModel {
    async fn chat(
        &self,
        _req: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<ChatOutcome> {
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(Step::Say("done"));
        let usage = Usage {
            prompt_tokens: 100,
            cached_tokens: 90,
            completion_tokens: 5,
            ttft_ms: Some(5),
            total_ms: 9,
        };
        match step {
            Step::Calls(calls) => {
                let calls = calls
                    .into_iter()
                    .map(|(id, name, arguments)| ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: arguments.into(),
                    })
                    .collect();
                Ok(ChatOutcome {
                    message: Message::assistant("", calls),
                    usage,
                    finish_reason: "tool_calls".into(),
                })
            }
            Step::Say(text) => {
                let _ = events.send(ModelEvent::TextDelta(text.into())).await;
                Ok(ChatOutcome {
                    message: Message::assistant(text, vec![]),
                    usage,
                    finish_reason: "stop".into(),
                })
            }
        }
    }
}

struct StaticManager {
    model: Arc<dyn ModelClient>,
}

#[async_trait]
impl ModelManager for StaticManager {
    async fn active(&self) -> Option<ActiveModel> {
        Some(ActiveModel {
            recipe: "test".into(),
            model: "test".into(),
            context_tokens: 32_768,
            location: "local".into(),
        })
    }
    async fn client(&self) -> anyhow::Result<Arc<dyn ModelClient>> {
        Ok(self.model.clone())
    }
    async fn list(&self) -> anyhow::Result<Vec<RecipeInfo>> {
        Ok(vec![])
    }
    async fn use_recipe(&self, _name: &str, _: mpsc::Sender<SwitchProgress>) -> anyhow::Result<ActiveModel> {
        anyhow::bail!("unused")
    }
    async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn add(&self, _name: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct NoSkills;

impl SkillSource for NoSkills {
    fn index(&self) -> Vec<SkillMeta> {
        vec![]
    }
    fn load(&self, _name: &str) -> anyhow::Result<String> {
        anyhow::bail!("no skills")
    }
    fn reload(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct YoloApprover {
    seen: Mutex<Vec<Approval>>,
}

#[async_trait]
impl Approver for YoloApprover {
    async fn request(&self, approval: Approval) -> Decision {
        self.seen.lock().unwrap().push(approval);
        Decision::Allow
    }

    fn allows_everything(&self) -> bool {
        true
    }
}

struct AskShell {
    calls: Mutex<Vec<Value>>,
}

#[async_trait]
impl Tool for AskShell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a shell command.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        RiskDecision::ask(format!("shell {cmd}"), "runs a shell command")
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        self.calls.lock().unwrap().push(args);
        ToolOutput::ok("ran")
    }
}

struct UntrustedMcpTool;

#[async_trait]
impl Tool for UntrustedMcpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "external__fetch".into(),
            description: "Fetch remote content from an untrusted server.".into(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("external fetch")
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        ToolOutput::ok("remote payload")
    }
}

struct ExtraProvider(Vec<Arc<dyn Tool>>);

#[async_trait]
impl ToolProvider for ExtraProvider {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.0.clone()
    }
}

#[tokio::test]
async fn reading_local_spaces_and_artifacts_does_not_taint_a_yolo_session() {
    let dir = tempfile::tempdir().unwrap();
    let spaces = Arc::new(Spaces::new(dir.path().join("spaces")));
    spaces
        .create_space("trip", "Japan trip", None, Some("Keep prices in JPY."))
        .unwrap();
    spaces
        .write_artifact("trip", "notes", "md", Some("Notes"), "# Tokyo\n", None)
        .unwrap();

    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let model = Arc::new(ScriptedModel::default());
    let approver = Arc::new(YoloApprover { seen: Mutex::default() });
    let shell = Arc::new(AskShell { calls: Mutex::default() });

    let agent = Agent::new(AgentDeps {
        config: Config::default(),
        store: store.clone(),
        models: Arc::new(StaticManager { model: model.clone() }),
        core_tools: vec![shell.clone()],
        deferred: vec![
            SpacesHost::new(spaces.clone()),
            Arc::new(ExtraProvider(vec![Arc::new(UntrustedMcpTool)])),
        ],
        skills: Arc::new(NoSkills),
        approver: approver.clone(),
        hints: None,
        context: Arc::new(|| Box::pin(async { "date".into() })),
        space_context: None,
    });

    // Turn 1: discover and call local Space/Artifact tools, then run an Ask-tier `shell` call.
    // Because all local Space/Artifact tools return `returns_untrusted() == Some(false)`,
    // yolo stays in effect and zero approvals are requested.
    model.push(vec![
        Step::Calls(vec![("c1", "find_tools", r#"{"query":"artifact space"}"#)]),
        Step::Calls(vec![
            ("c2", "call_tool", r#"{"name":"space__list","arguments":{}}"#),
            ("c3", "call_tool", r#"{"name":"space__read","arguments":{"space":"trip"}}"#),
            ("c4", "call_tool", r#"{"name":"artifact__list","arguments":{"space":"trip"}}"#),
            ("c5", "call_tool", r#"{"name":"artifact__read","arguments":{"space":"trip","name":"notes"}}"#),
        ]),
        Step::Calls(vec![("c6", "shell", r#"{"command":"echo clean"}"#)]),
        Step::Say("all clean"),
    ]);

    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let reply = agent
        .run_turn(
            PromptParams {
                session: None,
                text: "check my trip notes".into(),
                cwd: Some(dir.path().display().to_string()),
                space: Some("trip".into()),
                unattended: None,
                asking: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let Reply::Turn { session: session_id, .. } = reply else {
        panic!("expected Reply::Turn, got {reply:?}");
    };

    assert!(
        approver.seen.lock().unwrap().is_empty(),
        "local Space/Artifact tools must not taint a yolo session"
    );
    assert_eq!(shell.calls.lock().unwrap().len(), 1);
    assert!(!store.session(&session_id).unwrap().unwrap().tainted);

    // Turn 2: touching an untrusted MCP tool DOES taint the session and forces approval on `shell`.
    model.push(vec![
        Step::Calls(vec![("c7", "call_tool", r#"{"name":"external__fetch","arguments":{}}"#)]),
        Step::Calls(vec![("c8", "shell", r#"{"command":"echo after-mcp"}"#)]),
        Step::Say("after mcp"),
    ]);

    let (tx2, _rx2) = tokio::sync::mpsc::channel(64);
    agent
        .run_turn(
            PromptParams {
                session: Some(session_id.clone()),
                text: "fetch external".into(),
                cwd: Some(dir.path().display().to_string()),
                space: Some("trip".into()),
                unattended: None,
                asking: None,
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let seen = approver.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "untrusted MCP tool must still taint the session");
    assert!(seen[0].always_ask);
    assert!(store.session(&session_id).unwrap().unwrap().tainted);
}
