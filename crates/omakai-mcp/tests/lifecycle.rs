//! What happens around a server's tools: resources and prompts, a tool list that changes, and a
//! server that drops. Local servers are examples/mcp_test_server.rs run as a child process; the
//! remote one is a stand-in on 127.0.0.1.

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::Response;
use axum::routing::post;
use axum::Router;
use omakai_core::{CancellationToken, Config, Risk, Tool, ToolCtx, ToolProvider};
use omakai_mcp::{HostOptions, McpHost, MemoryTokenStore, ReconnectPolicy};
use omakai_proto::McpServerInfo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn server_bin() -> String {
    let exe = std::env::current_exe().unwrap();
    let bin = exe
        .ancestors()
        .map(|dir| dir.join("examples").join("mcp_test_server"))
        .find(|bin| bin.is_file())
        .unwrap_or_else(|| panic!("test server (examples/mcp_test_server) not built above {}", exe.display()));
    bin.to_str().unwrap().to_string()
}

/// Reconnect quickly, so a test does not wait out the real backoff.
fn quick(max_attempts: u32) -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(10),
        max_attempts,
        connect_timeout: Duration::from_secs(20),
        // Longer than any test: no connection here counts as having stayed up.
        stable_after: Duration::from_secs(600),
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        Self { dir, path }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// One local server. `extended` picks the one with resources, prompts and the tools that drop.
    fn server(&self, name: &str, extended: bool) -> String {
        self.server_with(name, extended, "")
    }

    /// The extended server, misbehaving as `flag` says (see examples/mcp_test_server.rs).
    fn misbehaving(&self, name: &str, flag: &str) -> String {
        self.server_with(name, true, "").replace("[\"--extended\"]", &format!("[\"--extended\", {flag:?}]"))
    }

    /// `server`, with more lines for its table in `mcp.toml`.
    fn server_with(&self, name: &str, extended: bool, more: &str) -> String {
        let args = if extended { "args = [\"--extended\"]\n" } else { "" };
        format!(
            "[servers.{name}]\ncommand = {:?}\n{args}{more}\n[servers.{name}.env]\nOMAKAI_CALL_LOG = {:?}\nOMAKAI_TEST_DOWN_FILE = {:?}\n\n",
            server_bin(),
            self.file(&format!("{name}.calls")).to_str().unwrap(),
            self.file(&format!("{name}.down")).to_str().unwrap(),
        )
    }

    /// How often the server `name` wrote `label` to its log: once per start, or per call that ran.
    fn count(&self, name: &str, label: &str) -> usize {
        let log = std::fs::read_to_string(self.file(&format!("{name}.calls"))).unwrap_or_default();
        log.lines().filter(|line| *line == label).count()
    }

    async fn start(&self, toml: &str, config: &Config, reconnect: ReconnectPolicy) -> Arc<McpHost> {
        self.start_refreshing(toml, config, reconnect, Duration::from_millis(50)).await
    }

    /// `start`, reading a changed tool list at most once per `tools_refresh_interval`.
    async fn start_refreshing(
        &self,
        toml: &str,
        config: &Config,
        reconnect: ReconnectPolicy,
        tools_refresh_interval: Duration,
    ) -> Arc<McpHost> {
        std::fs::write(&self.path, toml).unwrap();
        let options = HostOptions {
            config_path: self.path.clone(),
            tokens: Arc::new(MemoryTokenStore::new()),
            login_timeout: Duration::from_secs(5),
            reconnect,
            tools_refresh_interval,
        };
        McpHost::start_with(config, options).await.unwrap()
    }
}

fn ctx() -> ToolCtx {
    ToolCtx::new("s", Path::new("/").into(), CancellationToken::new())
}

async fn names(host: &McpHost) -> Vec<String> {
    host.tools().await.iter().map(|t| t.spec().name).collect()
}

async fn tool(host: &McpHost, name: &str) -> Arc<dyn Tool> {
    let tools = host.tools().await;
    tools.into_iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}"))
}

async fn info(host: &McpHost, name: &str) -> McpServerInfo {
    let list = host.list().await;
    list.into_iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no server {name}"))
}

