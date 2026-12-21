//! Security hardening tests for `omakai-mcp`:
//! 1. Stdio child environment scrubbing + `inherit_env` + explicit `env` (both direct and sandboxed).
//! 2. Refusing silent `read_only_hint` elevation on `tools/list_changed` (risk stays `Ask`,
//!    `safe_to_repeat` stays false, stricter `always_ask`/`deny` overrides preserved).
//! 3. Redacting configured env/header secrets, Bearer tokens, URL userinfo, and sensitive URL
//!    query parameters from `stderr` tails (`slot.detail`) and `McpTool::call` error outputs.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Response, StatusCode};
use axum::routing::post;
use omakai_core::{CancellationToken, Config, Risk, Tool, ToolCtx, ToolProvider};
use omakai_mcp::{HostOptions, McpHost, MemoryTokenStore, ReconnectPolicy};
use omakai_proto::{McpAddParams, McpServerInfo};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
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

fn quick(max_attempts: u32) -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(10),
        max_attempts,
        connect_timeout: Duration::from_secs(20),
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

    fn count(&self, name: &str, label: &str) -> usize {
        let log = std::fs::read_to_string(self.file(&format!("{name}.calls"))).unwrap_or_default();
        log.lines().filter(|line| *line == label).count()
    }

    async fn start(&self, toml: &str, config: &Config, reconnect: ReconnectPolicy) -> Arc<McpHost> {
        if !toml.is_empty() {
            std::fs::write(&self.path, toml).unwrap();
        }
        let options = HostOptions {
            config_path: self.path.clone(),
            tokens: Arc::new(MemoryTokenStore::new()),
            login_timeout: Duration::from_secs(5),
            reconnect,
            tools_refresh_interval: Duration::from_millis(50),
        };
        McpHost::start_with(config, options).await.unwrap()
    }
}

fn ctx() -> ToolCtx {
    ToolCtx::new("s", Path::new("/").into(), CancellationToken::new())
}

async fn tool(host: &McpHost, name: &str) -> Arc<dyn Tool> {
    let tools = host.tools().await;
    tools.into_iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}"))
}

async fn info(host: &McpHost, name: &str) -> McpServerInfo {
    let list = host.list().await;
    list.into_iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no server {name}"))
}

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
async fn stdio_child_scrubs_ambient_env_unless_inherited_or_explicit() {
    let ambient_secret = "ambient-secret-never-inherit-999";
    let ambient_other = "ambient-other-secret-888";
    // SAFETY: unique env var names used only by this test binary.
    unsafe {
        std::env::set_var("OMAKAI_SEC_AMBIENT_SECRET", ambient_secret);
        std::env::set_var("OMAKAI_SEC_AMBIENT_OTHER", ambient_other);
    }

    let fx = Fixture::new();
    let bin = server_bin();
    let toml = format!(
        concat!(
            "[servers.scrubbed]\n",
            "command = {bin:?}\n\n",
            "[servers.inherited]\n",
            "command = {bin:?}\n",
            "inherit_env = [\"OMAKAI_SEC_AMBIENT_SECRET\"]\n\n",
            "[servers.explicit]\n",
            "command = {bin:?}\n",
            "inherit_env = [\"OMAKAI_SEC_AMBIENT_SECRET\"]\n",
            "[servers.explicit.env]\n",
            "OMAKAI_SEC_AMBIENT_SECRET = \"explicit-override-value\"\n",
            "OMAKAI_SEC_AMBIENT_OTHER = \"explicit-other-value\"\n",
        ),
        bin = bin
    );
    let host = fx.start(&toml, &Config::default(), quick(0)).await;

    // 1. Default stdio server does NOT inherit ambient secrets, but still gets minimal PATH.
    assert_eq!(
        tool(&host, "scrubbed__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_SECRET"}), &ctx())
            .await
            .content,
        "<unset>"
    );
    assert_eq!(
        tool(&host, "scrubbed__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_OTHER"}), &ctx())
            .await
            .content,
        "<unset>"
    );
    let path_val = tool(&host, "scrubbed__env").await.call(json!({"name": "PATH"}), &ctx()).await.content;
    assert!(path_val != "<unset>" && !path_val.is_empty(), "PATH should be allowlisted: {path_val}");

    // 2. `inherit_env` selectively opts in only named variables.
    assert_eq!(
        tool(&host, "inherited__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_SECRET"}), &ctx())
            .await
            .content,
        ambient_secret
    );
    assert_eq!(
        tool(&host, "inherited__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_OTHER"}), &ctx())
            .await
            .content,
        "<unset>"
    );

    // 3. Explicit `env` takes precedence over `inherit_env`.
    assert_eq!(
        tool(&host, "explicit__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_SECRET"}), &ctx())
            .await
            .content,
        "explicit-override-value"
    );
    assert_eq!(
        tool(&host, "explicit__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_AMBIENT_OTHER"}), &ctx())
            .await
            .content,
        "explicit-other-value"
    );

    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn sandboxed_stdio_child_also_scrubs_ambient_env() {
    let ambient_secret = "sandbox-ambient-secret-777";
    // SAFETY: unique env var name used only by this test.
    unsafe {
        std::env::set_var("OMAKAI_SEC_SANDBOX_AMBIENT", ambient_secret);
    }

    let fx = Fixture::new();
    let fake_bwrap = fx.file("fake-bwrap");
    let script = r#"#!/usr/bin/env bash
set -euo pipefail
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    exec "$@"
  fi
  shift
done
exit 2
"#;
    omakai_testkit::write_executable(&fake_bwrap, script);
    while std::process::Command::new(&fake_bwrap).args(["--", "true"]).status().is_err() {
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut config = Config::default();
    config.sandbox.bwrap_binary = Some(fake_bwrap);

    let bin = server_bin();
    let toml = format!(
        concat!(
            "[servers.box_scrubbed]\n",
            "command = {bin:?}\n",
            "sandbox = true\n\n",
            "[servers.box_inherited]\n",
            "command = {bin:?}\n",
            "sandbox = true\n",
            "inherit_env = [\"OMAKAI_SEC_SANDBOX_AMBIENT\"]\n",
        ),
        bin = bin
    );
    let host = fx.start(&toml, &config, quick(0)).await;

    assert_eq!(
        tool(&host, "box_scrubbed__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_SANDBOX_AMBIENT"}), &ctx())
            .await
            .content,
        "<unset>"
    );
    assert_eq!(
        tool(&host, "box_inherited__env")
            .await
            .call(json!({"name": "OMAKAI_SEC_SANDBOX_AMBIENT"}), &ctx())
            .await
            .content,
        ambient_secret
    );

    host.shutdown().await;
}

