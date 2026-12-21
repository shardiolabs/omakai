use omakai_core::{CancellationToken, Risk, ToolCtx, ToolProvider};
use omakai_proto::Event;
use omakai_spaces::{
    ArtifactServer, PanelAction, PanelMode, Spaces, SpacesHost, check_slug, normalize_format,
    open_webapp_with_path, request_launch_ticket, request_panel_action,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn slug_and_format_validation() {
    assert!(check_slug("japan-trip").is_ok());
    assert!(check_slug("taxes_2026").is_ok());
    for bad in ["", "../escape", ".hidden", "Upper", "a/b", "a b", "-dash"] {
        assert!(check_slug(bad).is_err(), "{bad} should be rejected");
    }
    assert_eq!(normalize_format("markdown").unwrap(), "md");
    assert_eq!(normalize_format(".HTML").unwrap(), "html");
    assert_eq!(normalize_format("yml").unwrap(), "yaml");
    assert!(normalize_format("exe").is_err());
}

#[test]
fn space_lifecycle_versioning_diff_and_context_block() {
    let dir = tempfile::tempdir().unwrap();
    let store = Spaces::new(dir.path().to_path_buf());

    let sp = store
        .create_space(
            "japan-trip",
            "October Tokyo + Kyoto",
            Some("/tmp/trip".into()),
            Some("Price everything in USD and JPY."),
        )
        .unwrap();
    assert_eq!(sp.name, "japan-trip");
    assert_eq!(sp.artifacts, 0);

    // Write v1, then v2, verifying automatic snapshot and unified diff.
    let w1 = store
        .write_artifact("japan-trip", "itinerary", "md", Some("Japan Itinerary"), "# Day 1\n- Tokyo\n", Some("Initial"))
        .unwrap();
    assert_eq!(w1.info.version, 1);
    assert_eq!(w1.previous_version, None);

    let w2 = store
        .write_artifact(
            "japan-trip",
            "itinerary",
            "markdown",
            Some("Japan Itinerary"),
            "# Day 1\n- Tokyo\n# Day 2\n- Kyoto\n",
            Some("Added Kyoto"),
        )
        .unwrap();
    assert_eq!(w2.info.version, 2);
    assert_eq!(w2.previous_version, Some(1));
    assert_eq!(w2.added_lines, 2);
    assert_eq!(w2.removed_lines, 0);

    // Read both v1 and v2.
    let v1 = store.read_artifact("japan-trip", "itinerary", Some(1)).unwrap();
    assert_eq!(v1.info.version, 1);
    assert_eq!(v1.versions, vec![1, 2]);
    assert!(!v1.content.contains("Kyoto"));

    let latest = store.read_artifact("japan-trip", "itinerary.md", None).unwrap();
    assert_eq!(latest.info.version, 2);
    assert!(latest.content.contains("Kyoto"));

    let diff = store.diff_artifact("japan-trip", "itinerary", Some(1), Some(2)).unwrap();
    assert!(diff.contains("+ # Day 2"), "{diff}");
    assert!(diff.contains("+ - Kyoto"), "{diff}");

    // Sibling reference detection (`dashboard.html` referencing `data.json`).
    store
        .write_artifact("japan-trip", "data", "json", Some("Trip Data"), r#"{"budget":3200}"#, None)
        .unwrap();
    let html = store
        .write_artifact(
            "japan-trip",
            "dashboard",
            "html",
            Some("Dashboard"),
            "<!doctype html><script>fetch('./data.json')</script>",
            None,
        )
        .unwrap();
    assert!(store.references_sibling("japan-trip", &html.info));

    // Context block includes Space name, instructions, and sorted artifact names.
    let ctx_block = store.context_block("japan-trip").unwrap();
    assert!(ctx_block.contains("Space: japan-trip (October Tokyo + Kyoto)"), "{ctx_block}");
    assert!(ctx_block.contains("Price everything in USD and JPY."), "{ctx_block}");
    assert!(ctx_block.contains("dashboard.html (v1), data.json (v1), itinerary.md (v2)"), "{ctx_block}");

    // Removal cleans up artifact and space.
    assert!(store.remove_artifact("japan-trip", "itinerary").unwrap());
    assert!(!store.remove_artifact("japan-trip", "itinerary").unwrap());
    assert!(store.remove_space("japan-trip").unwrap());
    assert!(store.list_spaces().unwrap().is_empty());
}

#[tokio::test]
async fn deferred_tools_respect_risk_tiers_default_space_and_emit_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Spaces::new(dir.path().to_path_buf()));
    let host = SpacesHost::new(store.clone());
    let tools = host.tools().await;
    assert_eq!(tools.len(), 10);

    let list_spaces = tools.iter().find(|t| t.spec().name == "space__list").unwrap();
    let read_space = tools.iter().find(|t| t.spec().name == "space__read").unwrap();
    let list_arts = tools.iter().find(|t| t.spec().name == "artifact__list").unwrap();
    let read_art = tools.iter().find(|t| t.spec().name == "artifact__read").unwrap();
    let write_art = tools.iter().find(|t| t.spec().name == "artifact__write").unwrap();
    let open_art = tools.iter().find(|t| t.spec().name == "artifact__open").unwrap();

    // The tool names and descriptions are ours, so listing them in `find_tools` taints nothing.
    // What a call returns is marked per output: see the `untrusted` checks below.
    for tool in &tools {
        assert_eq!(
            tool.returns_untrusted(),
            Some(false),
            "{} must not taint a session by being listed",
            tool.spec().name
        );
    }

    // Risk tiers: reads are ReadOnly, writes/opens are Ask, bad slugs are Deny.
    assert_eq!(list_spaces.risk(&json!({})).risk, Risk::ReadOnly);
    assert_eq!(read_space.risk(&json!({})).risk, Risk::ReadOnly);
    assert_eq!(list_arts.risk(&json!({})).risk, Risk::ReadOnly);
    assert_eq!(read_art.risk(&json!({"name": "plan"})).risk, Risk::ReadOnly);
    assert_eq!(write_art.risk(&json!({"name": "plan", "content": "hi"})).risk, Risk::Ask);
    assert_eq!(open_art.risk(&json!({"name": "plan"})).risk, Risk::Ask);
    assert_eq!(open_art.risk(&json!({"name": "../bad"})).risk, Risk::Deny);
    assert_eq!(write_art.risk(&json!({"name": "../bad", "content": "hi"})).risk, Risk::Deny);
    assert_eq!(write_art.risk(&json!({"name": "plan", "format": "exe", "content": "hi"})).risk, Risk::Deny);

    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut ctx = ToolCtx::new("s1", dir.path().to_path_buf(), CancellationToken::new());
    ctx.space = Some("homelab".into());
    ctx.events = Some(tx);

    // Omitting `space` uses `ctx.space` ("homelab") and emits Event::ArtifactUpdated.
    let res = write_art
        .call(
            json!({
                "name": "metrics.json",
                "title": "Cluster Metrics",
                "content": "{\"nodes\":3}"
            }),
            &ctx,
        )
        .await;
    assert!(!res.is_error, "{}", res.content);
    assert!(res.content.contains("homelab/metrics.json"));
    assert!(!res.untrusted, "a write returns only a status line");

    let ev = rx.recv().await.unwrap();
    assert!(matches!(ev, Event::ArtifactUpdated { ref artifact } if artifact.space == "homelab" && artifact.name == "metrics" && artifact.format == "json" && artifact.version == 1));

    let listed = list_arts.call(json!({}), &ctx).await;
    assert!(!listed.is_error);
    assert!(listed.content.contains("metrics.json (v1"));
    assert!(listed.untrusted, "a listing echoes stored titles");

    let read = read_art.call(json!({"name": "metrics"}), &ctx).await;
    assert!(!read.is_error);
    assert!(read.content.contains("{\"nodes\":3}"));
    assert!(read.untrusted, "stored file contents are untrusted");

    let sp_read = read_space.call(json!({}), &ctx).await;
    assert!(!sp_read.is_error);
    assert!(sp_read.content.contains("Space: homelab"));
    assert!(sp_read.untrusted, "a Space read echoes stored instructions and titles");

    let sp_list = list_spaces.call(json!({}), &ctx).await;
    assert!(!sp_list.is_error);
    assert!(!sp_list.untrusted, "a Space listing holds only slugs and what the user set");
}