/// Wait until `list` says this about the server. The deadline only ends a test that would hang.
async fn wait_for(host: &McpHost, name: &str, what: &str, wanted: impl Fn(&McpServerInfo) -> bool) -> McpServerInfo {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = info(host, name).await;
        if wanted(&now) {
            return now;
        }
        assert!(Instant::now() < deadline, "`{name}` never became {what}: {now:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn resources_and_prompts_are_deferred_tools_and_only_listing_runs_unasked() {
    let fx = Fixture::new();
    let mut config = Config::default();
    config.agent.tool_output_bytes = 500;
    let toml = format!("{}{}", fx.server("ext", true), fx.server("plain", false));
    let host = fx.start(&toml, &config, quick(3)).await;

    // Offered for the server that advertises resources and prompts, and not for the other.
    let all = names(&host).await;
    let extra = ["get_prompt", "list_prompts", "list_resources", "read_resource"];
    for name in extra {
        assert!(all.contains(&format!("ext__{name}")), "{all:?}");
        assert!(!all.contains(&format!("plain__{name}")), "{all:?}");
    }
    assert_eq!(info(&host, "plain").await.tools, 8);

    let list = tool(&host, "ext__list_resources").await;
    assert_eq!(list.risk(&json!({})).risk, Risk::ReadOnly);
    let out = list.call(json!({}), &ctx()).await;
    assert!(!out.is_error && out.untrusted, "{out:?}");
    assert!(out.content.contains("memo://welcome") && out.content.contains("Welcome note"), "{}", out.content);
    assert!(out.content.contains("memo://note/{id}"), "templates are listed too: {}", out.content);

    let read = tool(&host, "ext__read_resource").await;
    // The model picks the address, so reading asks; only the listing runs unasked.
    assert_eq!(read.risk(&json!({"uri": "memo://welcome"})).risk, Risk::Ask);
    let out = read.call(json!({"uri": "memo://welcome"}), &ctx()).await;
    assert!(!out.is_error && out.untrusted && out.content.contains("hello from resource"), "{out:?}");
    // Capped like any other MCP output, and binary content is not passed on.
    let out = read.call(json!({"uri": "memo://big"}), &ctx()).await;
    assert!(out.untrusted && out.content.len() <= 500 && out.content.contains("output cut"), "{out:?}");
    let out = read.call(json!({"uri": "memo://bin"}), &ctx()).await;
    assert!(out.untrusted && out.content.contains("base64 omitted"), "{out:?}");
    // What the model got wrong comes back as an error it can act on.
    let out = read.call(json!({}), &ctx()).await;
    assert!(out.is_error && out.untrusted && out.content.contains("`uri`"), "{out:?}");
    let out = read.call(json!({"uri": "memo://nope"}), &ctx()).await;
    assert!(out.is_error && out.untrusted && out.content.contains("memo://nope"), "{out:?}");

    let prompts = tool(&host, "ext__list_prompts").await;
    assert_eq!(prompts.risk(&json!({})).risk, Risk::ReadOnly);
    let out = prompts.call(json!({}), &ctx()).await;
    assert!(!out.is_error && out.untrusted && out.content.contains("greet (args: who*)"), "{out:?}");

    let prompt = tool(&host, "ext__get_prompt").await;
    assert_eq!(prompt.risk(&json!({"name": "greet"})).risk, Risk::Ask);
    let out = prompt.call(json!({"name": "greet", "arguments": {"who": "Omakai"}}), &ctx()).await;
    assert!(!out.is_error && out.untrusted && out.content.contains("Say hello to Omakai"), "{out:?}");
    let out = prompt.call(json!({"arguments": {}}), &ctx()).await;
    assert!(out.is_error && out.content.contains("`name`"), "{out:?}");

    // A tool the server does not mark read-only still asks.
    assert_eq!(tool(&host, "ext__mutate").await.risk(&json!({})).risk, Risk::Ask);
    host.shutdown().await;
}

#[tokio::test]
async fn overrides_apply_to_resources_prompts_and_repeating() {
    let fx = Fixture::new();
    let more = "deny = [\"read_resource\"]\nalways_ask = [\"ext__list_prompts\", \"read_and_drop_once\"]\n";
    let host = fx.start(&fx.server_with("ext", true, more), &Config::default(), quick(5)).await;

    let read = tool(&host, "ext__read_resource").await.risk(&json!({"uri": "memo://welcome"}));
    assert_eq!(read.risk, Risk::Deny);
    let prompts = tool(&host, "ext__list_prompts").await.risk(&json!({}));
    assert!(prompts.risk == Risk::Ask && prompts.always_ask, "{prompts:?}");
    assert_eq!(tool(&host, "ext__list_resources").await.risk(&json!({})).risk, Risk::ReadOnly);

    // The server calls this tool read-only, but the user wants to approve every run of it. One
    // approval is not two runs: it is not repeated when the server drops before answering.
    let asked = tool(&host, "ext__read_and_drop_once").await;
    let risk = asked.risk(&json!({}));
    assert!(risk.risk == Risk::Ask && risk.always_ask, "{risk:?}");
    let out = asked.call(json!({}), &ctx()).await;
    assert!(out.is_error && out.content.contains("may have run already"), "{out:?}");
    wait_for(&host, "ext", "connected", |s| s.state == "connected").await;
    assert_eq!(fx.count("ext", "read"), 1);

    // Overrides are still in force for tools listed after a reconnect.
    assert_eq!(tool(&host, "ext__read_resource").await.risk(&json!({"uri": "memo://welcome"})).risk, Risk::Deny);
    host.shutdown().await;
}

#[tokio::test]
async fn a_changed_tool_list_is_read_again() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("ext", true), &Config::default(), quick(3)).await;
    assert!(!names(&host).await.contains(&"ext__dynamic_ping".to_string()));
    let before = info(&host, "ext").await.tools;

    // The server adds a tool and sends `notifications/tools/list_changed`.
    let out = tool(&host, "ext__enable_dynamic").await.call(json!({}), &ctx()).await;
    assert_eq!(out.content, "enabled");

    wait_for(&host, "ext", "one tool larger", |s| s.tools == before + 1).await;
    let out = tool(&host, "ext__dynamic_ping").await.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error, out.untrusted), ("dynamic pong", false, true));
    assert_eq!(fx.count("ext", "start"), 1, "the list was read again on the same connection");
    host.shutdown().await;
}

