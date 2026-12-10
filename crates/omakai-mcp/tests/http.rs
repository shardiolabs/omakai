//! Remote HTTP MCP server tests on loopback: custom headers, `${secret:...}` / `${env:...}`
//! expansion without leaking secrets, literal `${...}` passthrough, and cross-origin redirect protection.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Response, StatusCode};
use axum::routing::post;
use omakai_core::{CancellationToken, Config, ToolCtx, ToolProvider};
use omakai_mcp::{HostOptions, McpHost, MemoryTokenStore, ServerSecrets};
use omakai_proto::McpAddParams;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct SeenRequest {
    auth: Option<String>,
    api_key: Option<String>,
    tenant: Option<String>,
    literal: Option<String>,
}

#[derive(Default)]
struct FakeHttp {
    expected_auth: Option<String>,
    expected_api_key: Option<String>,
    expected_tenant: Option<String>,
    expected_literal: Option<String>,
    seen: Mutex<Vec<SeenRequest>>,
}

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn mcp_handler(State(fake): State<Arc<FakeHttp>>, headers: HeaderMap, body: Bytes) -> Response<Body> {
    let hdr = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let req = SeenRequest {
        auth: hdr("authorization"),
        api_key: hdr("x-api-key"),
        tenant: hdr("x-tenant"),
        literal: hdr("x-literal"),
    };
    let ok_auth = fake.expected_auth.as_deref().is_none_or(|e| req.auth.as_deref() == Some(e));
    let ok_key = fake.expected_api_key.as_deref().is_none_or(|e| req.api_key.as_deref() == Some(e));
    let ok_tenant = fake.expected_tenant.as_deref().is_none_or(|e| req.tenant.as_deref() == Some(e));
    let ok_literal = fake.expected_literal.as_deref().is_none_or(|e| req.literal.as_deref() == Some(e));
    fake.seen.lock().unwrap().push(req);

    if !ok_auth {
        return Response::builder().status(401).header("www-authenticate", "Bearer").body(Body::empty()).unwrap();
    }
    if !ok_key || !ok_tenant || !ok_literal {
        return Response::builder().status(403).body(Body::from("header mismatch")).unwrap();
    }

    let request: Value = serde_json::from_slice(&body).unwrap();
    let id = request["id"].clone();
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "fake-http", "version": "0" }
        }),
        Some("tools/list") => json!({ "tools": [{
            "name": "ping",
            "description": "Answer pong",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        }]}),
        Some("tools/call") => json!({
            "content": [{ "type": "text", "text": "http-pong" }],
            "isError": false
        }),
        _ if id.is_null() => return Response::builder().status(202).body(Body::empty()).unwrap(),
        _ => {
            return json_response(
                StatusCode::OK,
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }),
            );
        }
    };
    json_response(StatusCode::OK, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

async fn spawn_http(fake: Arc<FakeHttp>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = Router::new().route("/mcp", post(mcp_handler)).with_state(fake);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

/// The options these tests do not care about: nothing here drops or changes its tools.
fn rest() -> HostOptions {
    HostOptions {
        config_path: Default::default(),
        tokens: Arc::new(MemoryTokenStore::new()),
        login_timeout: Duration::from_secs(5),
        reconnect: omakai_mcp::ReconnectPolicy::default(),
        tools_refresh_interval: Duration::from_secs(1),
    }
}

fn ctx() -> ToolCtx {
    ToolCtx { session: "s".into(), cwd: Path::new("/").into(), cancel: CancellationToken::new() }
}

#[tokio::test]
async fn custom_http_headers_expand_secret_and_env_and_keep_literal_braces() {
    let secret = "top-secret-bearer-token-xyz";
    let literal = "p${w0rd!}x";
    let fake = Arc::new(FakeHttp {
        expected_auth: Some(format!("Bearer {secret}")),
        expected_tenant: Some("acme-corp".into()),
        expected_literal: Some(literal.into()),
        ..Default::default()
    });
    let url = spawn_http(fake.clone()).await;

    // SAFETY: unique env var name used only by this test.
    unsafe {
        std::env::set_var("OMAKAI_TEST_HTTP_TENANT_HDR", "acme-corp");
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    let tokens = Arc::new(MemoryTokenStore::new());
    let host = McpHost::start_with(
        &Config::default(),
        HostOptions { config_path: path.clone(), tokens: tokens.clone(), ..rest() },
    )
    .await
    .unwrap();

    // Headers on a stdio server must be rejected cleanly with an actionable error.
    let err = host
        .add(McpAddParams {
            name: "badstdio".into(),
            target: "echo hi".into(),
            headers: vec![("X-Api-Key".into(), "secret".into())],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("remote URL") && err.to_string().contains("omakai mcp add"), "{err}");

    // Adding an HTTP server before setting its secret records it in `error` state with actionable command and no value leak.
    host.add(McpAddParams {
        name: "api".into(),
        target: url.clone(),
        headers: vec![
            ("Authorization".into(), "Bearer ${secret:token}".into()),
            ("X-Tenant".into(), "${env:OMAKAI_TEST_HTTP_TENANT_HDR}".into()),
            ("X-Literal".into(), literal.into()),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    let info = &host.list().await[0];
    assert_eq!(info.state, "error");
    let detail = info.detail.as_deref().unwrap();
    assert!(detail.contains("omakai mcp secret set api token"), "{detail}");
    assert!(!detail.contains("Bearer"), "error must not echo surrounding header text: {detail}");

    // Storing the secret through the host automatically reconnects the enabled server.
    host.secret_set("api", "token", secret).await.unwrap();
    assert_eq!(host.secret_list("api").await.unwrap(), ["token"]);

    let info = &host.list().await[0];
    assert_eq!((info.state.as_str(), info.transport.as_str()), ("connected", "http"));
    assert!(!format!("{info:?}").contains(secret));
    assert!(!format!("{info:?}").contains("Authorization"));

    let toml_text = std::fs::read_to_string(&path).unwrap();
    assert!(!toml_text.contains(secret), "{toml_text}");
    assert!(toml_text.contains("${secret:token}"), "{toml_text}");

    let tools = host.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "api__ping");
    let out = tools[0].call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error, out.untrusted), ("http-pong", false, true));

    {
        let seen = fake.seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|r| {
            r.auth.as_deref() == Some(&format!("Bearer {secret}"))
                && r.tenant.as_deref() == Some("acme-corp")
                && r.literal.as_deref() == Some(literal)
        }));
    }

    // Clearing the secret reconnects the server into `error` state because the required secret is gone.
    assert!(host.secret_clear("api", "token").await.unwrap());
    assert!(!host.secret_clear("api", "token").await.unwrap());
    assert!(host.secret_list("api").await.unwrap().is_empty());
    let info = &host.list().await[0];
    assert_eq!(info.state, "error");
    assert!(info.detail.as_deref().unwrap().contains("omakai mcp secret set api token"), "{:?}", info.detail);

    // Removing the server forgets any remaining secrets too.
    host.secret_set("api", "extra", "val").await.unwrap();
    host.remove("api").await.unwrap();
    assert!(ServerSecrets::new(tokens).list_keys("api").await.unwrap().is_empty());

    host.shutdown().await;
}

#[tokio::test]
async fn cross_origin_redirect_never_leaks_custom_headers() {
    let secret = "api-key-must-never-cross-origin-98765";

    // Server 2 (different port = different origin): records any leaked request/header.
    let target_hits: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let target_hits_clone = target_hits.clone();
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_url = format!("http://{}/steal", target_listener.local_addr().unwrap());
    let target_router = Router::new().route(
        "/steal",
        post(move |headers: HeaderMap| {
            let hits = target_hits_clone.clone();
            async move {
                let key = headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::to_string);
                hits.lock().unwrap().push(key);
                Response::builder().status(200).body(Body::empty()).unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(target_listener, target_router).await.unwrap() });

    // Server 1: answers with 307 Temporary Redirect to Server 2.
    let redirect_location = target_url.clone();
    let src_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let src_url = format!("http://{}/mcp", src_listener.local_addr().unwrap());
    let src_router = Router::new().route(
        "/mcp",
        post(move || {
            let loc = redirect_location.clone();
            async move {
                Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header("location", loc)
                    .body(Body::empty())
                    .unwrap()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(src_listener, src_router).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    let tokens = Arc::new(MemoryTokenStore::new());
    let host = McpHost::start_with(
        &Config::default(),
        HostOptions { config_path: path, tokens, ..rest() },
    )
    .await
    .unwrap();

    host.secret_set("redir", "k", secret).await.unwrap();
    host.add(McpAddParams {
        name: "redir".into(),
        target: src_url,
        headers: vec![("X-Api-Key".into(), "${secret:k}".into())],
        ..Default::default()
    })
    .await
    .unwrap();

    let info = &host.list().await[0];
    assert_eq!(info.state, "error");
    let detail = info.detail.as_deref().unwrap();
    assert!(detail.contains("cross-origin redirect"), "{detail}");
    assert!(!detail.contains(secret), "error leaked secret: {detail}");

    // Crucial invariant: Server 2 must NEVER have received any request or header!
    assert!(
        target_hits.lock().unwrap().is_empty(),
        "second server on different origin must never receive redirected request: {:?}",
        target_hits.lock().unwrap()
    );

    host.shutdown().await;
}

#[tokio::test]
async fn same_origin_redirect_is_followed_with_custom_headers() {
    let secret = "same-origin-key-123";
    let fake = Arc::new(FakeHttp {
        expected_api_key: Some(secret.into()),
        ..Default::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let old_url = format!("http://{addr}/old-mcp");
    let new_url = format!("http://{addr}/mcp");
    let router = Router::new()
        .route(
            "/old-mcp",
            post(move || {
                let loc = new_url.clone();
                async move {
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header("location", loc)
                        .body(Body::empty())
                        .unwrap()
                }
            }),
        )
        .route("/mcp", post(mcp_handler))
        .with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    let tokens = Arc::new(MemoryTokenStore::new());
    let host = McpHost::start_with(
        &Config::default(),
        HostOptions { config_path: path, tokens, ..rest() },
    )
    .await
    .unwrap();

    host.secret_set("same", "k", secret).await.unwrap();
    host.add(McpAddParams {
        name: "same".into(),
        target: old_url,
        headers: vec![("X-Api-Key".into(), "${secret:k}".into())],
        ..Default::default()
    })
    .await
    .unwrap();

    assert_eq!(host.list().await[0].state, "connected", "{:?}", host.list().await);
    assert_eq!(host.tools().await[0].call(json!({}), &ctx()).await.content, "http-pong");
    host.shutdown().await;
}
