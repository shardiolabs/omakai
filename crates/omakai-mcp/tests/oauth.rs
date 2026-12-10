//! Remote servers: Streamable HTTP and the OAuth login, against a local stand-in that is both
//! the MCP server (answers 401 without a token) and its authorization server (metadata,
//! dynamic client registration, authorization endpoint, token endpoint with PKCE check).
//! No network beyond 127.0.0.1.

use axum::body::{Body, Bytes};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, Response, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use omakai_core::{CancellationToken, Config, Risk, ToolCtx, ToolProvider};
use omakai_mcp::{HostOptions, McpHost, MemoryTokenStore, ReconnectPolicy, TokenStore};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Seen {
    /// code -> (PKCE challenge, redirect_uri)
    codes: HashMap<String, (String, String)>,
    registrations: Vec<Value>,
    authorize_queries: Vec<HashMap<String, String>>,
    grants: Vec<String>,
    tokens: Vec<String>,
    unauthorized_requests: u32,
}

struct Fake {
    base: String,
    expires_in: u64,
    seen: Mutex<Seen>,
}

type Shared = Arc<Fake>;

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn mcp(State(fake): State<Shared>, headers: HeaderMap, body: Bytes) -> Response<Body> {
    let bearer = headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    let known = bearer.is_some_and(|t| fake.seen.lock().unwrap().tokens.iter().any(|k| k == t));
    if !known {
        fake.seen.lock().unwrap().unauthorized_requests += 1;
        let challenge = format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"", fake.base);
        return Response::builder().status(401).header("www-authenticate", challenge).body(Body::empty()).unwrap();
    }
    let request: Value = serde_json::from_slice(&body).unwrap();
    let id = request["id"].clone();
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "stand-in", "version": "0" }
        }),
        Some("tools/list") => json!({ "tools": [{
            "name": "ping",
            "description": "Answer pong",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        }]}),
        Some("tools/call") => json!({
            "content": [{ "type": "text", "text": format!("pong for {}", bearer.unwrap()) }],
            "isError": false
        }),
        _ if id.is_null() => return Response::builder().status(202).body(Body::empty()).unwrap(),
        _ => {
            let error = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } });
            return json_response(StatusCode::OK, error);
        }
    };
    json_response(StatusCode::OK, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

async fn resource_metadata(State(fake): State<Shared>) -> Json<Value> {
    Json(json!({ "resource": format!("{}/mcp", fake.base), "authorization_servers": [fake.base] }))
}

async fn server_metadata(State(fake): State<Shared>) -> Json<Value> {
    let base = &fake.base;
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

async fn register(State(fake): State<Shared>, Json(body): Json<Value>) -> Response<Body> {
    let redirect_uris = body["redirect_uris"].clone();
    fake.seen.lock().unwrap().registrations.push(body);
    json_response(StatusCode::CREATED, json!({ "client_id": "client-1", "redirect_uris": redirect_uris }))
}

/// The "login page": approves at once and redirects back, as a browser would be told to.
async fn authorize(State(fake): State<Shared>, Query(query): Query<HashMap<String, String>>) -> Response<Body> {
    let mut seen = fake.seen.lock().unwrap();
    let code = format!("code-{}", seen.codes.len() + 1);
    seen.codes.insert(code.clone(), (query["code_challenge"].clone(), query["redirect_uri"].clone()));
    let location = format!("{}?code={code}&state={}", query["redirect_uri"], query["state"]);
    seen.authorize_queries.push(query);
    Response::builder().status(302).header("location", location).body(Body::empty()).unwrap()
}

async fn token(State(fake): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response<Body> {
    let mut seen = fake.seen.lock().unwrap();
    let grant = form.get("grant_type").cloned().unwrap_or_default();
    seen.grants.push(grant.clone());
    let refused = |why: &str| json_response(StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant", "error_description": why }));
    match grant.as_str() {
        "authorization_code" => {
            let Some((challenge, redirect_uri)) = form.get("code").and_then(|c| seen.codes.remove(c)) else {
                return refused("unknown code");
            };
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            if computed != challenge {
                return refused("PKCE verifier does not match the challenge");
            }
            if form.get("redirect_uri") != Some(&redirect_uri) {
                return refused("redirect_uri changed");
            }
        }
        "refresh_token" => {
            if !form.get("refresh_token").is_some_and(|t| t.starts_with("refresh-")) {
                return refused("unknown refresh token");
            }
        }
        _ => return refused("unsupported grant"),
    }
    let n = seen.tokens.len() + 1;
    seen.tokens.push(format!("access-{n}"));
    json_response(
        StatusCode::OK,
        json!({
            "access_token": format!("access-{n}"),
            "token_type": "Bearer",
            "expires_in": fake.expires_in,
            "refresh_token": format!("refresh-{n}")
        }),
    )
}

async fn spawn_fake(expires_in: u64) -> Shared {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let fake = Arc::new(Fake { base, expires_in, seen: Mutex::new(Seen::default()) });
    let router = Router::new()
        .route("/mcp", post(mcp))
        .route("/.well-known/oauth-protected-resource", get(resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(server_metadata))
        .route("/register", post(register))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    fake
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    tokens: Arc<MemoryTokenStore>,
}

impl Fixture {
    fn new(toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        std::fs::write(&path, toml).unwrap();
        Self { _dir: dir, path, tokens: Arc::new(MemoryTokenStore::new()) }
    }

    async fn start(&self, login_timeout: Duration) -> Arc<McpHost> {
        let options = HostOptions {
            config_path: self.path.clone(),
            tokens: self.tokens.clone(),
            login_timeout,
            reconnect: ReconnectPolicy::default(),
            tools_refresh_interval: Duration::from_secs(1),
        };
        McpHost::start_with(&Config::default(), options).await.unwrap()
    }
}

fn ctx() -> ToolCtx {
    ToolCtx { session: "s".into(), cwd: Path::new("/").into(), cancel: CancellationToken::new() }
}

/// Do what the user's browser does: open the login address, follow the redirect to the
/// loopback listener. Returns the redirect target.
async fn browse(auth_url: &str) -> String {
    let no_redirects = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let page = no_redirects.get(auth_url).send().await.unwrap();
    assert_eq!(page.status().as_u16(), 302);
    let location = page.headers()["location"].to_str().unwrap().to_string();
    let landed = reqwest::get(&location).await.unwrap();
    assert_eq!(landed.status().as_u16(), 200);
    assert!(landed.text().await.unwrap().contains("logged in"));
    location
}

async fn log_in(host: &Arc<McpHost>, name: &str) -> (String, String) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let login = tokio::spawn({
        let host = host.clone();
        let name = name.to_string();
        async move { host.login(&name, tx).await }
    });
    let auth_url = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().expect("an auth URL");
    let location = browse(&auth_url).await;
    tokio::time::timeout(Duration::from_secs(10), login).await.unwrap().unwrap().unwrap();
    (auth_url, location)
}

#[tokio::test]
async fn login_then_use_a_remote_server() {
    let fake = spawn_fake(3600).await;
    let fx = Fixture::new(&format!("[servers.remote]\nurl = \"{}/mcp\"\n", fake.base));
    let host = fx.start(Duration::from_secs(10)).await;

    // Without a token the server answers 401: listed as needing a login, with the command to run.
    let list = host.list().await;
    assert_eq!((list[0].state.as_str(), list[0].transport.as_str(), list[0].tools), ("needs_login", "http", 0));
    assert!(list[0].detail.as_deref().unwrap().contains("omakai mcp login remote"), "{:?}", list[0].detail);
    assert!(host.tools().await.is_empty());
    assert!(fx.tokens.load("remote").await.unwrap().is_none());

    let (auth_url, location) = log_in(&host, "remote").await;

    // The address sent to the client is the server's authorization endpoint, with PKCE and a
    // loopback redirect on a random port.
    assert!(auth_url.starts_with(&format!("{}/authorize?", fake.base)), "{auth_url}");
    assert!(location.starts_with("http://127.0.0.1:") && location.contains("/callback?code=code-1&state="), "{location}");
    {
        let seen = fake.seen.lock().unwrap();
        let query = &seen.authorize_queries[0];
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], "client-1");
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(query["code_challenge"].len() >= 43, "{query:?}");
        let redirect = &query["redirect_uri"];
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"), "{redirect}");
        assert_ne!(redirect, &format!("{}/callback", fake.base));
        assert_eq!(query.get("resource").map(String::as_str), Some(format!("{}/mcp", fake.base).as_str()));
        // Registered dynamically, as Omakai, with that same redirect.
        assert_eq!(seen.registrations.len(), 1);
        assert_eq!(seen.registrations[0]["client_name"], "Omakai");
        assert_eq!(seen.registrations[0]["redirect_uris"][0], redirect.as_str());
        // The code was exchanged once, and the PKCE check on the stand-in passed.
        assert_eq!(seen.grants, ["authorization_code"]);
        assert_eq!(seen.tokens, ["access-1"]);
    }

    // Logged in: connected, tools listed and callable with the token.
    let list = host.list().await;
    assert_eq!((list[0].state.as_str(), list[0].tools, list[0].detail.clone()), ("connected", 1, None));
    let tools = host.tools().await;
    assert_eq!(tools[0].spec().name, "remote__ping");
    assert_eq!(tools[0].risk(&json!({})).risk, Risk::ReadOnly);
    let out = tools[0].call(json!({}), &ctx()).await;
    assert_eq!((out.content.as_str(), out.is_error), ("pong for access-1", false));

    // The tokens went to the token store, and nowhere near mcp.toml.
    let stored = fx.tokens.load("remote").await.unwrap().expect("stored login");
    assert!(stored.contains("access-1") && stored.contains("refresh-1") && stored.contains(&fake.base), "{stored}");
    assert!(!std::fs::read_to_string(&fx.path).unwrap().contains("access-1"));

    // A new host (a daemon restart) connects with the stored login: no browser, no new code.
    let second = fx.start(Duration::from_secs(10)).await;
    assert_eq!(second.list().await[0].state, "connected");
    let out = second.tools().await[0].call(json!({}), &ctx()).await;
    assert_eq!(out.content, "pong for access-1");
    assert_eq!(fake.seen.lock().unwrap().grants, ["authorization_code"]);
    second.shutdown().await;

    // Removing the server forgets the login.
    host.remove("remote").await.unwrap();
    assert!(fx.tokens.load("remote").await.unwrap().is_none());
    host.shutdown().await;
}

#[tokio::test]
async fn expired_tokens_are_refreshed_and_saved() {
    // Every token is already expired when issued, so each new connection has to refresh.
    let fake = spawn_fake(0).await;
    let fx = Fixture::new(&format!("[servers.remote]\nurl = \"{}/mcp\"\n", fake.base));
    let host = fx.start(Duration::from_secs(10)).await;
    log_in(&host, "remote").await;
    assert_eq!(host.list().await[0].state, "connected");
    host.shutdown().await;

    let second = fx.start(Duration::from_secs(10)).await;
    assert_eq!(second.list().await[0].state, "connected", "{:?}", second.list().await);
    let out = second.tools().await[0].call(json!({}), &ctx()).await;
    assert!(!out.is_error, "{out:?}");

    let newest = {
        let seen = fake.seen.lock().unwrap();
        assert!(seen.grants.iter().any(|g| g == "refresh_token"), "{:?}", seen.grants);
        assert_eq!(seen.grants.iter().filter(|g| *g == "authorization_code").count(), 1);
        seen.tokens.last().unwrap().clone()
    };
    assert_ne!(newest, "access-1");
    // The refreshed token replaced the old one in the store (refresh tokens rotate).
    let stored = fx.tokens.load("remote").await.unwrap().unwrap();
    assert!(stored.contains(&newest), "{stored} should hold {newest}");
    second.shutdown().await;
}

#[tokio::test]
async fn login_gives_up_when_nobody_comes_back() {
    let fake = spawn_fake(3600).await;
    let fx = Fixture::new(&format!("[servers.remote]\nurl = \"{}/mcp\"\n", fake.base));
    let host = fx.start(Duration::from_millis(300)).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let login = tokio::spawn({
        let host = host.clone();
        async move { host.login("remote", tx).await }
    });
    assert!(rx.recv().await.unwrap().contains("/authorize?"));
    let error = login.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("omakai mcp login remote"), "{error}");
    assert_eq!(host.list().await[0].state, "needs_login");
    assert!(fx.tokens.load("remote").await.unwrap().is_none());
}

#[tokio::test]
async fn login_only_applies_to_remote_servers() {
    let fake = spawn_fake(3600).await;
    let toml = format!(
        "[servers.local]\ncommand = \"/nonexistent/omakai-no-such-server\"\n\n[servers.off]\nurl = \"{}/mcp\"\nenabled = false\n",
        fake.base
    );
    let fx = Fixture::new(&toml);
    let host = fx.start(Duration::from_secs(1)).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);

    let error = host.login("local", tx.clone()).await.unwrap_err().to_string();
    assert!(error.contains("local command"), "{error}");
    let error = host.login("off", tx.clone()).await.unwrap_err().to_string();
    assert!(error.contains("omakai mcp enable off"), "{error}");
    let error = host.login("nope", tx).await.unwrap_err().to_string();
    assert!(error.contains("nope") && error.contains("local"), "{error}");
}

#[tokio::test]
async fn a_server_without_oauth_explains_itself() {
    // Answers 401 but publishes no OAuth metadata and no registration endpoint.
    let router = Router::new().route(
        "/mcp",
        post(|| async { Response::builder().status(401).header("www-authenticate", "Bearer").body(Body::empty()).unwrap() }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let fx = Fixture::new(&format!("[servers.remote]\nurl = \"{base}/mcp\"\n"));
    let host = fx.start(Duration::from_secs(2)).await;
    assert_eq!(host.list().await[0].state, "needs_login");
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let error = host.login("remote", tx).await.unwrap_err().to_string();
    assert!(error.contains("remote"), "{error}");
    println!("login error for a server without OAuth: {error}");
}
