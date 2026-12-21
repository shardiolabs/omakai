mod support;

use omakai_agent::{Agent, AgentDeps, Origin, SessionRecallProvider, Store};
use omakai_core::proto::{Decision, PromptParams};
use omakai_core::{
    CancellationToken, Config, ImagePart, Message, Risk, Tool, ToolCall, ToolCtx, ToolProvider,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use support::{FakeApprover, FakeTool, Manager, Model, Skills, Step, tool_results};

async fn recall_tool(store: Arc<Store>) -> Arc<dyn Tool> {
    let provider = SessionRecallProvider::new(store);
    let tools = provider.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "session__recall");
    tools[0].clone()
}

fn ctx_for(session: &str) -> ToolCtx {
    ToolCtx::new(session, PathBuf::from("/tmp"), CancellationToken::new())
}

#[tokio::test]
async fn spec_risk_and_untrusted_contract() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let tool = recall_tool(store).await;

    let spec = tool.spec();
    assert_eq!(spec.name, "session__recall");
    // Must never declare a `session` parameter.
    assert!(spec.parameters["properties"].get("session").is_none());
    assert_eq!(spec.parameters["additionalProperties"], json!(false));

    let decision = tool.risk(&json!({ "query": "nord theme" }));
    assert_eq!(decision.risk, Risk::ReadOnly);
    assert!(decision.summary.contains("nord theme"));
    assert_eq!(tool.risk(&json!({})).risk, Risk::ReadOnly);
    assert_eq!(tool.returns_untrusted(), Some(true));
}

#[tokio::test]
async fn empty_when_no_turns_dropped_and_strictly_session_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let tool = recall_tool(store.clone()).await;

    let sess_a = store.create_session("S", &[], &Origin::Desktop).unwrap();
    let sess_b = store.create_session("S", &[], &Origin::Desktop).unwrap();

    // Session A has messages, none dropped yet (cut_seq == 0).
    store.append(&sess_a.id, &Message::user("alpha active turn")).unwrap();
    store.append(&sess_a.id, &Message::assistant("alpha reply", vec![])).unwrap();

    // Session B has dropped messages with a distinct secret marker.
    store.append(&sess_b.id, &Message::user("beta-only-secret-turn")).unwrap();
    store.append(&sess_b.id, &Message::assistant("beta-only-secret-reply", vec![])).unwrap();
    store.append(&sess_b.id, &Message::user("beta kept turn")).unwrap();
    store.set_cut(&sess_b.id, 3).unwrap();

    // Session A sees nothing dropped (even if the caller tries passing `session: sess_b.id`).
    let out = tool.call(json!({ "session": sess_b.id }), &ctx_for(&sess_a.id)).await;
    assert!(!out.is_error);
    assert!(out.untrusted);
    assert!(out.content.contains("No earlier turns have been dropped"), "{}", out.content);
    assert!(!out.content.contains("beta-only-secret"), "{}", out.content);
    assert!(!out.content.contains("alpha active turn"), "{}", out.content);

    // Compact session A at seq 3 after adding a kept turn: only seq 1..=2 are visible.
    store.append(&sess_a.id, &Message::user("alpha kept turn")).unwrap();
    store.set_cut(&sess_a.id, 3).unwrap();

    let out_a = tool.call(json!({ "session": sess_b.id }), &ctx_for(&sess_a.id)).await;
    assert!(!out_a.is_error && out_a.untrusted);
    assert!(out_a.content.contains("alpha active turn"), "{}", out_a.content);
    assert!(out_a.content.contains("alpha reply"), "{}", out_a.content);
    assert!(!out_a.content.contains("alpha kept turn"), "kept turns (seq >= cut_seq) must not appear");
    assert!(!out_a.content.contains("beta-only-secret"), "other session must never leak");
}

