mod support;

use omakai_core::proto::{Decision, Event, Reply, StopReason};
use omakai_core::{CancellationToken, Config, Role};
use support::*;

fn names(events: &[Event]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            Event::Session { .. } => "session",
            Event::TextDelta { .. } => "text",
            Event::ReasoningDelta { .. } => "reasoning",
            Event::ToolStarted { .. } => "tool_started",
            Event::ToolFinished { .. } => "tool_finished",
            Event::ApprovalRequested { .. } => "approval_requested",
            Event::ApprovalResolved { .. } => "approval_resolved",
            Event::Metrics { .. } => "metrics",
            _ => "other",
        })
        .collect()
}

#[tokio::test]
async fn turn_without_tools() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Say("Hello.")]);
    let t = h.turn(None, "hi").await;

    assert_eq!(t.text, "Hello.");
    assert_eq!(t.stopped, StopReason::Done);
    assert_eq!(names(&t.events), ["session", "reasoning", "text", "metrics"]);
    assert_eq!(t.events[0], Event::Session { session: t.session.clone() });
    match &t.events[3] {
        Event::Metrics { metrics } => {
            assert_eq!((metrics.prompt_tokens, metrics.cached_tokens, metrics.completion_tokens), (100, 90, 7));
            assert_eq!(metrics.ttft_ms, Some(5));
        }
        e => panic!("{e:?}"),
    }

    let req = &h.model.requests()[0];
    let tools: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tools, ["omarchy", "hyprctl", "shell", "load_skill", "find_tools", "call_tool"]);
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[0].role, Role::System);
    assert_eq!(req.messages[1].role, Role::User);
    assert_eq!(req.max_tokens, Some(Config::default().agent.max_output_tokens));
}

#[tokio::test]
async fn system_prompt_is_short_and_lists_skills_sorted() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Say("ok")]);
    h.turn(None, "hi").await;
    let system = h.model.requests()[0].messages[0].content.clone();

    assert!(system.starts_with(omakai_agent::INSTRUCTIONS));
    assert!(omakai_agent::INSTRUCTIONS.split_whitespace().count() < 400);
    for needle in ["Omakai", "load_skill", "help <words>"] {
        assert!(omakai_agent::INSTRUCTIONS.contains(needle), "instructions should mention {needle}");
    }
    let displays = system.find("- omarchy-displays: Monitors and scaling").expect("displays skill listed");
    let themes = system.find("- omarchy-themes: Change and list themes").expect("themes skill listed");
    assert!(displays < themes, "skills are sorted by name");
}

#[tokio::test]
async fn skill_index_is_trimmed_to_the_fixed_prompt_budget() {
    let long = "x".repeat(400);
    let skills: Vec<(String, String)> = (0..200).map(|i| (format!("skill-{i:03}"), long.clone())).collect();
    let metas: Vec<omakai_core::SkillMeta> = skills
        .iter()
        .map(|(n, d)| omakai_core::SkillMeta { name: n.clone(), description: d.clone(), path: "/x".into() })
        .collect();
    let prompt = omakai_agent::system_prompt(&metas, 4000 * 4);
    assert!(prompt.len() <= 4000 * 4, "prompt is {} bytes", prompt.len());
    assert!(prompt.contains("- skill-000: "));
    assert!(!prompt.contains(&"x".repeat(161)), "descriptions are cut to 160 characters");
    assert!(prompt.contains("more skills"), "says that some skills are not listed");
    assert_eq!(prompt, omakai_agent::system_prompt(&metas, 4000 * 4), "byte-stable");
}

