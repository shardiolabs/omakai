use omakai_core::{CancellationToken, Risk, ToolCtx, ToolProvider};
use omakai_proto::Event;
use omakai_spaces::{
    ArtifactServer, PanelAction, PanelMode, Spaces, SpacesHost, check_slug, normalize_format, request_panel_action,
};
use serde_json::json;
use std::sync::Arc;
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
    assert_eq!(tools.len(), 6);

    let list_spaces = tools.iter().find(|t| t.spec().name == "space__list").unwrap();
    let read_space = tools.iter().find(|t| t.spec().name == "space__read").unwrap();
    let list_arts = tools.iter().find(|t| t.spec().name == "artifact__list").unwrap();
    let read_art = tools.iter().find(|t| t.spec().name == "artifact__read").unwrap();
    let write_art = tools.iter().find(|t| t.spec().name == "artifact__write").unwrap();
    let open_art = tools.iter().find(|t| t.spec().name == "artifact__open").unwrap();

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

    let ev = rx.recv().await.unwrap();
    assert!(matches!(ev, Event::ArtifactUpdated { ref artifact } if artifact.space == "homelab" && artifact.name == "metrics" && artifact.format == "json" && artifact.version == 1));

    let listed = list_arts.call(json!({}), &ctx).await;
    assert!(!listed.is_error);
    assert!(listed.content.contains("metrics.json (v1"));

    let read = read_art.call(json!({"name": "metrics"}), &ctx).await;
    assert!(!read.is_error);
    assert!(read.content.contains("{\"nodes\":3}"));

    let sp_read = read_space.call(json!({}), &ctx).await;
    assert!(!sp_read.is_error);
    assert!(sp_read.content.contains("Space: homelab"));
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn artifact_server_serves_sibling_files_and_blocks_escapes() {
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

    // HTML and sibling JSON both load over the same loopback origin with no-store & proper MIME types.
    let html_resp = http_get(addr, "/dashboard.html").await;
    assert!(html_resp.starts_with("HTTP/1.1 200 OK"), "{html_resp}");
    assert!(html_resp.contains("Content-Type: text/html; charset=utf-8"), "{html_resp}");
    assert!(html_resp.contains("Cache-Control: no-store"), "{html_resp}");
    assert!(html_resp.contains("fetch('./data.json')"), "{html_resp}");

    let json_resp = http_get(addr, "/data.json").await;
    assert!(json_resp.starts_with("HTTP/1.1 200 OK"), "{json_resp}");
    assert!(json_resp.contains("Content-Type: application/json; charset=utf-8"), "{json_resp}");
    assert!(json_resp.contains(r#"{"ok":true,"count":42}"#), "{json_resp}");

    // Index lists sibling artifacts, never dotfiles.
    let index = http_get(addr, "/").await;
    assert!(index.starts_with("HTTP/1.1 200 OK"), "{index}");
    assert!(index.contains("dashboard.html") && index.contains("data.json"));
    assert!(!index.contains(".meta") && !index.contains(".history"));

    // Dotfiles, metadata, history, path traversal, and escaping symlinks are all forbidden.
    for blocked in ["/.meta/data.toml", "/.history/data.v1.json", "/../space.toml", "/%2e%2e/space.toml"] {
        let resp = http_get(addr, blocked).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{blocked} -> {resp}");
    }
    #[cfg(unix)]
    {
        let resp = http_get(addr, "/escape.txt").await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "symlink escape -> {resp}");
    }

    // Multi-space daemon server serves `/view/<space>/<file>`, `/api/spaces/<space>`, and `/spaces/<space>/<file>`.
    let multi = ArtifactServer::start_spaces(dir.path().to_path_buf(), 0).await.unwrap();
    let maddr = multi.addr();

    let view = http_get(maddr, "/view/demo/dashboard.html").await;
    assert!(view.starts_with("HTTP/1.1 200 OK"), "{view}");
    assert!(view.contains("◆ demo"), "{view}");
    assert!(view.contains("/api/spaces/"), "{view}");
    assert!(view.contains("collapse-btn"), "{view}");
    assert!(view.contains("/api/panel/state"), "{view}");

    let api = http_get(maddr, "/api/spaces/demo").await;
    assert!(api.starts_with("HTTP/1.1 200 OK"), "{api}");
    assert!(api.contains("dashboard") && api.contains("data"), "{api}");

    let raw_json = http_get(maddr, "/spaces/demo/data.json").await;
    assert!(raw_json.starts_with("HTTP/1.1 200 OK"), "{raw_json}");
    assert!(raw_json.contains(r#"{"ok":true,"count":42}"#), "{raw_json}");

    let bad_space = http_get(maddr, "/spaces/../outside.txt").await;
    assert!(bad_space.starts_with("HTTP/1.1 403 Forbidden"), "{bad_space}");

    let diff_resp = http_get(maddr, "/api/diff/demo/data.json").await;
    assert!(diff_resp.starts_with("HTTP/1.1 200 OK"), "{diff_resp}");

    // Cross-origin POSTs to `/api/edit/...` and `/api/panel/toggle` are rejected (CSRF protection).
    for path in ["/api/edit/demo/data.json", "/api/panel/toggle"] {
        let mut stream = tokio::net::TcpStream::connect(maddr).await.unwrap();
        let csrf_req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(csrf_req.as_bytes()).await.unwrap();
        let mut csrf_buf = Vec::new();
        stream.read_to_end(&mut csrf_buf).await.unwrap();
        let csrf_resp = String::from_utf8_lossy(&csrf_buf);
        assert!(csrf_resp.starts_with("HTTP/1.1 403 Forbidden"), "{path} -> {csrf_resp}");
    }
}

async fn http_post(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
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
    let base = server.base_url();

    // 1. Cold start: Toggle asks caller to open a new Preview Panel window.
    let first = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    assert_eq!(first, PanelAction::Open { url: format!("{base}/view/demo/dashboard.html") });

    // 2. Opening `/view/...` registers panel #1 and marks it live.
    let page1 = http_get(addr, "/view/demo/dashboard.html").await;
    assert!(page1.contains("const PANEL_ID = 1;"), "{page1}");
    let st1 = json_body(&http_get(addr, "/api/panel/state?id=1").await);
    assert_eq!(st1["should_close"], false);
    let seq0 = st1["nav_seq"].as_u64().unwrap();

    // 3. Focus switches the open panel in place without spawning a duplicate window.
    let nav = request_panel_action(&base, "demo", "data.json", PanelMode::Focus).await.unwrap();
    assert_eq!(nav, PanelAction::Navigated { url: format!("{base}/view/demo/data.json") });
    let st2 = json_body(&http_get(addr, "/api/panel/state?id=1").await);
    assert_eq!(st2["should_close"], false);
    assert_eq!(st2["file"], "data.json");
    assert!(st2["nav_seq"].as_u64().unwrap() > seq0);

    // 4. Toggle while live collapses the panel and signals `should_close: true` to panel #1.
    let closed = request_panel_action(&base, "demo", "data.json", PanelMode::Toggle).await.unwrap();
    assert_eq!(closed, PanelAction::Closed);
    let st3 = json_body(&http_get(addr, "/api/panel/state?id=1").await);
    assert_eq!(st3["should_close"], true);

    // 5. Next Toggle immediately reopens; loading `/view/...` registers panel #2 and forces stale panel #1 to close.
    let reopen = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    assert_eq!(reopen, PanelAction::Open { url: format!("{base}/view/demo/dashboard.html") });
    let page2 = http_get(addr, "/view/demo/dashboard.html").await;
    assert!(page2.contains("const PANEL_ID = 2;"), "{page2}");
    assert_eq!(json_body(&http_get(addr, "/api/panel/state?id=2").await)["should_close"], false);
    assert_eq!(json_body(&http_get(addr, "/api/panel/state?id=1").await)["should_close"], true);

    // 6. Panel unload (`POST /api/panel/closed?id=2`) clears live state so Toggle reopens right away.
    let unload = http_post(addr, "/api/panel/closed?id=2", "").await;
    assert!(unload.starts_with("HTTP/1.1 200 OK"), "{unload}");
    let after_unload = request_panel_action(&base, "demo", "dashboard.html", PanelMode::Toggle).await.unwrap();
    assert_eq!(after_unload, PanelAction::Open { url: format!("{base}/view/demo/dashboard.html") });

    // 7. Toggle with empty target when no panel is open returns None cleanly.
    let none = request_panel_action(&base, "", "", PanelMode::Toggle).await.unwrap();
    assert_eq!(none, PanelAction::None);
}