#[tokio::test]
async fn query_before_seq_and_limit_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let tool = recall_tool(store.clone()).await;

    let s = store.create_session("S", &[], &Origin::Desktop).unwrap();
    // 12 dropped messages (seqs 1..=12), then seq 13 kept.
    for i in 1..=6 {
        store
            .append(&s.id, &Message::user(format!("<context>\ndate: d\n</context>\n\nUser turn #{i} topic-alpha")))
            .unwrap();
        let tag = if i % 2 == 0 { "EVEN_MARKER" } else { "ODD_MARKER" };
        store.append(&s.id, &Message::assistant(format!("Assistant reply #{i} {tag}"), vec![])).unwrap();
    }
    store.append(&s.id, &Message::user("current kept turn")).unwrap();
    store.set_cut(&s.id, 13).unwrap();

    // Default limit = 5 returns the newest 5 dropped messages (seq 8..=12) in chronological order.
    let page1 = tool.call(json!({}), &ctx_for(&s.id)).await;
    assert!(!page1.is_error && page1.untrusted);
    assert!(page1.content.contains("seq 8..=12"), "{}", page1.content);
    assert!(page1.content.contains("pass before_seq 8"), "{}", page1.content);
    assert!(page1.content.find("[seq 8]").unwrap() < page1.content.find("[seq 12]").unwrap());
    assert!(!page1.content.contains("[seq 7]"));
    assert!(!page1.content.contains("<context>"), "user context wrapper should be stripped");

    // Step backward with `before_seq: 8` and `limit: 5` -> seq 3..=7.
    let page2 = tool.call(json!({ "before_seq": 8, "limit": 5 }), &ctx_for(&s.id)).await;
    assert!(page2.content.contains("seq 3..=7"), "{}", page2.content);
    assert!(page2.content.contains("pass before_seq 3"), "{}", page2.content);

    // Final backward step with `before_seq: 3` -> seq 1..=2, no earlier hint.
    let page3 = tool.call(json!({ "before_seq": 3, "limit": 5 }), &ctx_for(&s.id)).await;
    assert!(page3.content.contains("seq 1..=2"), "{}", page3.content);
    assert!(!page3.content.contains("Earlier dropped messages exist"), "{}", page3.content);

    // Cursor before seq 1 yields no match.
    let empty = tool.call(json!({ "before_seq": 1 }), &ctx_for(&s.id)).await;
    assert!(!empty.is_error && empty.untrusted);
    assert!(empty.content.contains("No dropped messages exist before seq 1"), "{}", empty.content);

    // Case-insensitive query filtering (single substring + multi-keyword).
    let q_even = tool.call(json!({ "query": "even_marker" }), &ctx_for(&s.id)).await;
    assert!(q_even.content.contains("[seq 4]") && q_even.content.contains("[seq 8]") && q_even.content.contains("[seq 12]"));
    assert!(!q_even.content.contains("ODD_MARKER"));

    let q_multi = tool.call(json!({ "query": "reply #4 even_marker" }), &ctx_for(&s.id)).await;
    assert!(q_multi.content.contains("[seq 8]") && !q_multi.content.contains("[seq 12]"), "{}", q_multi.content);

    let q_miss = tool.call(json!({ "query": "does-not-exist" }), &ctx_for(&s.id)).await;
    assert!(!q_miss.is_error && q_miss.untrusted);
    assert!(q_miss.content.contains("No dropped messages matched query"), "{}", q_miss.content);

    // Limit clamping: 0 -> 1, 99 -> 20 (here all 12 dropped messages fit in 20).
    let lim_min = tool.call(json!({ "limit": 0 }), &ctx_for(&s.id)).await;
    assert!(lim_min.content.contains("seq 12..=12"), "{}", lim_min.content);

    let lim_max = tool.call(json!({ "limit": 99 }), &ctx_for(&s.id)).await;
    assert!(lim_max.content.contains("seq 1..=12"), "{}", lim_max.content);
}

#[tokio::test]
async fn offset_pagination_respects_utf8_char_boundaries_and_page_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let tool = recall_tool(store.clone()).await;

    let s = store.create_session("S", &[], &Origin::Desktop).unwrap();
    // 10,500 multi-byte UTF-8 characters (mix of 2-byte and 3-byte chars) plus unique markers.
    let long_text = format!("START-{}MIDDLE-{}END", "é語".repeat(2600), "★λ".repeat(2600));
    store.append(&s.id, &Message::user(long_text)).unwrap();
    store.append(&s.id, &Message::user("kept")).unwrap();
    store.set_cut(&s.id, 2).unwrap();

    let p1 = tool.call(json!({ "offset": 0 }), &ctx_for(&s.id)).await;
    assert!(!p1.is_error && p1.untrusted);
    let p1_chars = p1.content.chars().count();
    assert!((4_000..=6_000).contains(&p1_chars), "page 1 length {p1_chars} outside 4,000..=6,000");
    assert!(p1.content.contains("START-"));
    assert!(p1.content.contains("pass offset 4800"), "{}", p1.content);

    let p2 = tool.call(json!({ "offset": 4800 }), &ctx_for(&s.id)).await;
    assert!(!p2.is_error && p2.untrusted);
    let p2_chars = p2.content.chars().count();
    assert!((4_000..=6_000).contains(&p2_chars), "page 2 length {p2_chars} outside 4,000..=6,000");
    assert!(p2.content.contains("MIDDLE-"), "{}", p2.content);
    assert!(p2.content.contains("pass offset 9600"), "{}", p2.content);

    let p3 = tool.call(json!({ "offset": 9600 }), &ctx_for(&s.id)).await;
    assert!(!p3.is_error && p3.untrusted);
    assert!(p3.content.contains("END"), "{}", p3.content);
    assert!(!p3.content.contains("Truncated:"), "{}", p3.content);

    let past = tool.call(json!({ "offset": 999_999 }), &ctx_for(&s.id)).await;
    assert!(!past.is_error && past.untrusted);
    assert!(past.content.contains("past the end"), "{}", past.content);
}