#[tokio::test]
async fn a_server_that_keeps_announcing_changes_is_not_listed_in_a_loop() {
    let fx = Fixture::new();
    let interval = Duration::from_millis(250);
    // Every `tools/list` it answers is followed by another `tools/list_changed`.
    let host = fx.start_refreshing(&fx.misbehaving("noisy", "--noisy"), &Config::default(), quick(3), interval).await;
    assert_eq!(info(&host, "noisy").await.state, "connected");

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let listed = fx.count("noisy", "list");
    // Once to connect, once for the first notification, then once per interval: six at most
    // in this time, where a loop would have made thousands.
    assert!((2..=7).contains(&listed), "tools/list was asked {listed} times in 1.1 s");

    // It is still connected and usable, and was never restarted.
    let out = tool(&host, "noisy__echo").await.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("ok", false));
    assert_eq!(fx.count("noisy", "start"), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn a_change_announced_while_connecting_is_not_lost() {
    let fx = Fixture::new();
    // The tool is added, and announced, while the first `tools/list` is still being answered:
    // the host has no connection to apply it to yet.
    let host = fx.start(&fx.misbehaving("late", "--late-tool"), &Config::default(), quick(3)).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !names(&host).await.contains(&"late__dynamic_ping".to_string()) {
        assert!(Instant::now() < deadline, "the late tool never showed up: {:?}", names(&host).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fx.count("late", "start"), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn a_server_that_connects_and_stops_at_once_runs_into_the_limit() {
    let fx = Fixture::new();
    // It answers `initialize` and `tools/list` and then exits, every time it is started.
    let toml = fx.misbehaving("brief", "--stop-after-list");
    let started = Instant::now();
    let host = fx.start(&toml, &Config::default(), quick(3)).await;

    // Looking is what notices a stopped server, so keep looking.
    let gave_up = wait_for(&host, "brief", "given up on", |s| s.detail.as_deref().is_some_and(|d| d.contains("given up"))).await;
    assert_eq!((gave_up.state.as_str(), gave_up.tools), ("error", 0));
    let detail = gave_up.detail.as_deref().unwrap();
    assert!(detail.contains("Restart it with: omakai mcp enable brief"), "{detail}");
    assert_eq!(fx.count("brief", "start"), 4, "the first start and three attempts");
    // Each attempt waited its turn: 10, 20 and 40 ms.
    assert!(started.elapsed() >= Duration::from_millis(70), "{:?}", started.elapsed());

    // Nothing starts it again.
    for _ in 0..10 {
        assert!(names(&host).await.is_empty());
        assert_eq!(info(&host, "brief").await.state, "error");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(fx.count("brief", "start"), 4);

    // Enabling it by hand gives it its attempts back.
    host.set_enabled("brief", true).await.unwrap();
    wait_for(&host, "brief", "given up on again", |s| s.detail.as_deref().is_some_and(|d| d.contains("given up"))).await;
    assert_eq!(fx.count("brief", "start"), 8);
    host.shutdown().await;
}

#[tokio::test]
async fn a_connection_that_stayed_up_starts_the_count_again() {
    let fx = Fixture::new();
    // One attempt only, and a connection counts as having stayed up after 300 ms.
    let policy = ReconnectPolicy { stable_after: Duration::from_millis(300), ..quick(1) };
    let host = fx.start(&fx.server("test", false), &Config::default(), policy).await;

    for starts in [2, 3] {
        tokio::time::sleep(Duration::from_millis(400)).await;
        tool(&host, "test__crash").await.call(json!({}), &ctx()).await;
        wait_for(&host, "test", "started again", |_| fx.count("test", "start") == starts).await;
        wait_for(&host, "test", "connected", |s| s.state == "connected").await;
    }

    // A drop right after reconnecting is the second attempt in a row, and there is only one.
    tool(&host, "test__crash").await.call(json!({}), &ctx()).await;
    let gave_up = wait_for(&host, "test", "given up on", |s| s.detail.as_deref().is_some_and(|d| d.contains("given up"))).await;
    assert_eq!(gave_up.state, "error");
    assert_eq!(fx.count("test", "start"), 3);
    host.shutdown().await;
}

#[tokio::test]
async fn a_dropped_server_is_connected_again_in_the_background() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("test", false), &Config::default(), quick(5)).await;
    let before = tool(&host, "test__echo").await;

    let out = tool(&host, "test__crash").await.call(json!({}), &ctx()).await;
    assert_eq!(out.content, "bye");

    // Nobody enables it: seeing that it stopped is enough to start the reconnection.
    wait_for(&host, "test", "started twice", |_| fx.count("test", "start") == 2).await;
    let back = wait_for(&host, "test", "connected", |s| s.state == "connected").await;
    assert_eq!((back.tools, back.detail), (8, None));
    assert_eq!(tool(&host, "test__echo").await.call(json!({"text": "up"}), &ctx()).await.content, "up");
    // A handle from before the drop reaches the new connection.
    assert_eq!(before.call(json!({"text": "again"}), &ctx()).await.content, "again");
    assert_eq!(fx.count("test", "start"), 2);
    host.shutdown().await;
}

#[tokio::test]
async fn tools_do_not_wait_for_a_server_that_is_down() {
    let fx = Fixture::new();
    let toml = format!("{}{}", fx.server("good", false), fx.server("stuck", false));
    // A reconnect that hangs for longer than this test runs.
    let policy =
        ReconnectPolicy { connect_timeout: Duration::from_secs(600), ..quick(5) };
    let host = fx.start(&toml, &Config::default(), policy).await;
    assert_eq!(names(&host).await.len(), 16);

    // From now on `stuck` starts but never answers the handshake.
    std::fs::write(fx.file("stuck.down"), "hang").unwrap();
    tool(&host, "stuck__crash").await.call(json!({}), &ctx()).await;
    let down = wait_for(&host, "stuck", "restarted and hanging", |s| s.state == "error" && fx.count("stuck", "start") == 2).await;
    assert!(down.detail.as_deref().unwrap().contains("omakai mcp enable stuck"), "{down:?}");

    // The reconnect is in flight and will not finish. Listing tools and servers, and calling the
    // healthy server, must not wait for it. The limit is far above what a lookup takes and far
    // below the handshake budget, so only a lookup that waits on the reconnect can hit it.
    let prompt = Duration::from_secs(5);
    for _ in 0..3 {
        let tools = tokio::time::timeout(prompt, names(&host)).await.expect("tools() waited for the server that is down");
        assert_eq!(tools.len(), 8, "{tools:?}");
        assert!(tools.iter().all(|name| name.starts_with("good__")), "{tools:?}");
        tokio::time::timeout(prompt, host.list()).await.expect("list() waited for the server that is down");
    }
    let echo = tool(&host, "good__echo").await;
    let out = tokio::time::timeout(prompt, echo.call(json!({"text": "fine"}), &ctx())).await.expect("a healthy call waited");
    assert_eq!(out.content, "fine");
    assert_eq!(fx.count("stuck", "start"), 2, "one attempt at a time");

    // Stopping does not wait for the hanging attempt either.
    tokio::time::timeout(Duration::from_secs(20), host.shutdown()).await.expect("shutdown waited for the reconnect");
}

#[tokio::test]
async fn reconnecting_gives_up_after_the_limit() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("flaky", false), &Config::default(), quick(3)).await;
    let before = tool(&host, "flaky__echo").await;

    // From now on the server fails as soon as it is started.
    std::fs::write(fx.file("flaky.down"), "exit").unwrap();
    tool(&host, "flaky__crash").await.call(json!({}), &ctx()).await;

    let gave_up = wait_for(&host, "flaky", "given up on", |s| s.detail.as_deref().is_some_and(|d| d.contains("given up"))).await;
    let detail = gave_up.detail.as_deref().unwrap();
    assert_eq!((gave_up.state.as_str(), gave_up.tools), ("error", 0));
    assert!(detail.contains("in 3 tries") && detail.contains("still down"), "{detail}");
    assert!(detail.contains("Restart it with: omakai mcp enable flaky"), "{detail}");
    assert_eq!(fx.count("flaky", "start"), 4, "the first start and three attempts");

    // Nothing starts it again: not listing, not looking for tools, not an old handle.
    assert!(names(&host).await.is_empty());
    let out = before.call(json!({"text": "x"}), &ctx()).await;
    assert!(out.is_error && out.content.contains("omakai mcp enable flaky"), "{out:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(info(&host, "flaky").await.detail.as_deref(), Some(detail));
    assert_eq!(fx.count("flaky", "start"), 4);

    // Enabling it by hand is the way back, and gives it its attempts back.
    std::fs::remove_file(fx.file("flaky.down")).unwrap();
    host.set_enabled("flaky", true).await.unwrap();
    assert_eq!(info(&host, "flaky").await.state, "connected");
    tool(&host, "flaky__crash").await.call(json!({}), &ctx()).await;
    wait_for(&host, "flaky", "started again", |_| fx.count("flaky", "start") == 6).await;
    wait_for(&host, "flaky", "connected", |s| s.state == "connected").await;
    host.shutdown().await;
}

#[tokio::test]
async fn reconnecting_can_be_turned_off() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("test", false), &Config::default(), quick(0)).await;
    tool(&host, "test__crash").await.call(json!({}), &ctx()).await;
    let down = wait_for(&host, "test", "stopped", |s| s.state == "error").await;
    assert_eq!(down.detail.as_deref(), Some("the server stopped. Restart it with: omakai mcp enable test"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(names(&host).await.is_empty());
    assert_eq!(fx.count("test", "start"), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn a_read_only_call_is_repeated_after_a_drop() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("ext", true), &Config::default(), quick(5)).await;
    let read = tool(&host, "ext__read_and_drop_once").await;
    assert_eq!(read.risk(&json!({})).risk, Risk::ReadOnly);

    // The server exits before it answers the first call.
    let out = read.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error, out.untrusted), ("read-ok-2", false, true));
    assert_eq!(fx.count("ext", "read"), 2);
    assert_eq!(fx.count("ext", "start"), 2);
    assert_eq!(info(&host, "ext").await.state, "connected");
    host.shutdown().await;
}