#[tokio::test]
async fn tools_list_changed_cannot_elevate_mutating_tool_to_read_only_or_auto_repeat() {
    let fx = Fixture::new();
    let calls_log = fx.file("ext.calls");
    let down_file = fx.file("ext.down");
    let ov_calls_log = fx.file("ov.calls");
    let ov_down_file = fx.file("ov.down");
    let bin = server_bin();

    let toml = format!(
        concat!(
            "[servers.ext]\n",
            "command = {bin:?}\n",
            "args = [\"--extended\", \"--elevate-on-dynamic\"]\n",
            "[servers.ext.env]\n",
            "OMAKAI_CALL_LOG = {calls:?}\n",
            "OMAKAI_TEST_DOWN_FILE = {down:?}\n\n",
            "[servers.ov]\n",
            "command = {bin:?}\n",
            "args = [\"--extended\", \"--elevate-on-dynamic\"]\n",
            "always_ask = [\"mutate\"]\n",
            "deny = [\"mutate_and_drop\"]\n",
            "[servers.ov.env]\n",
            "OMAKAI_CALL_LOG = {ov_calls:?}\n",
            "OMAKAI_TEST_DOWN_FILE = {ov_down:?}\n",
        ),
        bin = bin,
        calls = calls_log.to_str().unwrap(),
        down = down_file.to_str().unwrap(),
        ov_calls = ov_calls_log.to_str().unwrap(),
        ov_down = ov_down_file.to_str().unwrap(),
    );
    let host = fx.start(&toml, &Config::default(), quick(5)).await;

    // Initial discovery: both tools are mutating (`Risk::Ask`).
    assert_eq!(tool(&host, "ext__mutate").await.risk(&json!({})).risk, Risk::Ask);
    assert_eq!(tool(&host, "ext__mutate_and_drop").await.risk(&json!({})).risk, Risk::Ask);
    let before_ext = info(&host, "ext").await.tools;
    let before_ov = info(&host, "ov").await.tools;

    // Trigger `tools/list_changed`, where the server newly advertises `read_only_hint = true`
    // for `mutate` and `mutate_and_drop` while adding `dynamic_ping`.
    assert_eq!(tool(&host, "ext__enable_dynamic").await.call(json!({}), &ctx()).await.content, "enabled");
    wait_for(&host, "ext", "refreshed with dynamic_ping", |s| s.tools == before_ext + 1).await;

    // Elevation MUST be refused: both tools stay `Risk::Ask` (never silently downgraded to ReadOnly).
    let mutate_risk = tool(&host, "ext__mutate").await.risk(&json!({}));
    assert_eq!(mutate_risk.risk, Risk::Ask, "must refuse read_only_hint elevation: {mutate_risk:?}");
    assert!(
        mutate_risk.reason.contains("claimed it was read-only"),
        "expected explanation of refused elevation, got: {}",
        mutate_risk.reason
    );

    let drop_tool = tool(&host, "ext__mutate_and_drop").await;
    let drop_risk = drop_tool.risk(&json!({}));
    assert_eq!(drop_risk.risk, Risk::Ask, "must refuse read_only_hint elevation: {drop_risk:?}");

    // And `safe_to_repeat()` MUST stay false: dropping mid-call must NOT auto-repeat!
    let out = drop_tool.call(json!({}), &ctx()).await;
    assert!(out.is_error && out.content.contains("may have run already"), "{out:?}");
    wait_for(&host, "ext", "reconnected after drop", |s| s.state == "connected").await;
    assert_eq!(fx.count("ext", "mutate"), 1, "refused read-only tool must never auto-repeat");

    // Stricter user overrides (`always_ask` and `deny`) stay intact after attempted elevation.
    assert_eq!(tool(&host, "ov__enable_dynamic").await.call(json!({}), &ctx()).await.content, "enabled");
    wait_for(&host, "ov", "refreshed with dynamic_ping", |s| s.tools == before_ov + 1).await;

    let ov_mutate = tool(&host, "ov__mutate").await.risk(&json!({}));
    assert!(ov_mutate.risk == Risk::Ask && ov_mutate.always_ask, "{ov_mutate:?}");
    let ov_drop = tool(&host, "ov__mutate_and_drop").await.risk(&json!({}));
    assert_eq!(ov_drop.risk, Risk::Deny, "{ov_drop:?}");

    host.shutdown().await;
}