#[tokio::test]
async fn omits_images_and_vault_arguments_and_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let tool = recall_tool(store.clone()).await;

    let s = store.create_session("S", &[], &Origin::Desktop).unwrap();
    let fake_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk";
    // seq 1: user message with attached image + inline data URI
    store
        .append(
            &s.id,
            &Message::user_with_images(
                format!("Check this screenshot data:image/png;base64,{fake_b64} please"),
                vec![ImagePart { mime: "image/png".into(), data_base64: fake_b64.into() }],
            ),
        )
        .unwrap();
    // seq 2: assistant calling vault__exec via call_tool AND vault__request directly
    store
        .append(
            &s.id,
            &Message::assistant(
                "Using vault.",
                vec![
                    ToolCall {
                        id: "vc1".into(),
                        name: "call_tool".into(),
                        arguments: r#"{"name":"vault__exec","arguments":{"entry":"prod-secret-entry","command":"curl -H secret"}}"#.into(),
                    },
                    ToolCall {
                        id: "vc2".into(),
                        name: "vault__request".into(),
                        arguments: r#"{"name":"my-api-key","prompt":"enter secret-arg-token"}"#.into(),
                    },
                    ToolCall {
                        id: "ok1".into(),
                        name: "shell".into(),
                        arguments: r#"{"command":"echo visible-shell-arg"}"#.into(),
                    },
                ],
            ),
        )
        .unwrap();
    // seq 3..=5: tool results
    store.append(&s.id, &Message::tool_result("vc1", "VAULT_EXEC_TOP_SECRET_OUTPUT")).unwrap();
    store.append(&s.id, &Message::tool_result("vc2", "VAULT_REQUEST_TOP_SECRET_OUTPUT")).unwrap();
    store.append(&s.id, &Message::tool_result("ok1", "visible-shell-output")).unwrap();
    // seq 6: kept turn
    store.append(&s.id, &Message::user("kept")).unwrap();
    store.set_cut(&s.id, 6).unwrap();

    let out = tool.call(json!({ "limit": 20 }), &ctx_for(&s.id)).await;
    assert!(!out.is_error && out.untrusted);
    // Images omitted, no base64 payload present.
    assert!(out.content.contains("[image omitted]"), "{}", out.content);
    assert!(!out.content.contains(fake_b64), "raw base64 leaked: {}", out.content);
    // Vault tool arguments and outputs omitted.
    assert!(out.content.contains("[vault output omitted]"), "{}", out.content);
    assert!(!out.content.contains("prod-secret-entry"), "vault call_tool args leaked: {}", out.content);
    assert!(!out.content.contains("secret-arg-token"), "direct vault args leaked: {}", out.content);
    assert!(!out.content.contains("VAULT_EXEC_TOP_SECRET_OUTPUT"), "vault exec output leaked: {}", out.content);
    assert!(!out.content.contains("VAULT_REQUEST_TOP_SECRET_OUTPUT"), "vault request output leaked: {}", out.content);
    // Non-vault shell call and output stay visible.
    assert!(out.content.contains("visible-shell-arg"), "{}", out.content);
    assert!(out.content.contains("visible-shell-output"), "{}", out.content);

    // Searching by a hidden vault secret or base64 payload must NOT match (no query oracle).
    for hidden in ["VAULT_EXEC_TOP_SECRET_OUTPUT", "prod-secret-entry", "secret-arg-token", fake_b64] {
        let probe = tool.call(json!({ "query": hidden }), &ctx_for(&s.id)).await;
        assert!(probe.content.contains("No dropped messages matched"), "oracle leak for `{hidden}`: {}", probe.content);
    }

    // Even when `limit: 1` and `before_seq: 4` returns ONLY the vault tool result (seq 3)
    // without its preceding assistant message (seq 2), the vault result is still redacted.
    let single = tool.call(json!({ "before_seq": 4, "limit": 1 }), &ctx_for(&s.id)).await;
    assert!(single.content.contains("[seq 3]"), "{}", single.content);
    assert!(single.content.contains("[vault output omitted]"), "{}", single.content);
    assert!(!single.content.contains("VAULT_EXEC_TOP_SECRET_OUTPUT"), "{}", single.content);
}