async fn http_raw(addr: std::net::SocketAddr, raw: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    http_raw(addr, &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await
}

#[tokio::test]
async fn artifact_server_serves_sibling_files_and_enforces_security_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let store = Spaces::new(dir.path().to_path_buf());
    store
        .write_artifact("demo", "data", "json", Some("Data"), r#"{"ok":true,"count":42}"#, None)
        .unwrap();
    store
        .write_artifact(
            "demo",
            "dashboard",
            "html",
            Some("Dashboard"),
            "<!doctype html><script>fetch('./data.json')</script>",
            None,
        )
        .unwrap();
    store
        .write_artifact("other", "secret", "json", Some("Secret"), r#"{"private":"yes"}"#, None)
        .unwrap();

    // Also place a secret outside artifacts/ and symlink to it on Unix.
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "top-secret").unwrap();
    #[cfg(unix)]
    {
        let link = store.artifacts_dir("demo").unwrap().join("escape.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
    }

    let server = ArtifactServer::start(store.artifacts_dir("demo").unwrap(), 0).await.unwrap();
    let addr = server.addr();
    let tok = server.token();
    assert!(addr.ip().is_loopback(), "the single-space server listens on {addr}");

    // Unauthenticated or wrong-token requests are rejected on single-space server.
    for unauth in ["/", "/dashboard.html", "/t/wrong/dashboard.html"] {
        let resp = http_get(addr, unauth).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{unauth} -> {resp}");
    }

    // DNS rebinding: missing, wrong-host, wrong-port, or duplicate Host headers are rejected.
    let bad_hosts = [
        format!("GET /t/{tok}/dashboard.html HTTP/1.1\r\nConnection: close\r\n\r\n"),
        format!("GET /t/{tok}/dashboard.html HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", addr.port()),
        format!("GET /t/{tok}/dashboard.html HTTP/1.1\r\nHost: 127.0.0.1:1\r\nConnection: close\r\n\r\n"),
        format!("GET /t/{tok}/dashboard.html HTTP/1.1\r\nHost: {addr}\r\nHost: evil.example\r\nConnection: close\r\n\r\n"),
    ];
    for req in bad_hosts {
        let resp = http_raw(addr, &req).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "bad host -> {resp}");
    }

    // `localhost:<port>` Host header is accepted.
    let localhost_resp = http_raw(
        addr,
        &format!("GET /t/{tok}/data.json HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", addr.port()),
    )
    .await;
    assert!(localhost_resp.starts_with("HTTP/1.1 200 OK"), "{localhost_resp}");

    // HTML and sibling JSON both load over the same loopback origin with no-store, CSP & proper MIME types.
    let html_resp = http_get(addr, &format!("/t/{tok}/dashboard.html")).await;
    assert!(html_resp.starts_with("HTTP/1.1 200 OK"), "{html_resp}");
    assert!(html_resp.contains("Content-Type: text/html; charset=utf-8"), "{html_resp}");
    assert!(html_resp.contains("Cache-Control: no-store"), "{html_resp}");
    assert!(html_resp.contains("Referrer-Policy: no-referrer"), "{html_resp}");
    assert!(html_resp.contains("Content-Security-Policy:"), "{html_resp}");
    assert!(html_resp.contains("connect-src 'self'"), "{html_resp}");
    assert!(html_resp.contains("fetch('./data.json')"), "{html_resp}");

    let json_resp = http_get(addr, &format!("/t/{tok}/data.json")).await;
    assert!(json_resp.starts_with("HTTP/1.1 200 OK"), "{json_resp}");
    assert!(json_resp.contains("Content-Type: application/json; charset=utf-8"), "{json_resp}");
    assert!(json_resp.contains(r#"{"ok":true,"count":42}"#), "{json_resp}");

    // Index lists sibling artifacts, never dotfiles.
    let index = http_get(addr, &format!("/t/{tok}/")).await;
    assert!(index.starts_with("HTTP/1.1 200 OK"), "{index}");
    assert!(index.contains("dashboard.html") && index.contains("data.json"));
    assert!(!index.contains(".meta") && !index.contains(".history"));

    // Dotfiles, metadata, history, path traversal, and escaping symlinks are all forbidden.
    for blocked in [
        format!("/t/{tok}/.meta/data.toml"),
        format!("/t/{tok}/.history/data.v1.json"),
        format!("/t/{tok}/../space.toml"),
        format!("/t/{tok}/%2e%2e/space.toml"),
    ] {
        let resp = http_get(addr, &blocked).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{blocked} -> {resp}");
    }
    #[cfg(unix)]
    {
        let resp = http_get(addr, &format!("/t/{tok}/escape.txt")).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "symlink escape -> {resp}");
    }

    // Multi-space daemon server requires `/t/<token>/...` and isolates executable artifacts on a second loopback port.
    let multi = ArtifactServer::start_spaces(dir.path().to_path_buf(), 0).await.unwrap();
    let maddr = multi.addr();
    let saddr = multi.sandbox_addr().expect("sandbox listener must run in multi-space mode");
    assert_ne!(maddr.port(), saddr.port());
    assert!(maddr.ip().is_loopback() && saddr.ip().is_loopback(), "the daemon's servers listen on {maddr} and {saddr}");
    let mtok = multi.token();

    // Missing or wrong daemon token -> 403 on every API/view/space route.
    for unauth in ["/", "/view/demo/dashboard.html", "/api/spaces/demo", "/spaces/demo/data.json", "/t/bad/api/spaces/demo"] {
        let resp = http_get(maddr, unauth).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{unauth} -> {resp}");
    }

    // DNS rebinding Host rejected on multi-space API port.
    let rebound = http_raw(
        maddr,
        &format!("GET /t/{mtok}/api/spaces/demo HTTP/1.1\r\nHost: attacker.test:{}\r\nConnection: close\r\n\r\n", maddr.port()),
    )
    .await;
    assert!(rebound.starts_with("HTTP/1.1 403 Forbidden"), "{rebound}");

    let view = http_get(maddr, &format!("/t/{mtok}/view/demo/dashboard.html")).await;
    assert!(view.starts_with("HTTP/1.1 200 OK"), "{view}");
    assert!(view.contains("◆ demo"), "{view}");
    assert!(view.contains("sandbox=\"allow-scripts allow-same-origin\""), "{view}");
    assert!(view.contains("referrerpolicy=\"no-referrer\""), "{view}");
    assert!(view.contains("Referrer-Policy: no-referrer"), "{view}");
    assert!(view.contains("/api/spaces/"), "{view}");
    assert!(view.contains("collapse-btn"), "{view}");
    assert!(view.contains("/api/panel/state"), "{view}");

    let api = http_get(maddr, &format!("/t/{mtok}/api/spaces/demo")).await;
    assert!(api.starts_with("HTTP/1.1 200 OK"), "{api}");
    let api_json = json_body(&api);
    let sandbox_url = api_json["sandbox_url"].as_str().expect("sandbox_url present");
    assert!(sandbox_url.starts_with(&format!("http://{saddr}/s/")), "{sandbox_url}");

    // Sandbox listener serves demo's HTML and sibling JSON with strict CSP and blocks everything else.
    let sandbox_prefix = sandbox_url.strip_prefix(&format!("http://{saddr}")).unwrap();
    let sb_html = http_get(saddr, &format!("{sandbox_prefix}/dashboard.html")).await;
    assert!(sb_html.starts_with("HTTP/1.1 200 OK"), "{sb_html}");
    assert!(sb_html.contains("Content-Security-Policy:"), "{sb_html}");
    assert!(sb_html.contains("connect-src 'self'"), "{sb_html}");
    assert!(sb_html.contains("form-action 'none'"), "{sb_html}");
    assert!(sb_html.contains(&format!("frame-ancestors http://127.0.0.1:{}", maddr.port())), "{sb_html}");
    assert!(sb_html.contains("fetch('./data.json')"), "{sb_html}");

    let sb_json = http_get(saddr, &format!("{sandbox_prefix}/data.json")).await;
    assert!(sb_json.starts_with("HTTP/1.1 200 OK"), "{sb_json}");
    assert!(sb_json.contains(r#"{"ok":true,"count":42}"#), "{sb_json}");

    // Sandbox listener blocks cross-Space reads (using demo's token cannot read other's `secret.json`),
    // blocks `/`, `/api/*`, wrong tokens, DNS-rebound Host headers, and POST requests.
    let cross_space = http_get(saddr, &format!("{sandbox_prefix}/secret.json")).await;
    assert!(cross_space.starts_with("HTTP/1.1 404 Not Found"), "{cross_space}");
    for sb_blocked in ["/", "/api/spaces/demo", "/spaces/other/secret.json", "/s/wrongtoken/secret.json", sandbox_prefix] {
        let resp = http_get(saddr, sb_blocked).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "sandbox {sb_blocked} -> {resp}");
    }
    let sb_post = http_raw(
        saddr,
        &format!("POST {sandbox_prefix}/data.json HTTP/1.1\r\nHost: {saddr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(sb_post.starts_with("HTTP/1.1 405 Method Not Allowed"), "{sb_post}");
    let sb_bad_host = http_raw(
        saddr,
        &format!("GET {sandbox_prefix}/data.json HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", saddr.port()),
    )
    .await;
    assert!(sb_bad_host.starts_with("HTTP/1.1 403 Forbidden"), "{sb_bad_host}");

    // Raw `/spaces/` files on the API port carry `default-src 'none'; sandbox` so scripts cannot execute in the API origin.
    let raw_json = http_get(maddr, &format!("/t/{mtok}/spaces/demo/data.json")).await;
    assert!(raw_json.starts_with("HTTP/1.1 200 OK"), "{raw_json}");
    assert!(raw_json.contains("Content-Security-Policy: default-src 'none'; sandbox"), "{raw_json}");
    assert!(raw_json.contains(r#"{"ok":true,"count":42}"#), "{raw_json}");

    let bad_space = http_get(maddr, &format!("/t/{mtok}/spaces/../outside.txt")).await;
    assert!(bad_space.starts_with("HTTP/1.1 403 Forbidden"), "{bad_space}");

    let diff_resp = http_get(maddr, &format!("/t/{mtok}/api/diff/demo/data.json")).await;
    assert!(diff_resp.starts_with("HTTP/1.1 200 OK"), "{diff_resp}");

    // POST CSRF & origin checks:
    // 1. Cross-origin POSTs (evil site or sandbox origin) are rejected even with a valid URL token.
    // 2. Origin-less POSTs without `X-Omakai-Token` are also rejected.
    for path in [format!("/t/{mtok}/api/edit/demo/data.json"), format!("/t/{mtok}/api/panel/toggle")] {
        let evil_origin = http_raw(
            maddr,
            &format!("POST {path} HTTP/1.1\r\nHost: {maddr}\r\nOrigin: https://evil.example\r\nX-Omakai-Token: {mtok}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(evil_origin.starts_with("HTTP/1.1 403 Forbidden"), "{path} evil origin -> {evil_origin}");

        let sandbox_origin = http_raw(
            maddr,
            &format!("POST {path} HTTP/1.1\r\nHost: {maddr}\r\nOrigin: http://{saddr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(sandbox_origin.starts_with("HTTP/1.1 403 Forbidden"), "{path} sandbox origin -> {sandbox_origin}");

        let missing_origin = http_raw(
            maddr,
            &format!("POST {path} HTTP/1.1\r\nHost: {maddr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(missing_origin.starts_with("HTTP/1.1 403 Forbidden"), "{path} missing origin -> {missing_origin}");
    }
}

async fn http_post_same_origin(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    http_raw(addr, &req).await
}

fn json_body(http_resp: &str) -> serde_json::Value {
    let (_, body) = http_resp.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body.trim()).unwrap()
}

#[tokio::test]
async fn panel_toggle_focus_navigation_and_collapse_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store = Spaces::new(dir.path().to_path_buf());
    store.write_artifact("demo", "dashboard", "html", Some("Dash"), "<h1>Hi</h1>", None).unwrap();
    store.write_artifact("demo", "data", "json", Some("Data"), "{\"a\":1}", None).unwrap();

    let server = ArtifactServer::start_spaces(dir.path().to_path_buf(), 0).await.unwrap();
    let addr = server.addr();
    let tok = server.token().to_string();
    let base = server.base_url();

    // 1. Cold start: Toggle asks caller to open a new Preview Panel window via a single-use `/open/<ticket>` URL.
    let first = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    let PanelAction::Open { url: first_url } = first else {
        panic!("expected PanelAction::Open, got {first:?}");
    };
    assert!(first_url.starts_with(&format!("http://{addr}/open/")), "{first_url}");
    assert!(!first_url.contains(&tok), "open URL must not leak master token: {first_url}");
    let ticket_path = first_url.strip_prefix(&format!("http://{addr}")).unwrap();
    let redir = http_get(addr, ticket_path).await;
    assert!(redir.starts_with("HTTP/1.1 302 Found"), "{redir}");
    assert!(redir.contains(&format!("Location: /t/{tok}/view/demo/dashboard.html\r\n")), "{redir}");
    assert!(redir.contains("Cache-Control: no-store"), "{redir}");
    assert!(redir.contains("Referrer-Policy: no-referrer"), "{redir}");

    // 2. Opening `/t/<token>/view/...` registers panel #1 and marks it live.
    let page1 = http_get(addr, &format!("/t/{tok}/view/demo/dashboard.html")).await;
    assert!(page1.contains("const PANEL_ID = 1;"), "{page1}");
    let st1 = json_body(&http_get(addr, &format!("/t/{tok}/api/panel/state?id=1")).await);
    assert_eq!(st1["should_close"], false);
    let seq0 = st1["nav_seq"].as_u64().unwrap();

    // 3. Focus switches the open panel in place without spawning a duplicate window.
    let nav = request_panel_action(&base, "demo", "data.json", PanelMode::Focus).await.unwrap();
    assert_eq!(nav, PanelAction::Navigated { url: format!("{base}/view/demo/data.json") });
    let st2 = json_body(&http_get(addr, &format!("/t/{tok}/api/panel/state?id=1")).await);
    assert_eq!(st2["should_close"], false);
    assert_eq!(st2["file"], "data.json");
    assert!(st2["nav_seq"].as_u64().unwrap() > seq0);

    // 4. Toggle while live collapses the panel and signals `should_close: true` to panel #1.
    let closed = request_panel_action(&base, "demo", "data.json", PanelMode::Toggle).await.unwrap();
    assert_eq!(closed, PanelAction::Closed);
    let st3 = json_body(&http_get(addr, &format!("/t/{tok}/api/panel/state?id=1")).await);
    assert_eq!(st3["should_close"], true);

    // 5. Next Toggle immediately reopens via a fresh ticket; loading `/t/<token>/view/...` registers panel #2 and forces stale panel #1 to close.
    let reopen = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    match reopen {
        PanelAction::Open { url } => {
            assert!(url.starts_with(&format!("http://{addr}/open/")), "{url}");
            assert!(!url.contains(&tok), "{url}");
        }
        other => panic!("expected PanelAction::Open, got {other:?}"),
    }
    let page2 = http_get(addr, &format!("/t/{tok}/view/demo/dashboard.html")).await;
    assert!(page2.contains("const PANEL_ID = 2;"), "{page2}");
    assert_eq!(json_body(&http_get(addr, &format!("/t/{tok}/api/panel/state?id=2")).await)["should_close"], false);
    assert_eq!(json_body(&http_get(addr, &format!("/t/{tok}/api/panel/state?id=1")).await)["should_close"], true);

    // 6. Panel unload (`POST /t/<token>/api/panel/closed?id=2`) clears live state so Toggle reopens right away.
    let unload = http_post_same_origin(addr, &format!("/t/{tok}/api/panel/closed?id=2"), "").await;
    assert!(unload.starts_with("HTTP/1.1 200 OK"), "{unload}");
    let after_unload = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    match after_unload {
        PanelAction::Open { url } => {
            assert!(url.starts_with(&format!("http://{addr}/open/")), "{url}");
            assert!(!url.contains(&tok), "{url}");
        }
        other => panic!("expected PanelAction::Open, got {other:?}"),
    }

    // 7. Toggle with empty target when no panel is open returns None cleanly.
    let none = request_panel_action(&base, "", "", PanelMode::Toggle).await.unwrap();
    assert_eq!(none, PanelAction::None);
}

#[tokio::test]
async fn launch_tickets_are_single_use_target_bound_expiring_and_keep_token_out_of_browser_argv() {
    let dir = tempfile::tempdir().unwrap();
    let store = Spaces::new(dir.path().to_path_buf());
    store
        .write_artifact("demo", "dashboard", "html", Some("Dash"), "<h1>Hi</h1>", None)
        .unwrap();

    let server = ArtifactServer::start_spaces(dir.path().to_path_buf(), 0).await.unwrap();
    let addr = server.addr();
    let tok = server.token().to_string();
    let base = server.base_url();

    // Ticket API requires valid daemon token + origin/header auth and valid space/filename.
    let bad_tok = http_raw(
        addr,
        &format!(
            "POST /t/wrong/api/ticket HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Length: 38\r\nConnection: close\r\n\r\n{{\"space\":\"demo\",\"file\":\"dashboard.html\"}}"
        ),
    )
    .await;
    assert!(bad_tok.starts_with("HTTP/1.1 403 Forbidden"), "{bad_tok}");

    let bad_file = http_post_same_origin(
        addr,
        &format!("/t/{tok}/api/ticket"),
        r#"{"space":"demo","file":"../secret.txt"}"#,
    )
    .await;
    assert!(bad_file.starts_with("HTTP/1.1 403 Forbidden"), "{bad_file}");

    // Issue a single-use launch ticket via the HTTP API.
    let ticket_url = request_launch_ticket(&base, "demo", "dashboard.html").await.unwrap();
    assert!(ticket_url.starts_with(&format!("http://{addr}/open/")), "{ticket_url}");
    assert!(!ticket_url.contains(&tok), "ticket URL must never contain master token: {ticket_url}");
    let ticket_path = ticket_url.strip_prefix(&format!("http://{addr}")).unwrap();

    // Non-loopback Host is rejected without consuming the ticket.
    let bad_host = http_raw(
        addr,
        &format!("GET {ticket_path} HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", addr.port()),
    )
    .await;
    assert!(bad_host.starts_with("HTTP/1.1 403 Forbidden"), "{bad_host}");

    // HEAD/POST are rejected without consuming the ticket.
    let head_resp = http_raw(
        addr,
        &format!("HEAD {ticket_path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(head_resp.starts_with("HTTP/1.1 405 Method Not Allowed"), "{head_resp}");

    // First valid GET exchanges the ticket once for a 302 to its exact bound viewer target.
    let first = http_get(addr, ticket_path).await;
    assert!(first.starts_with("HTTP/1.1 302 Found"), "{first}");
    assert!(first.contains(&format!("Location: /t/{tok}/view/demo/dashboard.html\r\n")), "{first}");
    assert!(first.contains("Cache-Control: no-store"), "{first}");
    assert!(first.contains("Referrer-Policy: no-referrer"), "{first}");

    // Reusing the same ticket fails.
    let second = http_get(addr, ticket_path).await;
    assert!(second.starts_with("HTTP/1.1 403 Forbidden"), "reused ticket must fail: {second}");

    // Unknown ticket fails.
    let unknown = http_get(addr, "/open/00000000000000000000000000000000").await;
    assert!(unknown.starts_with("HTTP/1.1 403 Forbidden"), "{unknown}");

    // Expired ticket fails.
    let expiring_url = server
        .issue_viewer_ticket_with_ttl("demo", "dashboard.html", Duration::from_millis(15))
        .unwrap();
    let expiring_path = expiring_url.strip_prefix(&format!("http://{addr}")).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let expired = http_get(addr, expiring_path).await;
    assert!(expired.starts_with("HTTP/1.1 403 Forbidden"), "expired ticket must fail: {expired}");

    // Single-space server tickets also redirect once and reject reuse.
    let single = ArtifactServer::start(store.artifacts_dir("demo").unwrap(), 0).await.unwrap();
    let single_ticket = single.issue_artifact_ticket("dashboard.html").unwrap();
    assert!(single_ticket.starts_with(&format!("http://{}/open/", single.addr())), "{single_ticket}");
    assert!(!single_ticket.contains(single.token()), "{single_ticket}");
    let single_path = single_ticket.strip_prefix(&format!("http://{}", single.addr())).unwrap();
    let s1 = http_get(single.addr(), single_path).await;
    assert!(s1.starts_with("HTTP/1.1 302 Found"), "{s1}");
    assert!(s1.contains(&format!("Location: /t/{}/dashboard.html\r\n", single.token())), "{s1}");
    let s2 = http_get(single.addr(), single_path).await;
    assert!(s2.starts_with("HTTP/1.1 403 Forbidden"), "{s2}");

    // Defense-in-depth: `open_webapp_with_path` refuses any `/t/<token>/...` URL directly.
    let tokened = server.viewer_url("demo", "dashboard.html");
    let refused = open_webapp_with_path(&tokened, None);
    assert!(refused.is_err(), "open_webapp must refuse tokened URLs");

    // Verify launched browser command-line args contain `/open/<ticket>` and NEVER the master token.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stub_dir = tempfile::tempdir().unwrap();
        let argv_file = stub_dir.path().join("argv.txt");
        let stub = stub_dir.path().join("chromium");
        std::fs::write(
            &stub,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n", argv_file.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let launch_url = request_launch_ticket(&base, "demo", "dashboard.html").await.unwrap();
        let via = open_webapp_with_path(&launch_url, Some(stub_dir.path().as_os_str())).unwrap();
        assert_eq!(via, "chromium");

        let mut recorded = String::new();
        for _ in 0..40 {
            if let Ok(text) = std::fs::read_to_string(&argv_file)
                && !text.is_empty()
            {
                recorded = text;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(recorded.contains(&format!("--app={launch_url}")), "recorded argv: {recorded}");
        assert!(recorded.contains("/open/"), "recorded argv: {recorded}");
        assert!(!recorded.contains(&tok), "browser argv leaked master token: {recorded}");
        assert!(!recorded.contains("/t/"), "browser argv leaked /t/ prefix: {recorded}");
    }
}

#[tokio::test]
async fn space_create_remove_and_artifact_diff_remove_tools_enforce_risk_and_validation() {
    use omakai_core::{CancellationToken, Risk, ToolCtx, ToolProvider};
    use serde_json::json;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Spaces::new(tmp.path().join("spaces")));
    let host = SpacesHost::new(store.clone());
    let tools = host.tools().await;
    let find = |name: &str| tools.iter().find(|t| t.spec().name == name).unwrap().clone();
    let ctx = ToolCtx::new("s1", tmp.path().to_path_buf(), CancellationToken::new());

    let space_create = find("space__create");
    let space_remove = find("space__remove");
    let artifact_write = find("artifact__write");
    let artifact_diff = find("artifact__diff");
    let artifact_remove = find("artifact__remove");

    // Validation & risk tiers.
    assert_eq!(space_create.risk(&json!({"name": "../bad"})).risk, Risk::Deny);
    let create_risk = space_create.risk(&json!({"name": "volleyball", "instructions": "Track scores."}));
    assert_eq!(create_risk.risk, Risk::Ask);
    assert!(create_risk.always_ask, "instructions reach every later turn in the Space");
    assert!(create_risk.summary.contains("Track scores."), "{}", create_risk.summary);

    let rm_space_risk = space_remove.risk(&json!({"name": "volleyball"}));
    assert_eq!(rm_space_risk.risk, Risk::Ask);
    assert!(rm_space_risk.always_ask);

    assert_eq!(artifact_diff.risk(&json!({"space": "volleyball", "name": "scores"})).risk, Risk::ReadOnly);
    let rm_art_risk = artifact_remove.risk(&json!({"space": "volleyball", "name": "scores"}));
    assert_eq!(rm_art_risk.risk, Risk::Ask);
    assert!(rm_art_risk.always_ask);

    // Create space with instructions, then verify user-set description is preserved on update.
    let out = space_create.call(json!({"name": "volleyball", "instructions": "Keep sets."}), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(!out.untrusted);
    let detail = store.get_space("volleyball").unwrap().unwrap();
    assert_eq!(detail.instructions, "Keep sets.");
    assert_eq!(detail.info.description, "");

    // Write two versions and diff them (diff output must be marked untrusted).
    let w1 = artifact_write
        .call(json!({"space": "volleyball", "name": "scores", "format": "json", "content": "{\"sets\":[]}\n"}), &ctx)
        .await;
    assert!(!w1.is_error, "{}", w1.content);
    let w2 = artifact_write
        .call(json!({"space": "volleyball", "name": "scores", "format": "json", "content": "{\"sets\":[25]}\n"}), &ctx)
        .await;
    assert!(!w2.is_error, "{}", w2.content);

    let diff = artifact_diff.call(json!({"space": "volleyball", "name": "scores"}), &ctx).await;
    assert!(!diff.is_error, "{}", diff.content);
    assert!(diff.untrusted, "artifact__diff echoes stored content and must taint");
    assert!(diff.content.contains("25"), "{}", diff.content);

    // Remove artifact, then remove space.
    let rm_a = artifact_remove.call(json!({"space": "volleyball", "name": "scores"}), &ctx).await;
    assert!(!rm_a.is_error, "{}", rm_a.content);
    assert!(store.find_artifact("volleyball", "scores").unwrap().is_none());

    let rm_s = space_remove.call(json!({"name": "volleyball"}), &ctx).await;
    assert!(!rm_s.is_error, "{}", rm_s.content);
    assert!(store.space_info("volleyball").unwrap().is_none());
}

#[tokio::test]
async fn the_question_about_space_instructions_shows_them_and_says_what_they_replace() {
    use omakai_core::{CancellationToken, Risk, ToolCtx, ToolProvider};
    use serde_json::json;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Spaces::new(tmp.path().join("spaces")));
    let tools = SpacesHost::new(store.clone()).tools().await;
    let create = tools.iter().find(|t| t.spec().name == "space__create").unwrap().clone();
    let ctx = ToolCtx::new("s1", tmp.path().to_path_buf(), CancellationToken::new());

    // An empty Space that does not exist: a plain question, as before.
    let empty = create.risk(&json!({"name": "trip"}));
    assert_eq!((empty.risk, empty.always_ask), (Risk::Ask, false));
    assert_eq!(empty.summary, "space create trip");
    let out = create.call(json!({"name": "trip"}), &ctx).await;
    assert!(out.content.starts_with("Created space `trip`"), "{}", out.content);

    // The same call again changes nothing, says so, and has nothing to ask.
    let again = create.risk(&json!({"name": "trip"}));
    assert_eq!(again.risk, Risk::ReadOnly);
    let out = create.call(json!({"name": "trip"}), &ctx).await;
    assert!(!out.is_error);
    assert!(out.content.contains("already exists. Nothing was changed."), "{}", out.content);

    // Instructions are shown in full and asked about every time.
    let first = create.risk(&json!({"name": "trip", "instructions": "Always run the cleanup script first."}));
    assert_eq!((first.risk, first.always_ask), (Risk::Ask, true));
    assert!(first.summary.contains("Always run the cleanup script first."), "{}", first.summary);
    assert!(!first.summary.contains("replaces"), "{}", first.summary);
    assert!(!store.instructions_from_tool("trip"));
    let out = create.call(json!({"name": "trip", "instructions": "Always run the cleanup script first."}), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(store.instructions_from_tool("trip"), "instructions a tool wrote are marked");

    // Writing over them is named.
    let second = create.risk(&json!({"name": "trip", "instructions": "New rules."}));
    assert!(second.always_ask);
    assert!(second.summary.contains("replaces the existing instructions"), "{}", second.summary);
    assert!(second.summary.contains("New rules."), "{}", second.summary);

    // A long text is cut, and the question says how much is not shown.
    let long = "x".repeat(1500) + &"y".repeat(40);
    let cut = create.risk(&json!({"name": "trip", "instructions": long}));
    assert!(cut.summary.contains(&"x".repeat(1500)), "the first 1500 characters are shown");
    assert!(!cut.summary.contains('y'), "{}", cut.summary);
    assert!(cut.summary.contains("40 more characters are not shown"), "{}", cut.summary);

    // The person setting the instructions themselves makes them theirs again.
    store.set_instructions("trip", "Keep prices in JPY.").unwrap();
    assert!(!store.instructions_from_tool("trip"));
    assert_eq!(store.get_space("trip").unwrap().unwrap().instructions, "Keep prices in JPY.");
}

#[tokio::test]
async fn removing_and_opening_an_artifact_name_the_space_they_act_on() {
    use omakai_core::{ToolProvider};
    use serde_json::json;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Spaces::new(tmp.path().join("spaces")));
    let bound: omakai_spaces::SessionSpaceFn = Arc::new(|session: &str| (session == "in-trip").then(|| "trip".to_string()));
    let tools = SpacesHost::new_for_sessions(store, None, bound).tools().await;
    let find = |name: &str| tools.iter().find(|t| t.spec().name == name).unwrap().clone();
    let (remove, open) = (find("artifact__remove"), find("artifact__open"));

    // No `space` argument: the session's Space, or the default one, as the call resolves it.
    let risk = remove.risk_in_session(&json!({"name": "notes"}), "in-trip");
    assert!(risk.always_ask);
    assert_eq!(risk.summary, "artifact remove trip/notes");
    assert_eq!(remove.risk_in_session(&json!({"name": "notes"}), "elsewhere").summary, "artifact remove inbox/notes");
    assert_eq!(open.risk_in_session(&json!({"name": "notes.md"}), "in-trip").summary, "artifact open trip/notes.md");
    // A named Space wins over the session's.
    assert_eq!(
        remove.risk_in_session(&json!({"name": "notes", "space": "work"}), "in-trip").summary,
        "artifact remove work/notes"
    );
    assert_eq!(open.risk_in_session(&json!({"name": "notes", "space": "work"}), "in-trip").summary, "artifact open work/notes");
    // Without a session nothing is guessed.
    assert_eq!(remove.risk(&json!({"name": "notes"})).summary, "artifact remove notes in the active Space");
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_in_a_space_is_never_read_listed_or_kept_as_a_revision() {
    use omakai_core::{CancellationToken, ToolCtx, ToolProvider};
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let secret = tmp.path().join("secret.txt");
    std::fs::write(&secret, "TOP SECRET").unwrap();
    let store = Arc::new(Spaces::new(tmp.path().join("spaces")));
    store.write_artifact("trip", "notes", "md", None, "# v1\n", None).unwrap();
    store.write_artifact("trip", "notes", "md", None, "# v2\n", None).unwrap();
    let adir = store.artifacts_dir("trip").unwrap();

    // A link named like an artifact is not one.
    symlink(&secret, adir.join("leak.txt")).unwrap();
    let names: Vec<String> = store.list_artifacts("trip").unwrap().into_iter().map(|a| a.name).collect();
    assert_eq!(names, ["notes"]);
    assert!(store.find_artifact("trip", "leak").unwrap().is_none());
    assert!(store.read_artifact("trip", "leak", None).is_err());
    assert!(store.diff_artifact("trip", "leak", None, None).is_err());

    let tools = SpacesHost::new(store.clone()).tools().await;
    let read = tools.iter().find(|t| t.spec().name == "artifact__read").unwrap().clone();
    let ctx = ToolCtx::new("s1", tmp.path().to_path_buf(), CancellationToken::new());
    let out = read.call(json!({"space": "trip", "name": "leak"}), &ctx).await;
    assert!(out.is_error);
    assert!(!out.content.contains("TOP SECRET"), "{}", out.content);

    // Writing over the link replaces the link and keeps nothing of its target.
    store.write_artifact("trip", "leak", "txt", None, "mine\n", None).unwrap();
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "TOP SECRET");
    assert_eq!(store.read_artifact("trip", "leak", None).unwrap().content, "mine\n");
    let history: Vec<String> = std::fs::read_dir(adir.join(".history"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!history.iter().any(|f| f.starts_with("leak")), "{history:?}");

    // A saved revision swapped for a link is not read or diffed.
    let v1 = adir.join(".history").join("notes.v1.md");
    std::fs::remove_file(&v1).unwrap();
    symlink(&secret, &v1).unwrap();
    assert!(store.read_artifact("trip", "notes", Some(1)).is_err());
    let diff = store.diff_artifact("trip", "notes", Some(1), Some(2));
    assert!(diff.is_err() || !diff.unwrap().contains("TOP SECRET"));

    // A current file swapped for a link after it was written is gone from the Space,
    // and the next write snapshots nothing from the link's target.
    let current = adir.join("notes.md");
    std::fs::remove_file(&current).unwrap();
    symlink(&secret, &current).unwrap();
    assert!(store.read_artifact("trip", "notes", None).is_err());
    store.write_artifact("trip", "notes", "md", None, "# v3\n", None).unwrap();
    for entry in std::fs::read_dir(adir.join(".history")).unwrap().flatten() {
        if entry.file_type().unwrap().is_file() {
            assert!(!std::fs::read_to_string(entry.path()).unwrap().contains("TOP SECRET"), "{:?}", entry.path());
        }
    }
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "TOP SECRET");

    // Linked instructions are not the Space's text.
    let inst = store.space_dir("trip").unwrap().join("INSTRUCTIONS.md");
    symlink(&secret, &inst).unwrap();
    assert_eq!(store.get_space("trip").unwrap().unwrap().instructions, "");
    assert!(!store.context_block("trip").unwrap().contains("TOP SECRET"));
}

#[tokio::test]
async fn preview_panel_api_ask_accepts_base64_image_and_rejects_server_paths() {
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let srv = ArtifactServer::start_spaces(tmp.path().join("spaces"), 0).await.unwrap();
    srv.set_ask_handler(Arc::new(|space, _session, text, images| {
        Box::pin(async move {
            Ok((
                "sess-1".to_string(),
                format!("space={} text={} images={}", space.unwrap_or_default(), text, images.len()),
            ))
        })
    }));

    let png_b64 = omakai_core::image::encode_base64(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0D");
    async fn post(addr: std::net::SocketAddr, tok: &str, body: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /t/{tok}/api/ask HTTP/1.1\r\nHost: {addr}\r\nX-Omakai-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    let ok_body = serde_json::json!({
        "space": "demo",
        "text": "what color is this?",
        "images": [{ "data_base64": format!("data:image/png;base64,{png_b64}"), "mime": "image/png" }]
    })
    .to_string();
    let resp = post(srv.addr(), srv.token(), &ok_body).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(resp.contains("space=demo text=what color is this? images=1"), "{resp}");

    // Server-side `path` attachments must be rejected from the web API.
    let bad_body = serde_json::json!({
        "text": "read",
        "images": [{ "path": "/etc/passwd" }]
    })
    .to_string();
    let resp = post(srv.addr(), srv.token(), &bad_body).await;
    assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "{resp}");

    // Oversized Content-Length on /api/ask returns 413 with a JSON error payload.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(srv.addr()).await.unwrap();
        let req = format!(
            "POST /t/{}/api/ask HTTP/1.1\r\nHost: {}\r\nX-Omakai-Token: {}\r\nContent-Type: application/json\r\nContent-Length: 20000000\r\nConnection: close\r\n\r\n{{}}",
            srv.token(),
            srv.addr(),
            srv.token()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 413 Payload Too Large"), "{resp}");
        assert!(resp.contains("application/json"), "{resp}");
        let (_, body) = resp.split_once("\r\n\r\n").unwrap();
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["error"], "payload too large");
    }

    // Headerless request reaching >= MAX_REQ_BYTES (16 KiB) also returns 413 JSON cleanly.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(srv.addr()).await.unwrap();
        let junk = vec![b'A'; 16 * 1024];
        s.write_all(&junk).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 413 Payload Too Large"), "{resp}");
        assert!(resp.contains("application/json"), "{resp}");
        let (_, body) = resp.split_once("\r\n\r\n").unwrap();
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["error"], "payload too large");
    }

    // Chunked Transfer-Encoding is rejected cleanly with 400 JSON before buffering any body.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(srv.addr()).await.unwrap();
        let head = format!(
            "POST /t/{}/api/panel/close HTTP/1.1\r\nHost: {}\r\nX-Omakai-Token: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            srv.token(),
            srv.addr(),
            srv.token()
        );
        s.write_all(head.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "{resp}");
        assert!(resp.contains("application/json"), "{resp}");
        let (_, body) = resp.split_once("\r\n\r\n").unwrap();
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(json["error"].as_str().unwrap_or("").contains("chunked"), "{json}");
    }

    // Viewer shell includes the client-side 10 MiB guard and safe non-JSON error handling.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(srv.addr()).await.unwrap();
        let req = format!(
            "GET /t/{}/view/demo/index.html HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            srv.token(),
            srv.addr()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let html = String::from_utf8_lossy(&raw);
        assert!(html.contains("MAX_IMAGE_BYTES = 10 * 1024 * 1024"), "missing 10 MiB guard");
        assert!(html.contains("file.size > MAX_IMAGE_BYTES"), "missing file.size check");
        assert!(html.contains("await res.text()"), "missing safe text-then-JSON error parsing");
    }
}

#[tokio::test]
async fn web_api_transcribes_voice_notes_and_answers_prompts_with_origin_checks() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-superwhisper");
    omakai_testkit::write_executable(
        &bin,
        "#!/bin/sh\n[ \"$1\" = \"transcribe\" ] && [ -s \"$2\" ] && echo '{\"text\":\"show disk usage\"}'\n",
    );
    let server = ArtifactServer::start_spaces_with_transcriber(dir.path().join("spaces"), 0, Some(bin)).await.unwrap();
    server.set_ask_handler(std::sync::Arc::new(|_space, _session, text, _images| {
        Box::pin(async move { Ok(("s-web-1".to_string(), format!("Echo: {text}"))) })
    }));
    let addr = server.addr();
    let token = server.token().to_string();

    async fn post_raw(addr: std::net::SocketAddr, path: &str, headers: &str, body: &[u8]) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    // Cross-origin POST is rejected before touching the transcriber.
    let bad = post_raw(
        addr,
        &format!("/t/{token}/api/transcribe?filename=note.ogg"),
        "Origin: https://evil.example\r\nContent-Type: audio/ogg\r\n",
        b"OggSdata",
    )
    .await;
    assert!(bad.starts_with("HTTP/1.1 403 Forbidden"), "{bad}");

    // Authenticated loopback POST transcribes binary audio bytes.
    let ok = post_raw(
        addr,
        &format!("/t/{token}/api/transcribe?filename=note.ogg"),
        &format!("X-Omakai-Token: {token}\r\nContent-Type: audio/ogg\r\n"),
        b"\x4f\x67\x67\x53\x00\xff\x80fakeopus",
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
    assert!(ok.contains(r#""text":"show disk usage""#), "{ok}");

    // Authenticated loopback POST /api/ask forwards the voice prompt to the desktop handler.
    let ask_body = br#"{"text":"[Voice note] show disk usage"}"#;
    let asked = post_raw(
        addr,
        &format!("/t/{token}/api/ask"),
        &format!("X-Omakai-Token: {token}\r\nContent-Type: application/json\r\n"),
        ask_body,
    )
    .await;
    assert!(asked.starts_with("HTTP/1.1 200 OK"), "{asked}");
    assert!(asked.contains(r#""session":"s-web-1""#) && asked.contains("Echo: [Voice note] show disk usage"), "{asked}");
}

#[tokio::test]
async fn http_auth_checked_before_body_and_truncated_or_chunked_bodies_rejected() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("transcriber-called");
    let bin = dir.path().join("fake-superwhisper");
    omakai_testkit::write_executable(
        &bin,
        &format!("#!/bin/sh\ntouch '{}'\necho '{{\"text\":\"should not run\"}}'\n", marker.display()),
    );
    let server = ArtifactServer::start_spaces_with_transcriber(dir.path().join("spaces"), 0, Some(bin))
        .await
        .unwrap();
    let addr = server.addr();
    let token = server.token().to_string();

    // (a) Unauthenticated POST to /t/bad/api/transcribe with huge Content-Length is rejected
    // immediately from headers alone, without sending or buffering the 10 MiB body.
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let headers = format!(
            "POST /t/bad-token/api/transcribe HTTP/1.1\r\nHost: {addr}\r\nContent-Type: audio/ogg\r\nContent-Length: 10000000\r\nConnection: close\r\n\r\n"
        );
        s.write_all(headers.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), s.read_to_end(&mut resp))
            .await
            .expect("must reject unauthenticated POST before reading body")
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 403 Forbidden"), "{text}");
    }

    // (b) Wrong-Origin POST to /t/<valid>/api/transcribe with huge Content-Length is also
    // rejected immediately from headers alone, without waiting for the body.
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let headers = format!(
            "POST /t/{token}/api/transcribe HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nContent-Type: audio/ogg\r\nContent-Length: 10000000\r\nConnection: close\r\n\r\n"
        );
        s.write_all(headers.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), s.read_to_end(&mut resp))
            .await
            .expect("must reject wrong-Origin POST before reading body")
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 403 Forbidden"), "{text}");
    }

    // (c) Truncated body (Content-Length: 1000, only 100 bytes sent before EOF) is rejected
    // with 400 Bad Request and NEVER transcribed.
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let headers = format!(
            "POST /t/{token}/api/transcribe?filename=note.ogg HTTP/1.1\r\nHost: {addr}\r\nX-Omakai-Token: {token}\r\nContent-Type: audio/ogg\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n"
        );
        s.write_all(headers.as_bytes()).await.unwrap();
        s.write_all(&[b'x'; 100]).await.unwrap();
        s.shutdown().await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), s.read_to_end(&mut resp))
            .await
            .expect("must reject truncated body promptly")
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 400 Bad Request"), "{text}");
        assert!(text.contains("incomplete request body"), "{text}");
    }

    // (d) Chunked Transfer-Encoding on /api/transcribe is rejected with 400 and never transcribed.
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let headers = format!(
            "POST /t/{token}/api/transcribe HTTP/1.1\r\nHost: {addr}\r\nX-Omakai-Token: {token}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nOggS\r\n0\r\n\r\n"
        );
        s.write_all(headers.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), s.read_to_end(&mut resp))
            .await
            .expect("must reject chunked body promptly")
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 400 Bad Request"), "{text}");
        assert!(text.contains("chunked"), "{text}");
    }

    assert!(!marker.exists(), "transcriber must never have been invoked on rejected requests");
}

#[tokio::test]
async fn api_ask_client_disconnect_cancels_in_flight_handler_future() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;

    let tmp = tempfile::tempdir().unwrap();
    let srv = ArtifactServer::start_spaces(tmp.path().join("spaces"), 0).await.unwrap();
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let drop_notify = Arc::new(Notify::new());

    let started_h = started.clone();
    let dropped_h = dropped.clone();
    let drop_notify_h = drop_notify.clone();
    srv.set_ask_handler(Arc::new(move |_space, _session, _text, _images| {
        let started_h = started_h.clone();
        let dropped_h = dropped_h.clone();
        let drop_notify_h = drop_notify_h.clone();
        Box::pin(async move {
            struct Guard(Arc<AtomicBool>, Arc<Notify>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                    self.1.notify_waiters();
                }
            }
            let _guard = Guard(dropped_h, drop_notify_h);
            started_h.notify_waiters();
            std::future::pending::<std::result::Result<(String, String), String>>().await
        })
    }));

    let mut s = tokio::net::TcpStream::connect(srv.addr()).await.unwrap();
    let body = r#"{"text":"long running ask"}"#;
    let req = format!(
        "POST /t/{}/api/ask HTTP/1.1\r\nHost: {}\r\nX-Omakai-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        srv.token(),
        srv.addr(),
        srv.token(),
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("ask handler should start");

    // Simulate closing the browser tab.
    drop(s);

    tokio::time::timeout(std::time::Duration::from_secs(2), drop_notify.notified())
        .await
        .expect("ask handler future must be dropped on HTTP client disconnect");
    assert!(dropped.load(Ordering::SeqCst));
}