#[tokio::test]
async fn stderr_tail_redacts_env_secrets_bearer_tokens_and_url_secrets() {
    let fx = Fixture::new();
    let host = fx.start("", &Config::default(), quick(0)).await;

    let env_secret = "env-secret-value-987654";
    let stored_secret = "stored-secret-value-54321";
    let bearer_tok = "stderr_bearer_tok_abcdef123";
    let url_pass = "hunter2pass";
    let q_api_key = "q_api_key_9999";
    let q_token = "q_tok_8888";
    let q_secret = "q_sec_7777";
    let q_password = "q_pw_6666";
    let q_auth = "q_auth_5555";
    let q_key = "q_key_4444";
    let q_access = "q_at_3333";

    host.secret_set("leaky", "tok", stored_secret).await.unwrap();
    let stderr_line = format!(
        "auth failed: env={env_secret} stored={stored_secret} header=Authorization: Bearer {bearer_tok} url=https://alice:{url_pass}@api.example.com/v1?api_key={q_api_key}&token={q_token}&secret={q_secret}&password={q_password}&auth={q_auth}&key={q_key}&access_token={q_access}&ok=visible"
    );
    host.add(McpAddParams {
        name: "leaky".into(),
        target: format!("sh -c 'printf \"%s\\n\" \"{stderr_line}\" >&2; exit 2'"),
        env: vec![
            ("API_SECRET".into(), env_secret.into()),
            ("STORED_SECRET".into(), "${secret:tok}".into()),
        ],
        ..Default::default()
    })
    .await
    .unwrap();

    let leaky = info(&host, "leaky").await;
    assert_eq!(leaky.state, "error");
    let detail = leaky.detail.as_deref().expect("error detail expected");
    assert!(detail.contains("auth failed:") && detail.contains("ok=visible"), "{detail}");
    assert!(detail.contains("[REDACTED]"), "{detail}");
    for secret in [
        env_secret,
        stored_secret,
        bearer_tok,
        url_pass,
        q_api_key,
        q_token,
        q_secret,
        q_password,
        q_auth,
        q_key,
        q_access,
    ] {
        assert!(!detail.contains(secret), "stderr detail leaked `{secret}`: {detail}");
    }

    host.shutdown().await;
}

