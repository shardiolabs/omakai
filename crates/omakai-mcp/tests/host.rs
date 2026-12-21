//! The host against a real MCP server (examples/mcp_test_server.rs) run as a child process.

use omakai_core::{CancellationToken, Config, Risk, Tool, ToolCtx, ToolProvider};
use omakai_mcp::{HostOptions, McpHost, MemoryTokenStore, ReconnectPolicy};
use omakai_proto::{McpAddParams, McpServerInfo};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Cargo builds examples under `<target>/debug/examples/`. Where the test binary itself sits
/// below `<target>/debug` differs between cargo versions, so look upwards for it.
fn server_bin() -> String {
    let exe = std::env::current_exe().unwrap();
    let bin = exe
        .ancestors()
        .map(|dir| dir.join("examples").join("mcp_test_server"))
        .find(|bin| bin.is_file())
        .unwrap_or_else(|| panic!("test server (examples/mcp_test_server) not built above {}", exe.display()));
    bin.to_str().unwrap().to_string()
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Fixture {
    fn new(toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        if !toml.is_empty() {
            std::fs::write(&path, toml).unwrap();
        }
        Self { _dir: dir, path }
    }

    fn options(&self) -> HostOptions {
        HostOptions {
            config_path: self.path.clone(),
            tokens: Arc::new(MemoryTokenStore::new()),
            login_timeout: Duration::from_secs(5),
            // What a server that drops does next is covered in tests/lifecycle.rs.
            reconnect: ReconnectPolicy { max_attempts: 0, ..ReconnectPolicy::default() },
            tools_refresh_interval: Duration::from_millis(50),
        }
    }

    async fn start(&self, config: &Config) -> Arc<McpHost> {
        McpHost::start_with(config, self.options()).await.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }
}

fn one_server(name: &str) -> String {
    format!("[servers.{name}]\ncommand = {:?}\n", server_bin())
}

fn ctx() -> ToolCtx {
    ToolCtx::new("s", Path::new("/").into(), CancellationToken::new())
}

async fn tool(host: &McpHost, name: &str) -> Arc<dyn Tool> {
    let tools = host.tools().await;
    tools.into_iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}"))
}

fn server<'a>(list: &'a [McpServerInfo], name: &str) -> &'a McpServerInfo {
    list.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no server {name} in {list:?}"))
}

#[tokio::test]
async fn no_file_means_no_servers() {
    let fx = Fixture::new("");
    let host = fx.start(&Config::default()).await;
    assert!(host.list().await.is_empty());
    assert!(host.tools().await.is_empty());
    assert!(!fx.path.exists(), "starting must not create mcp.toml");
}

#[tokio::test]
async fn lists_and_calls_tools() {
    let fx = Fixture::new(&one_server("test"));
    let host = fx.start(&Config::default()).await;

    let list = host.list().await;
    assert_eq!(list.len(), 1);
    let info = &list[0];
    assert_eq!((info.name.as_str(), info.transport.as_str(), info.state.as_str()), ("test", "stdio", "connected"));
    assert!(info.enabled);
    assert_eq!(info.detail, None);
    assert_eq!(info.tools, 8);
    assert_eq!(info.target, server_bin());

    let names: Vec<String> = host.tools().await.iter().map(|t| t.spec().name).collect();
    assert_eq!(
        names,
        ["test__big", "test__crash", "test__echo", "test__env", "test__fail", "test__sleep", "test__two_parts", "test__write_note"]
    );

    let echo = tool(&host, "test__echo").await;
    let spec = echo.spec();
    assert_eq!(spec.description, "Return the text unchanged");
    assert_eq!(spec.parameters["type"], "object");
    assert!(spec.parameters["properties"]["text"].is_object(), "{}", spec.parameters);
    // Cache discipline: the spec is the same bytes on every call, and across tool listings.
    let again = tool(&host, "test__echo").await.spec();
    assert_eq!(serde_json::to_string(&spec).unwrap(), serde_json::to_string(&again).unwrap());

    let out = echo.call(json!({"text": "hello"}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("hello", false));

    let out = tool(&host, "test__two_parts").await.call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("one\ntwo", false));

    let out = tool(&host, "test__fail").await.call(serde_json::Value::Null, &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("it broke", true));

    // Wrong arguments come back as an error for the model, not a crash.
    let out = echo.call(json!({"wrong": 1}), &ctx()).await;
    assert!(out.is_error, "{out:?}");
    let out = echo.call(json!("text"), &ctx()).await;
    assert!(out.is_error && out.content.contains("JSON object"), "{out:?}");

    host.shutdown().await;
    assert!(host.tools().await.is_empty());
    assert!(host.list().await.is_empty());
}