#[tokio::test]
async fn a_call_that_may_have_run_is_not_repeated() {
    let fx = Fixture::new();
    let host = fx.start(&fx.server("ext", true), &Config::default(), quick(5)).await;
    let mutate = tool(&host, "ext__mutate_and_drop").await;
    assert_eq!(mutate.risk(&json!({})).risk, Risk::Ask);

    // The server makes its change, then exits before it answers.
    let out = mutate.call(json!({}), &ctx()).await;
    assert!(out.is_error && out.untrusted, "{out:?}");
    assert!(out.content.contains("may have run already"), "{}", out.content);
    assert!(out.content.contains("do not run it again before checking"), "{}", out.content);
    assert!(out.content.contains("omakai mcp enable ext"), "{}", out.content);

    // The server comes back on its own, and the change was still made exactly once.
    wait_for(&host, "ext", "connected", |s| s.state == "connected").await;
    assert_eq!(fx.count("ext", "start"), 2);
    assert_eq!(fx.count("ext", "mutate"), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn a_call_that_was_never_sent_runs_once_after_reconnecting() {
    let fx = Fixture::new();
    // The background attempt is an hour away, so the call below has to reconnect by itself.
    let policy =
        ReconnectPolicy { base_delay: Duration::from_secs(3600), ..quick(5) };
    let host = fx.start(&fx.server("ext", true), &Config::default(), policy).await;
    let mutate = tool(&host, "ext__mutate").await;
    assert_eq!(mutate.risk(&json!({})).risk, Risk::Ask);

    tool(&host, "ext__crash").await.call(json!({}), &ctx()).await;
    wait_for(&host, "ext", "stopped", |s| s.state == "error").await;
    assert_eq!(fx.count("ext", "mutate"), 0);

    // The connection is known to be closed, so nothing was sent on it: running the call on a new
    // connection cannot run it twice.
    let out = mutate.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("mutated-1", false));
    assert_eq!(fx.count("ext", "mutate"), 1);
    assert_eq!(fx.count("ext", "start"), 2);
    assert_eq!(info(&host, "ext").await.state, "connected");
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_sandboxed_server_is_reconnected_inside_the_sandbox() {

    let fx = Fixture::new();
    let args_log = fx.file("bwrap.args");
    // Stands in for bwrap: notes its flags, one line per start, then runs what follows `--`.
    let fake_bwrap = fx.file("fake-bwrap");
    let script = format!(
        "#!/usr/bin/env bash\nset -euo pipefail\nprintf '%s\\n' \"$*\" >> {log:?}\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then\n    shift\n    exec \"$@\"\n  fi\n  shift\ndone\nexit 2\n",
        log = args_log.to_str().unwrap()
    );
    // Written by a child process: a script written here could still be open in a
    // process another test just started, and running it then fails with "Text file busy".
    omakai_testkit::write_executable(&fake_bwrap, &script);
    // Another test starting a process at the moment the script was written keeps it open for
    // writing for an instant, and it cannot be run meanwhile. Wait until it can.
    while std::process::Command::new(&fake_bwrap).args(["--", "true"]).status().is_err() {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(&args_log).unwrap();

    let mut config = Config::default();
    config.sandbox.bwrap_binary = Some(fake_bwrap);
    let toml = format!("[servers.boxed]\ncommand = {:?}\nsandbox = true\nsandbox_no_net = true\n", server_bin());
    let host = fx.start(&toml, &config, quick(5)).await;
    assert_eq!(info(&host, "boxed").await.state, "connected");

    tool(&host, "boxed__crash").await.call(json!({}), &ctx()).await;
    wait_for(&host, "boxed", "stopped", |s| s.state == "error").await;
    wait_for(&host, "boxed", "connected", |s| s.state == "connected").await;

    let logged = std::fs::read_to_string(&args_log).unwrap();
    let starts: Vec<&str> = logged.lines().collect();
    assert_eq!(starts.len(), 2, "{logged}");
    assert_eq!(starts[0], starts[1], "the reconnect must use the same sandbox");
    assert!(starts[1].contains("--die-with-parent") && starts[1].contains("--unshare-net"), "{logged}");
    host.shutdown().await;
}

/// A remote server without a login. It counts what it is asked, and can lose the connection
/// after running a call and before answering it.
#[derive(Default)]
struct Remote {
    initialized: AtomicUsize,
    pings: AtomicUsize,
    created: AtomicUsize,
    drop_next_call: AtomicBool,
}

async fn remote_mcp(State(remote): State<Arc<Remote>>, body: Bytes) -> Response<Body> {
    let request: Value = serde_json::from_slice(&body).unwrap();
    let id = request["id"].clone();
    let result = match request["method"].as_str() {
        Some("initialize") => {
            remote.initialized.fetch_add(1, Ordering::SeqCst);
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "stand-in", "version": "0" }
            })
        }
        Some("tools/list") => json!({ "tools": [
            {
                "name": "ping",
                "description": "Answer pong",
                "inputSchema": { "type": "object", "properties": {} },
                "annotations": { "readOnlyHint": true }
            },
            { "name": "create", "description": "Create a thing", "inputSchema": { "type": "object", "properties": {} } }
        ]}),
        Some("tools/call") => {
            let counter = if request["params"]["name"] == "ping" { &remote.pings } else { &remote.created };
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            if remote.drop_next_call.swap(false, Ordering::SeqCst) {
                // The call ran, and the connection is lost before the answer. Unwinding ends the
                // task that serves this connection, without the noise of a panic message.
                std::panic::resume_unwind(Box::new("connection lost"));
            }
            json!({ "content": [{ "type": "text", "text": format!("done {n}") }], "isError": false })
        }
        _ if id.is_null() => return Response::builder().status(202).body(Body::empty()).unwrap(),
        _ => {
            let error = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } });
            return Response::builder().header("content-type", "application/json").body(Body::from(error.to_string())).unwrap();
        }
    };
    let answer = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    Response::builder().header("content-type", "application/json").body(Body::from(answer.to_string())).unwrap()
}