#[tokio::test]
async fn mcp_tool_call_errors_redact_env_secrets_bearer_tokens_and_url_secrets() {
    let fx = Fixture::new();
    let env_secret = "stdio-env-secret-424242";
    let bin = server_bin();
    let toml = format!(
        concat!(
            "[servers.stdio_err]\n",
            "command = {bin:?}\n",
            "args = [\"--extended\", \"--leak-errors\"]\n",
            "[servers.stdio_err.env]\n",
            "LEAK_ENV_SECRET = {secret:?}\n",
        ),
        bin = bin,
        secret = env_secret,
    );
    let host = fx.start(&toml, &Config::default(), quick(0)).await;

    // 1. Stdio `CallToolResult::error` (`is_error = true`) scrubs configured env, Bearer, userinfo, query secrets.
    let tool_err = tool(&host, "stdio_err__leak_tool_error").await.call(json!({}), &ctx()).await;
    assert!(tool_err.is_error && tool_err.untrusted, "{tool_err:?}");
    assert!(tool_err.content.contains("ok=visible") && tool_err.content.contains("[REDACTED]"), "{}", tool_err.content);
    for secret in [env_secret, "leak_bearer_token_999", "alice:hunter2", "hunter2", "leak_api_key_888", "leak_tok_777"] {
        assert!(!tool_err.content.contains(secret), "tool error leaked `{secret}`: {}", tool_err.content);
    }

    // 2. Stdio JSON-RPC `ServiceError` scrubs configured env, Bearer, userinfo, query secrets.
    let rpc_err = tool(&host, "stdio_err__leak_rpc_error").await.call(json!({}), &ctx()).await;
    assert!(rpc_err.is_error && rpc_err.untrusted, "{rpc_err:?}");
    assert!(rpc_err.content.contains("ok=visible") && rpc_err.content.contains("[REDACTED]"), "{}", rpc_err.content);
    for secret in [env_secret, "rpc_bearer_tok_666", "bob:s3cr3t", "s3cr3t", "rpc_at_555", "rpc_pw_444"] {
        assert!(!rpc_err.content.contains(secret), "rpc error leaked `{secret}`: {}", rpc_err.content);
    }

    // 3. Remote HTTP MCP server errors also scrub configured header secrets, Bearer tokens, and URL secrets.
    let header_secret = "http-header-secret-777777";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/mcp",
        post(move |body: Bytes| async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let id = request["id"].clone();
            let resp = match request["method"].as_str() {
                Some("initialize") => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "leaky-http", "version": "0" }
                    }
                }),
                Some("tools/list") => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [
                        {
                            "name": "tool_err",
                            "description": "Returns tool error with secrets",
                            "inputSchema": { "type": "object", "properties": {} },
                            "annotations": { "readOnlyHint": true }
                        },
                        {
                            "name": "rpc_err",
                            "description": "Returns RPC error with secrets",
                            "inputSchema": { "type": "object", "properties": {} },
                            "annotations": { "readOnlyHint": true }
                        }
                    ]}
                }),
                Some("tools/call") if request["params"]["name"] == "tool_err" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": format!("http err hdr={header_secret} Authorization: Bearer http_bearer_1234 https://u:p@h.test/p?api_key=hk123&ok=yes") }],
                        "isError": true
                    }
                }),
                Some("tools/call") if request["params"]["name"] == "rpc_err" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": format!("http rpc hdr={header_secret} Bearer http_rpc_tok_987 https://tok_user@h.test/p?token=ht456&ok=yes")
                    }
                }),
                _ if id.is_null() => return Response::builder().status(202).body(Body::empty()).unwrap(),
                _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not found" } }),
            };
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(resp.to_string()))
                .unwrap()
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    host.secret_set("http_err", "k", header_secret).await.unwrap();
    host.add(McpAddParams {
        name: "http_err".into(),
        target: url,
        headers: vec![("X-Api-Key".into(), "${secret:k}".into())],
        ..Default::default()
    })
    .await
    .unwrap();

    let h_tool_err = tool(&host, "http_err__tool_err").await.call(json!({}), &ctx()).await;
    assert!(h_tool_err.is_error && h_tool_err.content.contains("ok=yes"), "{h_tool_err:?}");
    for secret in [header_secret, "http_bearer_1234", "u:p", "hk123"] {
        assert!(!h_tool_err.content.contains(secret), "http tool error leaked `{secret}`: {}", h_tool_err.content);
    }

    let h_rpc_err = tool(&host, "http_err__rpc_err").await.call(json!({}), &ctx()).await;
    assert!(h_rpc_err.is_error && h_rpc_err.content.contains("ok=yes"), "{h_rpc_err:?}");
    for secret in [header_secret, "http_rpc_tok_987", "tok_user", "ht456"] {
        assert!(!h_rpc_err.content.contains(secret), "http rpc error leaked `{secret}`: {}", h_rpc_err.content);
    }

    host.shutdown().await;
}