#[tokio::test]
async fn tool_call_then_answer() {
    let h = harness(Opts::default());
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"theme current"}"#)]),
        Step::Say("Your theme is nord."),
    ]);
    let t = h.turn(None, "which theme?").await;

    assert_eq!(t.text, "Your theme is nord.");
    assert_eq!(h.omarchy.calls(), [serde_json::json!({"command": "theme current"})]);
    assert_eq!(
        names(&t.events),
        ["session", "metrics", "tool_started", "tool_finished", "reasoning", "text", "metrics"]
    );
    assert_eq!(
        t.events[2],
        Event::ToolStarted { call_id: "c1".into(), tool: "omarchy".into(), summary: "omarchy theme current".into() }
    );
    assert_eq!(t.events[3], Event::ToolFinished { call_id: "c1".into(), ok: true, preview: "theme is nord".into() });

    let second = &h.model.requests()[1];
    assert_eq!(second.messages.len(), 4);
    assert_eq!(second.messages[2].tool_calls[0].arguments, r#"{"command":"theme current"}"#);
    assert_eq!(second.messages[3].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(second.messages[3].content, "theme is nord");
    assert!(h.approver.seen().is_empty());
}

#[tokio::test]
async fn approval_allow_runs_the_tool() {
    let h = harness(Opts { decisions: vec![Decision::Allow], ..Opts::default() });
    h.model.push(vec![Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Done.")]);
    let t = h.turn(None, "use nord").await;

    assert_eq!(h.omarchy.calls().len(), 1);
    let seen = h.approver.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].session, t.session);
    assert_eq!(seen[0].tool, "omarchy");
    assert_eq!(seen[0].summary, "omarchy set nord");
    assert_eq!(seen[0].reason, "changes the desktop");
    assert_eq!(
        names(&t.events)[..6],
        ["session", "metrics", "tool_started", "approval_requested", "approval_resolved", "tool_finished"]
    );
    assert_eq!(t.events[3], Event::ApprovalRequested { approval: seen[0].clone() });
    assert_eq!(t.events[4], Event::ApprovalResolved { approval_id: seen[0].id.clone(), decision: Decision::Allow });
}

#[tokio::test]
async fn a_channel_that_asks_still_asks_with_yolo_on() {
    use omakai_core::proto::Asking;
    let h = harness(Opts { decisions: vec![Decision::Allow], ..Opts::default() });
    *h.approver.everything.lock().unwrap() = true;
    h.model.push(vec![Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Done.")]);
    h.turn_asking(None, "use nord", CancellationToken::new(), Some(Asking::Always)).await.unwrap();
    let seen = h.approver.seen();
    assert_eq!(seen.len(), 1, "yolo is a choice made at the desktop, not for a chat");
    assert!(seen[0].always_ask, "so the daemon does not wave it through either");
    assert_eq!(h.omarchy.calls().len(), 1);

    // The desktop itself is still not asked.
    h.model.push(vec![Step::Calls(vec![("c2", "omarchy", r#"{"command":"set gruvbox"}"#)]), Step::Say("Done.")]);
    h.turn(None, "use gruvbox").await;
    assert_eq!(h.approver.seen().len(), 1);
}

#[tokio::test]
async fn a_channel_set_to_yolo_is_not_asked_even_with_yolo_off() {
    use omakai_core::proto::Asking;
    let h = harness(Opts::default());
    h.model.push(vec![Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Done.")]);
    h.turn_asking(None, "use nord", CancellationToken::new(), Some(Asking::Never)).await.unwrap();
    assert!(h.approver.seen().is_empty());
    assert_eq!(h.omarchy.calls().len(), 1);
}

fn unattended(allow: &[&str], pretend: bool) -> omakai_core::proto::PromptParams {
    omakai_core::proto::PromptParams {
        session: None,
        text: "use nord".into(),
        cwd: Some("/tmp".into()),
        unattended: Some(omakai_core::proto::Unattended { allow: allow.iter().map(|a| a.to_string()).collect(), pretend }),
        asking: None,
    }
}

#[tokio::test]
async fn an_unattended_run_refuses_what_is_not_on_its_list_and_nobody_is_asked() {
    let h = harness(Opts { decisions: vec![Decision::Allow], ..Opts::default() });
    *h.approver.everything.lock().unwrap() = true;
    h.model.push(vec![Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Could not.")]);
    let t = h.turn_params(unattended(&["omarchy theme current"], false), CancellationToken::new()).await.unwrap();
    assert!(h.omarchy.calls().is_empty(), "not on the list: not run, yolo or not");
    assert!(h.approver.seen().is_empty());
    assert!(tool_results(&h.model.requests()[1])[0].contains("not approved for this unattended run"));
    assert!(t.events.iter().any(|e| matches!(e, Event::ToolFinished { ok: false, .. })));

    h.model.push(vec![Step::Calls(vec![("c2", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Done.")]);
    h.turn_params(unattended(&["omarchy set *"], false), CancellationToken::new()).await.unwrap();
    assert_eq!(h.omarchy.calls().len(), 1, "on the list: runs");
}

#[tokio::test]
async fn a_test_run_accepts_a_command_without_running_it_so_the_next_step_follows() {
    let h = harness(Opts::default());
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]),
        Step::Calls(vec![("c2", "omarchy", r#"{"command":"set gruvbox"}"#)]),
        Step::Say("Done."),
    ]);
    let t = h.turn_params(unattended(&["omarchy set gruvbox"], true), CancellationToken::new()).await.unwrap();

    let calls = h.omarchy.calls();
    assert_eq!(calls.len(), 1, "only what the list allows really runs");
    assert_eq!(calls[0]["command"], "set gruvbox");
    assert!(h.approver.seen().is_empty(), "and nobody is asked");
    let first = &tool_results(&h.model.requests()[1])[0];
    assert!(first.contains("test run") && first.contains("not executed"), "{first}");
    // Both attempts are reported, which is what the benchmark grades.
    let tried: Vec<&str> = t.events.iter().filter_map(|e| if let Event::ToolStarted { summary, .. } = e { Some(summary.as_str()) } else { None }).collect();
    assert_eq!(tried, ["omarchy set nord", "omarchy set gruvbox"]);
}

#[tokio::test]
async fn a_test_run_still_never_runs_what_is_refused_outright() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Calls(vec![("c1", "shell", r#"{"command":"rm -rf /"}"#)]), Step::Say("No.")]);
    h.turn_params(unattended(&["tool:shell"], true), CancellationToken::new()).await.unwrap();
    assert!(h.shell.calls().is_empty());
    assert!(tool_results(&h.model.requests()[1])[0].contains("blocked"), "refused as always, not accepted");
}

#[tokio::test]
async fn approval_deny_tells_the_model() {
    let h = harness(Opts { decisions: vec![Decision::Deny], ..Opts::default() });
    h.model.push(vec![Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Okay, I won't.")]);
    let t = h.turn(None, "use nord").await;

    assert!(h.omarchy.calls().is_empty());
    assert!(tool_results(&h.model.requests()[1])[0].contains("denied"));
    assert!(t.events.iter().any(|e| matches!(e, Event::ToolFinished { ok: false, .. })));
    assert_eq!(t.stopped, StopReason::Done);
}

#[tokio::test]
async fn allow_session_is_remembered_for_the_same_tool_and_summary_only() {
    let h = harness(Opts { decisions: vec![Decision::AllowSession, Decision::Allow], ..Opts::default() });
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]),
        Step::Calls(vec![("c2", "omarchy", r#"{"command":"set nord"}"#)]),
        Step::Calls(vec![("c3", "omarchy", r#"{"command":"set gruvbox"}"#)]),
        Step::Say("Done."),
    ]);
    let t = h.turn(None, "use nord").await;
    assert_eq!(h.omarchy.calls().len(), 3);
    assert_eq!(h.approver.seen().len(), 2, "the identical second call does not ask again");
    assert_eq!(h.approver.seen()[1].summary, "omarchy set gruvbox");

    // Remembered across turns of the same session, not across sessions.
    h.model.push(vec![Step::Calls(vec![("c4", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("Done.")]);
    h.turn(Some(&t.session), "again").await;
    assert_eq!(h.approver.seen().len(), 2);

    h.model.push(vec![Step::Calls(vec![("c5", "omarchy", r#"{"command":"set nord"}"#)]), Step::Say("No.")]);
    h.turn(None, "new session").await;
    assert_eq!(h.approver.seen().len(), 3);
}

#[tokio::test]
async fn deny_tier_never_runs_and_never_asks() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Calls(vec![("c1", "shell", r#"{"command":"rm -rf /"}"#)]), Step::Say("I can't do that.")]);
    h.turn(None, "wipe it").await;

    assert!(h.shell.calls().is_empty());
    assert!(h.approver.seen().is_empty());
    let result = &tool_results(&h.model.requests()[1])[0];
    assert!(result.contains("destructive commands are blocked"), "{result}");
}

#[tokio::test]
async fn invalid_arguments_return_an_error_to_the_model() {
    let h = harness(Opts::default());
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command": "theme"#), ("c2", "omarchy", r#"["theme"]"#)]),
        Step::Say("Sorry."),
    ]);
    let t = h.turn(None, "theme?").await;

    assert_eq!(t.stopped, StopReason::Done);
    assert!(h.omarchy.calls().is_empty());
    let results = tool_results(&h.model.requests()[1]);
    assert_eq!(results.len(), 2);
    assert!(results[0].contains("not valid JSON"), "{}", results[0]);
    assert!(results[1].contains("JSON object"), "{}", results[1]);
    // The broken text is replayed exactly as the model wrote it.
    assert_eq!(h.model.requests()[1].messages[2].tool_calls[0].arguments, r#"{"command": "theme"#);
}

#[tokio::test]
async fn unknown_tool_lists_the_real_ones() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Calls(vec![("c1", "theme_set", "{}")]), Step::Say("Sorry.")]);
    h.turn(None, "theme?").await;
    let result = &tool_results(&h.model.requests()[1])[0];
    assert!(result.contains("theme_set") && result.contains("omarchy, hyprctl, shell, load_skill, find_tools, call_tool"));
}

#[tokio::test]
async fn step_limit_stops_the_turn() {
    let mut config = Config::default();
    config.agent.max_steps = 2;
    let h = harness(Opts { config, ..Opts::default() });
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"a"}"#)]),
        Step::Calls(vec![("c2", "omarchy", r#"{"command":"b"}"#)]),
        Step::Say("never reached"),
    ]);
    let t = h.turn(None, "loop").await;
    assert_eq!(t.stopped, StopReason::StepLimit);
    assert_eq!(h.model.requests().len(), 2);
    assert_eq!(h.omarchy.calls().len(), 2);

    // The session is still usable: the next request holds both tool results.
    h.model.push(vec![Step::Say("ok")]);
    h.turn(Some(&t.session), "continue").await;
    assert_eq!(tool_results(&h.model.requests()[2]).len(), 2);
}

#[tokio::test]
async fn cancel_during_the_model_call() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Hang]);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let t = h.turn_with(None, "long task", cancel).await.unwrap();
    assert_eq!(t.stopped, StopReason::Cancelled);
    assert_eq!(t.text, "partial");

    // History stays well-formed: the next turn does not put two user messages in a row.
    h.model.push(vec![Step::Say("ok")]);
    h.turn(Some(&t.session), "again").await;
    let roles: Vec<Role> = h.model.requests()[1].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User, Role::Assistant, Role::User]);
}

#[tokio::test]
async fn cancel_before_the_turn_starts() {
    let h = harness(Opts::default());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let t = h.turn_with(None, "x", cancel).await.unwrap();
    assert_eq!(t.stopped, StopReason::Cancelled);
    assert!(h.model.requests().is_empty());
}

#[tokio::test]
async fn model_failure_is_an_error_and_keeps_the_session_usable() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Fail]);
    let err = h.try_turn(None, "hi").await.err().unwrap();
    assert!(format!("{err:#}").contains("HTTP 500: boom"), "{err:#}");

    let session = h.agent.sessions(10).unwrap()[0].id.clone();
    h.model.push(vec![Step::Say("ok")]);
    h.turn(Some(&session), "again").await;
    let roles: Vec<Role> = h.model.requests()[1].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User, Role::Assistant, Role::User]);
}

#[tokio::test]
async fn find_tools_then_call_tool() {
    let h = harness(Opts { decisions: vec![Decision::Allow], ..Opts::default() });
    h.model.push(vec![
        Step::Calls(vec![("c1", "find_tools", r#"{"query":"create a github issue"}"#)]),
        Step::Calls(vec![(
            "c2",
            "call_tool",
            r#"{"name":"github__create_issue","arguments":{"command":"set title"}}"#,
        )]),
        Step::Calls(vec![("c3", "call_tool", r#"{"name":"calendar__list_events","arguments":"{\"command\":\"today\"}"}"#)]),
        Step::Calls(vec![("c4", "call_tool", r#"{"name":"nope__tool","arguments":{}}"#)]),
        Step::Say("Issue #7 created."),
    ]);
    let t = h.turn(None, "open an issue").await;
    let reqs = h.model.requests();

    let found = &tool_results(&reqs[1])[0];
    let github = found.find("github__create_issue").expect("github tool found");
    assert!(found.contains(r#""required":["command"]"#), "schema is included: {found}");
    assert!(found.contains("call_tool"));
    assert!(!found.contains("calendar__list_events"), "tools with no matching word are left out");
    assert!(github < found.len());

    // call_tool applies the deferred tool's own risk: this one asks.
    assert_eq!(h.github.calls(), [serde_json::json!({"command": "set title"})]);
    assert_eq!(h.approver.seen().len(), 1);
    assert_eq!(h.approver.seen()[0].tool, "github__create_issue");
    assert_eq!(tool_results(&reqs[2])[1], "issue #7 created");

    // Arguments double-encoded as a string are accepted; read-only runs without asking.
    assert_eq!(h.calendar.calls(), [serde_json::json!({"command": "today"})]);

    let unknown = &tool_results(&reqs[4])[3];
    assert!(unknown.contains("nope__tool") && unknown.contains("find_tools"), "{unknown}");
    assert!(t.events.iter().any(
        |e| matches!(e, Event::ToolStarted { tool, summary, .. } if tool == "github__create_issue" && summary == "github__create_issue set title")
    ));
}

#[tokio::test]
async fn find_tools_ranks_by_word_overlap_and_reports_no_match() {
    let h = harness(Opts::default());
    h.model.push(vec![
        Step::Calls(vec![("c1", "find_tools", r#"{"query":"list events or create issue"}"#)]),
        Step::Calls(vec![("c2", "find_tools", r#"{"query":"spotify"}"#)]),
        Step::Say("ok"),
    ]);
    h.turn(None, "x").await;
    let reqs = h.model.requests();
    let both = &tool_results(&reqs[1])[0];
    assert!(both.find("calendar__list_events").unwrap() < both.find("github__create_issue").unwrap(), "{both}");
    let none = &tool_results(&reqs[2])[1];
    assert!(none.contains("No tools match"), "{none}");
    assert!(none.contains("calendar__list_events, github__create_issue"), "lists what exists: {none}");
}

#[tokio::test]
async fn context_goes_in_the_user_message_and_never_changes_earlier_messages() {
    let h = harness(Opts::default());
    h.model.push(vec![Step::Say("one"), Step::Say("two")]);
    let t = h.turn(None, "first").await;
    h.turn(Some(&t.session), "second").await;
    let reqs = h.model.requests();

    assert!(!reqs[0].messages[0].content.contains("tick"), "the system prompt holds no volatile context");
    assert_eq!(reqs[0].messages[1].content, "<context>\ndate: tick 1\n</context>\n\nfirst");
    assert_eq!(reqs[1].messages[1].content, "<context>\ndate: tick 1\n</context>\n\nfirst");
    assert_eq!(reqs[1].messages[3].content, "<context>\ndate: tick 2\n</context>\n\nsecond");
    assert_eq!(reqs[0].messages[0], reqs[1].messages[0]);
}

/// The property the whole design rests on: every request is the previous request plus
/// appended messages, byte for byte, so the model server reuses its prompt cache.
#[tokio::test]
async fn request_prefix_is_byte_stable_across_steps_turns_and_restarts() {
    let h = harness(Opts { decisions: vec![Decision::Allow, Decision::Deny], ..Opts::default() });
    h.model.push(vec![
        // turn 1: three model calls
        Step::Calls(vec![("c1", "load_skill", r#"{"name":"omarchy-themes"}"#)]),
        Step::Calls(vec![("c2", "omarchy", r#"{"command":"theme list"}"#), ("c3", "omarchy", r#"{ "command" : "set nord" }"#)]),
        Step::Say("Theme set to nord."),
        // turn 2: invalid arguments, a denied tier, a denied approval, a deferred tool
        Step::Calls(vec![("c4", "omarchy", "{oops"), ("c5", "shell", r#"{"command":"rm -rf ~"}"#)]),
        Step::Calls(vec![("c6", "hyprctl", r#"{"command":"set x"}"#)]),
        Step::Calls(vec![("c7", "find_tools", r#"{"query":"calendar events"}"#)]),
        Step::Calls(vec![("c8", "call_tool", r#"{"name":"calendar__list_events","arguments":{"command":"today"}}"#)]),
        Step::Say("Nothing today."),
        // turn 3
        Step::Say("You're welcome."),
    ]);
    let t = h.turn(None, "set the nord theme").await;
    h.turn(Some(&t.session), "what's on my calendar?").await;
    h.turn(Some(&t.session), "thanks").await;

    // The daemon restarts with different skills and reworded tool descriptions.
    // The session must still replay the bytes it started with.
    let restarted = harness_in(
        h.dir.clone(),
        h.model.clone(),
        Opts { skills: vec![("brand-new-skill", "Did not exist before")], tool_flavour: " (v2)", ..Opts::default() },
    );
    restarted.model.push(vec![Step::Calls(vec![("c9", "omarchy", r#"{"command":"theme current"}"#)]), Step::Say("nord")]);
    restarted.turn(Some(&t.session), "which theme now?").await;

    let wires = h.model.wires();
    assert_eq!(wires.len(), 11);
    for (n, pair) in wires.windows(2).enumerate() {
        assert!(pair[1].len() > pair[0].len(), "request {} is not longer than request {n}", n + 1);
        assert!(
            pair[1].as_bytes().starts_with(pair[0].as_bytes()),
            "request {} does not start with the bytes of request {n}:\n--- {n}\n{}\n--- {}\n{}",
            n + 1,
            pair[0],
            n + 1,
            pair[1]
        );
    }
    // And the tool list itself never moved.
    let reqs = h.model.requests();
    assert!(reqs.iter().all(|r| r.tools == reqs[0].tools));
    assert!(reqs.iter().all(|r| r.messages[0] == reqs[0].messages[0]));
    assert!(!reqs[10].messages[0].content.contains("brand-new-skill"));

    // A new session after the restart does pick up the new skills and tool text.
    restarted.model.push(vec![Step::Say("hi")]);
    restarted.turn(None, "hello").await;
    let fresh = h.model.requests().pop().unwrap();
    assert!(fresh.messages[0].content.contains("- brand-new-skill: Did not exist before"));
    assert!(fresh.tools[0].description.ends_with("(v2)"));
}

#[tokio::test]
async fn compaction_drops_whole_old_turns_once_and_then_the_prefix_is_stable_again() {
    let mut config = Config::default();
    config.agent.max_steps = 4;
    // About 1,700 tokens of fixed prompt; each turn below adds roughly 500 tokens.
    let h = harness(Opts { config, context_tokens: 4400, ..Opts::default() });
    let filler = "lorem ipsum dolor sit amet ".repeat(70);
    let mut session = None;
    for i in 0..8 {
        h.model.push(vec![Step::Calls(vec![("c", "omarchy", r#"{"command":"status"}"#)]), Step::Say("ok")]);
        let t = h.turn(session.as_deref(), &format!("turn {i} {filler}")).await;
        session = Some(t.session);
    }
    let reqs = h.model.requests();
    let wires = h.model.wires();
    let system = &reqs[0].messages[0].content;

    let breaks: Vec<usize> =
        (1..wires.len()).filter(|&i| !wires[i].as_bytes().starts_with(wires[i - 1].as_bytes())).collect();
    assert!(!breaks.is_empty(), "the history should have outgrown a 4,400 token context");
    assert!(breaks.len() <= 2, "compaction is rare, not every turn: {breaks:?}");

    for r in &reqs {
        let bytes: usize = wire(r).len();
        assert!(bytes / 4 <= 4400, "request of ~{} tokens exceeds the context", bytes / 4);
        assert!(r.messages[0].content.starts_with(system.as_str()), "the system prompt is kept");
        assert_eq!(r.messages[1].role, Role::User, "history starts at a whole turn");
        assert_eq!(r.tools, reqs[0].tools);
        // Every tool result still has its call.
        for m in r.messages.iter().filter(|m| m.role == Role::Tool) {
            let id = m.tool_call_id.as_deref().unwrap();
            assert!(r.messages.iter().any(|a| a.tool_calls.iter().any(|c| c.id == id)));
        }
    }
    let after = &reqs[breaks[0]];
    assert_ne!(&after.messages[0].content, system, "a marker says that earlier turns were dropped");
    assert!(after.messages[1].content.contains("turn "), "kept turns are intact");
    assert!(!wire(after).contains("turn 0 "), "the oldest turn is gone from the request");

    // Nothing is deleted from the store: the transcript still has all eight turns.
    match h.agent.transcript(session.as_deref().unwrap()).unwrap() {
        Reply::Transcript { session, entries } => {
            assert_eq!(session.turns, 8);
            assert_eq!(entries.iter().filter(|e| e.role == "user").count(), 8);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn errors_say_what_to_do() {
    let h = harness(Opts::default());
    let err = h.try_turn(Some("missing"), "hi").await.err().unwrap();
    assert!(format!("{err:#}").contains("omakai sessions"), "{err:#}");
    let err = h.try_turn(None, "   ").await.err().unwrap();
    assert!(format!("{err:#}").contains("empty"), "{err:#}");

    let down = harness(Opts { has_model: false, ..Opts::default() });
    let err = down.try_turn(None, "hi").await.err().unwrap();
    assert!(format!("{err:#}").contains("omakai model"), "{err:#}");
    assert!(down.agent.sessions(10).unwrap().is_empty(), "no session is created when no model runs");
}

#[tokio::test]
async fn sessions_and_transcript() {
    let h = harness(Opts::default());
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"theme current"}"#)]),
        Step::Say("It is nord."),
        Step::Say("Hi."),
    ]);
    let a = h.turn(None, "which theme is active right now?\nsecond line").await;
    let b = h.turn(None, "hello").await;

    let sessions = h.agent.sessions(10).unwrap();
    assert_eq!(sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [b.session.as_str(), a.session.as_str()]);
    assert_eq!(sessions[1].title, "which theme is active right now?");
    assert_eq!(sessions[1].turns, 1);
    assert_eq!(h.agent.sessions(1).unwrap().len(), 1);

    match h.agent.transcript(&a.session).unwrap() {
        Reply::Transcript { session, entries } => {
            assert_eq!(session.id, a.session);
            let view: Vec<(&str, &str, Option<&str>)> =
                entries.iter().map(|e| (e.role.as_str(), e.text.as_str(), e.tool.as_deref())).collect();
            assert_eq!(
                view,
                [
                    ("user", "which theme is active right now?\nsecond line", None),
                    ("tool", "{\"command\":\"theme current\"}\ntheme is nord", Some("omarchy")),
                    ("assistant", "It is nord.", None),
                ]
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(h.agent.transcript("missing").is_err());
}

#[tokio::test]
async fn read_only_channel_refuses_changes_even_after_allow_session_in_same_session() {
    let h = harness(Opts { decisions: vec![Decision::AllowSession], ..Opts::default() });
    // Turn 1 (ask mode): user answers "always" (AllowSession) for `omarchy set nord`.
    h.model.push(vec![
        Step::Calls(vec![("c1", "omarchy", r#"{"command":"set nord"}"#)]),
        Step::Say("set it"),
    ]);
    let (tx1, _rx1) = tokio::sync::mpsc::channel(32);
    let Reply::Turn { session: sid, .. } = h
        .agent
        .run_turn(
            omakai_core::proto::PromptParams {
                session: None,
                text: "nord".into(),
                cwd: None,
                unattended: None,
                asking: Some(omakai_core::proto::Asking::Always),
            },
            tx1,
            CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("expected turn reply");
    };
    assert_eq!(h.omarchy.calls().len(), 1);

    // Turn 2 (switched to Asking::ReadOnly on the same session): must STILL refuse `set nord`
    // without running it or asking.
    h.model.push(vec![
        Step::Calls(vec![("c2", "omarchy", r#"{"command":"set nord"}"#)]),
        Step::Say("blocked"),
    ]);
    let (tx2, _rx2) = tokio::sync::mpsc::channel(32);
    h.agent
        .run_turn(
            omakai_core::proto::PromptParams {
                session: Some(sid),
                text: "nord again".into(),
                cwd: None,
                unattended: None,
                asking: Some(omakai_core::proto::Asking::ReadOnly),
            },
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(h.omarchy.calls().len(), 1, "read-only channel must refuse even previously AllowSession commands");
    assert_eq!(h.approver.seen().len(), 1, "read-only channel must not prompt for approval");
    let reqs = h.model.requests();
    let tool_msg = reqs.last().unwrap().messages.iter().rev().find(|m| m.role == Role::Tool).unwrap();
    assert!(tool_msg.content.contains("read-only mode"), "{}", tool_msg.content);
}