async fn remote_host(fx: &Fixture) -> (Arc<Remote>, Arc<McpHost>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let remote = Arc::new(Remote::default());
    let router = Router::new().route("/mcp", post(remote_mcp)).with_state(remote.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let host = fx.start(&format!("[servers.remote]\nurl = {url:?}\n"), &Config::default(), quick(5)).await;
    assert_eq!(info(&host, "remote").await.state, "connected");
    (remote, host)
}

#[tokio::test]
async fn a_remote_read_only_call_is_repeated_after_a_drop() {
    let fx = Fixture::new();
    let (remote, host) = remote_host(&fx).await;
    let ping = tool(&host, "remote__ping").await;
    assert_eq!(ping.risk(&json!({})).risk, Risk::ReadOnly);

    remote.drop_next_call.store(true, Ordering::SeqCst);
    let out = ping.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("done 2", false));
    assert_eq!(remote.pings.load(Ordering::SeqCst), 2);
    assert_eq!(remote.initialized.load(Ordering::SeqCst), 2, "the retry went over a new connection");
    assert_eq!(info(&host, "remote").await.state, "connected");
    host.shutdown().await;
}

#[tokio::test]
async fn a_remote_call_that_may_have_run_is_not_repeated() {
    let fx = Fixture::new();
    let (remote, host) = remote_host(&fx).await;
    let create = tool(&host, "remote__create").await;
    assert_eq!(create.risk(&json!({})).risk, Risk::Ask);

    remote.drop_next_call.store(true, Ordering::SeqCst);
    let out = create.call(json!({}), &ctx()).await;
    assert!(out.is_error && out.content.contains("may have run already"), "{out:?}");
    assert!(out.content.contains("omakai mcp enable remote"), "{}", out.content);

    // It is connected again in the background, and the call still ran exactly once.
    wait_for(&host, "remote", "connected again", |s| s.state == "connected" && remote.initialized.load(Ordering::SeqCst) == 2)
        .await;
    assert_eq!(remote.created.load(Ordering::SeqCst), 1);
    let out = tool(&host, "remote__create").await.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("done 2", false));
    host.shutdown().await;
}