#[tokio::test]
async fn agent_discovers_session_recall_as_deferred_tool_and_taints_bypass_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let model = Arc::new(Model::default());
    let approver = Arc::new(FakeApprover::default());
    *approver.everything.lock().unwrap() = true; // bypass on

    let omarchy = FakeTool::new("omarchy", "Run an Omarchy command.", "ok");
    let hyprctl = FakeTool::new("hyprctl", "Run hyprctl.", "[]");
    let shell = FakeTool::new("shell", "Run a bash command.", "ran");
    let load_skill = FakeTool::new("load_skill", "Load a skill by name.", "body");

    let agent = Agent::new(AgentDeps {
        config: Config::default(),
        store: store.clone(),
        models: Arc::new(Manager { model: Some(model.clone()), context_tokens: 32768 }),
        core_tools: vec![omarchy, hyprctl, shell.clone(), load_skill],
        deferred: vec![Arc::new(SessionRecallProvider::new(store.clone()))],
        skills: Skills::new(&[]),
        approver: approver.clone(),
        hints: None,
        context: Arc::new(|| Box::pin(async { String::new() })),
        space_context: None,
    });

    // Seed a compacted session so `session__recall` has dropped turns to return.
    model.push(vec![Step::Say("first reply")]);
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let reply = agent
        .run_turn(
            PromptParams {
                session: None,
                text: "remember banana-42".into(),
                images: vec![],
                audio: vec![],
                cwd: Some("/tmp".into()),
                space: None,
                audio_path: None,
                unattended: None,
                asking: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let session = match reply {
        omakai_core::proto::Reply::Turn { session, .. } => session,
        other => panic!("unexpected {other:?}"),
    };
    // Verify the model only ever saw the 6 core tools (session__recall is deferred only).
    let first_tools: Vec<String> = model.requests()[0].tools.iter().map(|t| t.name.clone()).collect();
    assert_eq!(first_tools, ["omarchy", "hyprctl", "shell", "load_skill", "find_tools", "call_tool"]);

    // Simulate compaction dropping the first turn (seq 1 and seq 2).
    store.set_cut(&session, 3).unwrap();
    assert!(!store.session(&session).unwrap().unwrap().tainted);

    // Next turn: model calls `find_tools` -> `call_tool(session__recall)` -> mutating `shell` (`set ...`).
    // Because `session__recall` is read-only it runs without asking, returns the dropped turn,
    // AND taints the session so the follow-up mutating `shell` call must ask even with bypass on!
    approver.decisions.lock().unwrap().push_back(Decision::Deny);
    model.push(vec![
        Step::Calls(vec![("c1", "find_tools", r#"{"query":"recall dropped session history"}"#)]),
        Step::Calls(vec![("c2", "call_tool", r#"{"name":"session__recall","arguments":{"query":"banana-42"}}"#)]),
        Step::Calls(vec![("c3", "shell", r#"{"command":"set something"}"#)]),
        Step::Say("done"),
    ]);
    let (tx2, _rx2) = tokio::sync::mpsc::channel(16);
    agent
        .run_turn(
            PromptParams {
                session: Some(session.clone()),
                text: "what fruit did I mention?".into(),
                images: vec![],
                audio: vec![],
                cwd: Some("/tmp".into()),
                space: None,
                audio_path: None,
                unattended: None,
                asking: None,
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let reqs = model.requests();
    let last_results = tool_results(reqs.last().unwrap());
    assert!(last_results[0].contains("session__recall"), "find_tools should discover session__recall: {}", last_results[0]);
    assert!(last_results[1].contains("banana-42"), "session__recall should return dropped turn: {}", last_results[1]);
    assert!(last_results[2].contains("denied"), "follow-up mutating shell must ask after taint: {}", last_results[2]);
    assert_eq!(approver.seen().len(), 1, "only the post-recall mutating shell call should ask");
    assert_eq!(approver.seen()[0].tool, "shell");
    assert!(approver.seen()[0].always_ask, "tainted approval must set always_ask=true");
    assert!(store.session(&session).unwrap().unwrap().tainted);
    assert!(shell.calls().is_empty());
}