#[tokio::test]
async fn risk_follows_the_read_only_hint() {
    let fx = Fixture::new(&one_server("test"));
    let host = fx.start(&Config::default()).await;

    let read = tool(&host, "test__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(read.risk, Risk::ReadOnly);

    let write = tool(&host, "test__write_note").await.risk(&json!({"text": "hi"}));
    assert_eq!(write.risk, Risk::Ask);
    assert!(!write.always_ask);
    assert!(write.summary.contains("test") && write.summary.contains("write_note"), "{}", write.summary);
    assert!(write.summary.contains("hi"), "{}", write.summary);
    assert!(!write.summary.contains('\n'));
    assert!(write.reason.contains("test") && write.reason.contains("write_note"), "{}", write.reason);
    host.shutdown().await;
}

#[tokio::test]
async fn per_server_overrides_enforce_deny_and_always_ask() {
    let toml = format!(
        concat!(
            "[servers.raw]\n",
            "command = {bin:?}\n",
            "always_ask = [\"echo\", \"write_note\"]\n",
            "deny = [\"big\"]\n\n",
            "[servers.prefixed]\n",
            "command = {bin:?}\n",
            "always_ask = [\"prefixed__echo\", \"other__big\"]\n",
            "deny = [\"prefixed__big\", \"prefixed__write_note\"]\n\n",
            "[servers.precedence]\n",
            "command = {bin:?}\n",
            "always_ask = [\"echo\", \"*\"]\n",
            "deny = [\"echo\"]\n\n",
            "[servers.wild_deny]\n",
            "command = {bin:?}\n",
            "always_ask = [\"echo\"]\n",
            "deny = [\"*\"]\n\n",
            "[servers.wild_ask]\n",
            "command = {bin:?}\n",
            "always_ask = [\"*\"]\n",
        ),
        bin = server_bin()
    );
    let fx = Fixture::new(&toml);
    let host = fx.start(&Config::default()).await;

    // Raw names: read-only `echo` becomes AskAlways, non-read-only `write_note` becomes AskAlways,
    // read-only `big` is Denied.
    let raw_echo = tool(&host, "raw__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(raw_echo.risk, Risk::Ask);
    assert!(raw_echo.always_ask);
    assert!(raw_echo.reason.contains("echo") && raw_echo.reason.contains("raw"), "{}", raw_echo.reason);

    let raw_write = tool(&host, "raw__write_note").await.risk(&json!({"text": "hi"}));
    assert_eq!(raw_write.risk, Risk::Ask);
    assert!(raw_write.always_ask);

    let raw_big = tool(&host, "raw__big").await.risk(&json!({"bytes": 4}));
    assert_eq!(raw_big.risk, Risk::Deny);
    assert!(raw_big.reason.contains("big") && raw_big.reason.contains("raw"), "{}", raw_big.reason);

    // Prefixed names match only their own server; mismatched server prefix is ignored.
    let pre_echo = tool(&host, "prefixed__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(pre_echo.risk, Risk::Ask);
    assert!(pre_echo.always_ask);

    let pre_big = tool(&host, "prefixed__big").await.risk(&json!({"bytes": 4}));
    assert_eq!(pre_big.risk, Risk::Deny);

    let pre_write = tool(&host, "prefixed__write_note").await.risk(&json!({"text": "hi"}));
    assert_eq!(pre_write.risk, Risk::Deny);

    // `deny` takes precedence over `always_ask` (both exact and wildcard).
    let prec_echo = tool(&host, "precedence__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(prec_echo.risk, Risk::Deny);
    let prec_big = tool(&host, "precedence__big").await.risk(&json!({"bytes": 4}));
    assert_eq!(prec_big.risk, Risk::Ask);
    assert!(prec_big.always_ask);

    // Wildcard `deny = ["*"]` denies every tool on that server, even read-only and always_ask ones.
    let wd_echo = tool(&host, "wild_deny__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(wd_echo.risk, Risk::Deny);
    let wd_write = tool(&host, "wild_deny__write_note").await.risk(&json!({"text": "hi"}));
    assert_eq!(wd_write.risk, Risk::Deny);

    // Wildcard `always_ask = ["*"]` upgrades every tool on that server to AskAlways.
    let wa_echo = tool(&host, "wild_ask__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(wa_echo.risk, Risk::Ask);
    assert!(wa_echo.always_ask);
    let wa_big = tool(&host, "wild_ask__big").await.risk(&json!({"bytes": 4}));
    assert_eq!(wa_big.risk, Risk::Ask);
    assert!(wa_big.always_ask);

    // Editing overrides in mcp.toml and reloading applies the new policy.
    std::fs::write(&fx.path, format!("[servers.wild_ask]\ncommand = {:?}\ndeny = [\"echo\"]\n", server_bin())).unwrap();
    host.reload().await.unwrap();
    let after_echo = tool(&host, "wild_ask__echo").await.risk(&json!({"text": "hi"}));
    assert_eq!(after_echo.risk, Risk::Deny);
    let after_big = tool(&host, "wild_ask__big").await.risk(&json!({"bytes": 4}));
    assert_eq!(after_big.risk, Risk::ReadOnly);

    host.shutdown().await;
}

#[tokio::test]
async fn one_bad_server_does_not_fail_the_others() {
    let toml = format!(
        "{}\n[servers.missing]\ncommand = \"/nonexistent/omakai-no-such-server\"\n\n[servers.notmcp]\ncommand = \"sh\"\nargs = [\"-c\", \"echo boom >&2; exit 3\"]\n\n[servers.both]\ncommand = \"x\"\nurl = \"https://example.invalid/mcp\"\n",
        one_server("good")
    );
    let fx = Fixture::new(&toml);
    let host = fx.start(&Config::default()).await;
    let list = host.list().await;
    assert_eq!(list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["both", "good", "missing", "notmcp"]);

    assert_eq!(server(&list, "good").state, "connected");

    let missing = server(&list, "missing");
    assert_eq!((missing.state.as_str(), missing.tools), ("error", 0));
    let detail = missing.detail.as_deref().unwrap();
    assert!(detail.contains("/nonexistent/omakai-no-such-server") && detail.contains("PATH"), "{detail}");

    let notmcp = server(&list, "notmcp");
    assert_eq!(notmcp.state, "error");
    assert!(notmcp.detail.as_deref().unwrap().contains("boom"), "{:?}", notmcp.detail);

    let both = server(&list, "both");
    assert_eq!(both.state, "error");
    assert!(both.detail.as_deref().unwrap().contains("not both"), "{:?}", both.detail);

    let names: Vec<String> = host.tools().await.iter().map(|t| t.spec().name).collect();
    assert!(!names.is_empty() && names.iter().all(|n| n.starts_with("good__")), "{names:?}");
    host.shutdown().await;
}

#[tokio::test]
async fn unreadable_file_is_a_clear_error() {
    let fx = Fixture::new("[servers.x\n");
    let err = McpHost::start_with(&Config::default(), fx.options()).await.unwrap_err();
    assert!(format!("{err:#}").contains("mcp.toml"), "{err:#}");
}

#[tokio::test]
async fn disable_and_enable() {
    let fx = Fixture::new(&one_server("test"));
    let host = fx.start(&Config::default()).await;
    assert_eq!(host.tools().await.len(), 8);

    host.set_enabled("test", false).await.unwrap();
    let list = host.list().await;
    assert_eq!((list[0].state.as_str(), list[0].enabled, list[0].tools), ("disabled", false, 0));
    assert!(host.tools().await.is_empty());
    assert!(fx.text().contains("enabled = false"), "{}", fx.text());

    // A disabled server stays disabled across a restart of the host.
    let second = fx.start(&Config::default()).await;
    assert_eq!(second.list().await[0].state, "disabled");

    host.set_enabled("test", true).await.unwrap();
    let list = host.list().await;
    assert_eq!((list[0].state.as_str(), list[0].enabled, list[0].tools), ("connected", true, 8));
    assert!(fx.text().contains("enabled = true"), "{}", fx.text());
    let out = tool(&host, "test__echo").await.call(json!({"text": "back"}), &ctx()).await;
    assert_eq!(out.content, "back");

    let err = host.set_enabled("nope", true).await.unwrap_err().to_string();
    assert!(err.contains("nope") && err.contains("test"), "{err}");
    host.shutdown().await;
}

#[tokio::test]
async fn add_and_remove_round_trip() {
    let fx = Fixture::new("");
    let host = fx.start(&Config::default()).await;

    let target = format!("'{}' --flag", server_bin());
    host.add(McpAddParams { name: "local".into(), target, env: vec![("OMAKAI_TEST_VAR".into(), "42".into())], ..Default::default() })
        .await
        .unwrap();
    let text = fx.text();
    assert!(text.contains("[servers.local]"), "{text}");
    assert!(text.contains(&format!("command = {:?}", server_bin())), "{text}");
    assert!(text.contains("args = [\"--flag\"]"), "{text}");
    assert!(text.contains("OMAKAI_TEST_VAR = \"42\""), "{text}");
    let list = host.list().await;
    assert_eq!((list[0].state.as_str(), list[0].transport.as_str()), ("connected", "stdio"));
    let out = tool(&host, "local__env").await.call(json!({"name": "OMAKAI_TEST_VAR"}), &ctx()).await;
    assert_eq!(out.content, "42");

    // A URL is a remote server. Nothing listens there: it is added and listed with the error.
    host.add(McpAddParams { name: "remote".into(), target: "http://127.0.0.1:1/mcp".into(), ..Default::default() })
        .await
        .unwrap();
    assert!(fx.text().contains("url = \"http://127.0.0.1:1/mcp\""), "{}", fx.text());
    let list = host.list().await;
    let remote = server(&list, "remote");
    assert_eq!((remote.transport.as_str(), remote.state.as_str()), ("http", "error"));
    assert_eq!(remote.target, "http://127.0.0.1:1/mcp");
    assert!(remote.detail.as_deref().unwrap().contains("127.0.0.1:1"), "{:?}", remote.detail);

    let dup = host.add(McpAddParams { name: "local".into(), target: "x".into(), ..Default::default() }).await.unwrap_err();
    assert!(dup.to_string().contains("already exists"), "{dup}");
    assert!(dup.to_string().contains("omakai mcp remove local") && dup.to_string().contains("another name"), "{dup}");
    let bad = host.add(McpAddParams { name: "a b".into(), target: "x".into(), ..Default::default() }).await.unwrap_err();
    assert!(bad.to_string().contains("server name"), "{bad}");

    // What was written is what a fresh host reads.
    let second = fx.start(&Config::default()).await;
    assert_eq!(second.list().await.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), ["local", "remote"]);
    second.shutdown().await;

    host.remove("local").await.unwrap();
    assert!(!fx.text().contains("local"), "{}", fx.text());
    assert_eq!(host.list().await.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), ["remote"]);
    assert!(host.tools().await.is_empty());
    let gone = host.remove("local").await.unwrap_err().to_string();
    assert!(gone.contains("local") && gone.contains("remote"), "{gone}");
    host.remove("remote").await.unwrap();
    assert!(host.list().await.is_empty());
    host.shutdown().await;
}

#[tokio::test]
async fn output_is_capped() {
    let fx = Fixture::new(&one_server("test"));
    let mut config = Config::default();
    config.agent.tool_output_bytes = 600;
    let host = fx.start(&config).await;
    let big = tool(&host, "test__big").await;

    let out = big.call(json!({"bytes": 5000}), &ctx()).await;
    assert!(!out.is_error);
    assert!(out.content.len() <= 600, "{}", out.content.len());
    assert!(out.content.starts_with("xxxx"));
    assert!(out.content.contains("5000 bytes"), "{}", &out.content[out.content.len() - 100..]);

    let out = big.call(json!({"bytes": 600}), &ctx()).await;
    assert_eq!(out.content, "x".repeat(600));
    host.shutdown().await;
}

#[tokio::test]
async fn slow_calls_time_out() {
    let fx = Fixture::new(&one_server("test"));
    let mut config = Config::default();
    config.mcp.call_timeout_secs = 1;
    let host = fx.start(&config).await;
    let sleep = tool(&host, "test__sleep").await;

    let started = Instant::now();
    let out = sleep.call(json!({"ms": 20000}), &ctx()).await;
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(out.is_error);
    assert!(out.content.contains("within 1 s") && out.content.contains("call_timeout_secs"), "{}", out.content);

    // The server is still usable afterwards.
    let out = sleep.call(json!({"ms": 10}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("awake", false));
    host.shutdown().await;
}

#[tokio::test]
async fn calls_can_be_cancelled() {
    let fx = Fixture::new(&one_server("test"));
    let host = fx.start(&Config::default()).await;
    let sleep = tool(&host, "test__sleep").await;
    let ctx = ctx();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let out = sleep.call(json!({"ms": 20000}), &ctx).await;
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(out.is_error && out.content.contains("cancelled"), "{out:?}");
    host.shutdown().await;
}

#[tokio::test]
async fn reload_follows_the_file() {
    let fx = Fixture::new(&one_server("one"));
    let host = fx.start(&Config::default()).await;
    let before = tool(&host, "one__echo").await;

    std::fs::write(&fx.path, format!("{}\n{}", one_server("one"), one_server("two"))).unwrap();
    host.reload().await.unwrap();
    let list = host.list().await;
    assert_eq!(list.iter().map(|s| (s.name.as_str(), s.state.as_str())).collect::<Vec<_>>(), [("one", "connected"), ("two", "connected")]);
    assert_eq!(host.tools().await.len(), 16);
    // The unchanged server kept its connection: a tool handle from before still works.
    assert_eq!(before.call(json!({"text": "same"}), &ctx()).await.content, "same");

    std::fs::write(&fx.path, one_server("two")).unwrap();
    host.reload().await.unwrap();
    assert_eq!(host.list().await.iter().map(|s| s.name.clone()).collect::<Vec<_>>(), ["two"]);
    // The removed server was stopped: its old tool handle now fails cleanly.
    assert!(before.call(json!({"text": "gone"}), &ctx()).await.is_error);

    std::fs::write(&fx.path, "[servers.two\n").unwrap();
    assert!(host.reload().await.is_err());
    assert_eq!(host.list().await.len(), 1, "a broken file must not drop running servers");
    host.shutdown().await;
}

#[tokio::test]
async fn a_server_that_dies_is_reported() {
    let fx = Fixture::new(&one_server("test"));
    let host = fx.start(&Config::default()).await;
    assert_eq!(host.list().await[0].state, "connected");
    let echo = tool(&host, "test__echo").await;

    let out = tool(&host, "test__crash").await.call(json!({}), &ctx()).await;
    assert_eq!(out.content, "bye");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let list = host.list().await;
        if list[0].state == "error" {
            assert_eq!(list[0].tools, 0);
            assert!(list[0].detail.as_deref().unwrap().contains("omakai mcp enable test"), "{:?}", list[0].detail);
            break;
        }
        assert!(Instant::now() < deadline, "the dead server is still listed as {}", list[0].state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(host.tools().await.is_empty());
    let out = echo.call(json!({"text": "x"}), &ctx()).await;
    assert!(out.is_error && out.content.contains("omakai mcp enable test"), "{out:?}");

    // Enabling again restarts it.
    host.set_enabled("test", true).await.unwrap();
    assert_eq!(host.list().await[0].state, "connected");
    assert_eq!(tool(&host, "test__echo").await.call(json!({"text": "up"}), &ctx()).await.content, "up");
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandboxed_stdio_server_wraps_command_with_bwrap_and_rejects_remote_sandbox() {
    let fx = Fixture::new("");
    let args_log = fx._dir.path().join("bwrap.args");
    let rw_dir = fx._dir.path().join("rw-data");
    std::fs::create_dir_all(&rw_dir).unwrap();

    // Fake bwrap: logs every flag, then execs whatever follows `--`.
    let fake_bwrap = fx._dir.path().join("fake-bwrap");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" > "{log}"
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    exec "$@"
  fi
  shift
done
exit 2
"#,
        log = args_log.display()
    );
    omakai_testkit::write_executable(&fake_bwrap, &script);

    let mut config = Config::default();
    config.sandbox.bwrap_binary = Some(fake_bwrap);
    let host = fx.start(&config).await;

    // Sandbox flags on a remote URL are rejected cleanly.
    let err = host
        .add(McpAddParams {
            name: "badremote".into(),
            target: "https://mcp.example.invalid/mcp".into(),
            sandbox: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("local command"), "{err}");

    host.add(McpAddParams {
        name: "box".into(),
        target: format!("'{}'", server_bin()),
        sandbox: true,
        sandbox_rw: vec![rw_dir.display().to_string()],
        sandbox_no_net: true,
        ..Default::default()
    })
    .await
    .unwrap();

    assert_eq!(host.list().await[0].state, "connected");
    assert_eq!(tool(&host, "box__echo").await.call(json!({"text": "isolated"}), &ctx()).await.content, "isolated");

    let logged = std::fs::read_to_string(&args_log).unwrap();
    assert!(logged.contains("--die-with-parent"), "{logged}");
    assert!(logged.contains("--unshare-pid"), "{logged}");
    assert!(logged.contains("--ro-bind / /"), "{logged}");
    assert!(logged.contains("--tmpfs /tmp"), "{logged}");
    assert!(logged.contains("--unshare-net"), "{logged}");
    let rw_flag = format!("--bind {} {}", rw_dir.display(), rw_dir.display());
    assert!(logged.contains(&rw_flag), "{logged}");
    if std::path::Path::new("/run/user").is_dir() {
        let bind_pos = logged.find(&rw_flag).unwrap();
        let mask_pos = logged.find("--tmpfs /run/user").expect("must mask /run/user");
        assert!(mask_pos > bind_pos, "masks must come AFTER --bind so parent binds cannot uncover them: {logged}");
    }

    // `/` as a writable bind, plus relative and missing sandbox paths, are refused with clear errors.
    let root_err = host
        .add(McpAddParams {
            name: "rootbox".into(),
            target: format!("'{}'", server_bin()),
            sandbox: true,
            sandbox_rw: vec!["/".into()],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(root_err.to_string().contains("`/`"), "{root_err}");

    let rel_err = host
        .add(McpAddParams {
            name: "relbox".into(),
            target: format!("'{}'", server_bin()),
            sandbox: true,
            sandbox_rw: vec!["relative/dir".into()],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(rel_err.to_string().contains("relative/dir") && rel_err.to_string().contains("absolute"), "{rel_err}");

    let missing_path = fx._dir.path().join("does-not-exist").display().to_string();
    let miss_err = host
        .add(McpAddParams {
            name: "missbox".into(),
            target: format!("'{}'", server_bin()),
            sandbox: true,
            sandbox_ro: vec![missing_path.clone()],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(miss_err.to_string().contains(&missing_path) && miss_err.to_string().contains("does not exist"), "{miss_err}");

    let saved = fx.text();
    assert!(saved.contains("sandbox = true"), "{saved}");
    assert!(saved.contains("sandbox_no_net = true"), "{saved}");

    host.shutdown().await;
}

#[tokio::test]
async fn stdio_env_expands_secrets_and_preserves_literal_braces() {
    let fx = Fixture::new("");
    let host = fx.start(&Config::default()).await;

    let secret = "stdio-secret-value-456";
    let literal = "p${w0rd!}x";
    host.secret_set("local", "api_key", secret).await.unwrap();

    // SAFETY: unique env var name used only by this test.
    unsafe {
        std::env::set_var("OMAKAI_TEST_STDIO_ENV_REF", "from-daemon-env");
    }

    host.add(McpAddParams {
        name: "local".into(),
        target: format!("'{}'", server_bin()),
        env: vec![
            ("API_KEY".into(), "${secret:api_key}".into()),
            ("DAEMON_VAL".into(), "${env:OMAKAI_TEST_STDIO_ENV_REF}".into()),
            ("LITERAL_PASS".into(), literal.into()),
        ],
        ..Default::default()
    })
    .await
    .unwrap();

    assert_eq!(host.list().await[0].state, "connected", "{:?}", host.list().await);
    assert_eq!(tool(&host, "local__env").await.call(json!({"name": "API_KEY"}), &ctx()).await.content, secret);
    assert_eq!(
        tool(&host, "local__env").await.call(json!({"name": "DAEMON_VAL"}), &ctx()).await.content,
        "from-daemon-env"
    );
    assert_eq!(tool(&host, "local__env").await.call(json!({"name": "LITERAL_PASS"}), &ctx()).await.content, literal);

    // Secret never appears in mcp.toml or `list()`.
    let toml_text = fx.text();
    assert!(!toml_text.contains(secret), "{toml_text}");
    assert!(toml_text.contains("${secret:api_key}"), "{toml_text}");
    assert!(!format!("{:?}", host.list().await).contains(secret));

    host.shutdown().await;
}

#[tokio::test]
async fn tool_usage_overrides_spec_description_while_keeping_parameters() {
    let toml = format!(
        r#"[servers.test]
command = {:?}

[servers.test.tool_usage]
echo = "Echo text back concisely"
test__write_note = "Save a short note"
"#,
        server_bin()
    );
    let fx = Fixture::new(&toml);
    let host = fx.start(&Config::default()).await;

    let echo = tool(&host, "test__echo").await.spec();
    assert_eq!(echo.description, "Echo text back concisely");
    assert_eq!(echo.parameters["type"], "object");
    assert!(echo.parameters["properties"]["text"].is_object(), "{}", echo.parameters);

    let note = tool(&host, "test__write_note").await.spec();
    assert_eq!(note.description, "Save a short note");
    assert_eq!(note.parameters["type"], "object");
    assert!(note.parameters["properties"]["text"].is_object(), "{}", note.parameters);

    // Unlisted tools keep the server's original description.
    let two_parts = tool(&host, "test__two_parts").await.spec();
    assert_ne!(two_parts.description, "Echo text back concisely");
    assert!(!two_parts.description.is_empty());

    host.shutdown().await;
}
