use super::*;
use tokio::net::TcpStream;

struct Live {
    server: Arc<LiveServer>,
    cdp: Arc<CdpClient>,
    addr: SocketAddr,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn free_port() -> SocketAddr {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap()
}

fn start_with(change: impl FnOnce(&mut BrowserConfig)) -> Live {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BrowserConfig {
        enabled: true,
        // Nothing listens here: no test may find a real browser.
        cdp_url: format!("http://{}", free_port()),
        live_bind: "127.0.0.1:0".into(),
        live_public_url: "http://127.0.0.1:1".into(),
        ..BrowserConfig::default()
    };
    change(&mut cfg);
    let cdp = Arc::new(CdpClient::new(cfg.clone(), dir.path().to_path_buf()));
    let server = LiveServer::maybe_start(&cfg, cdp.clone(), dir.path().join("tailscale-serve.json")).expect("live server started");
    // The port is the system's choice, so the public address is known only now.
    let local = server.shared.local_origin.clone();
    let addr = local.strip_prefix("http://").unwrap().parse().unwrap();
    *lock(&server.shared.public) = Some(check_public_url(&local).unwrap());
    Live { server, cdp, addr, http: reqwest::Client::new(), _dir: dir }
}

fn start() -> Live {
    start_with(|_| {})
}

impl Live {
    fn turn(&self, channel: &str, may_control: bool) -> (CancellationToken, String) {
        let cancel = CancellationToken::new();
        self.server.turn_started(channel, cancel.clone(), may_control);
        let url = self.server.viewer_url(channel).expect("a link for a running turn");
        (cancel, url)
    }

    async fn get(&self, url: &str) -> reqwest::StatusCode {
        self.http.get(url).send().await.unwrap().status()
    }

    async fn post(&self, url: &str, body: Value) -> reqwest::StatusCode {
        self.http.post(url).json(&body).send().await.unwrap().status()
    }

    /// Send bytes as they are and return the status line, or nothing when the server
    /// closed the connection without a word.
    async fn raw(&self, request: &[u8]) -> String {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(HEAD_LIMIT + Duration::from_secs(3), stream.read_to_end(&mut answer)).await;
        String::from_utf8_lossy(&answer).lines().next().unwrap_or("").to_string()
    }
}

fn config(tailscale: bool, bind: &str, public: &str) -> BrowserConfig {
    BrowserConfig { enabled: true, tailscale, live_bind: bind.into(), live_public_url: public.into(), ..BrowserConfig::default() }
}

#[tokio::test]
async fn the_live_view_is_off_unless_asked_for_and_listens_on_loopback_only() {
    let dir = tempfile::tempdir().unwrap();
    let started = |cfg: BrowserConfig| {
        let cdp = Arc::new(CdpClient::new(cfg.clone(), dir.path().to_path_buf()));
        LiveServer::maybe_start(&cfg, cdp, dir.path().join("tailscale-serve.json")).is_some()
    };
    assert!(!started(BrowserConfig { enabled: true, ..BrowserConfig::default() }), "off by default");
    assert!(!started(config(false, "127.0.0.1:0", "")), "a bind address alone turns nothing on");
    // An address another machine can reach is refused, whatever else is set.
    assert!(!started(config(false, "0.0.0.0:0", "https://box.example")));
    assert!(!started(config(true, "0.0.0.0:0", "https://box.example")));
    assert!(!started(config(false, "192.0.2.1:0", "https://box.example")));
    assert!(!started(config(false, "not an address", "https://box.example")));
    // The link is the credential: it does not travel over plain HTTP.
    assert!(!started(config(false, "127.0.0.1:0", "http://box.example")));
    assert!(started(config(false, "127.0.0.1:0", "https://box.example")));
}

#[test]
fn the_public_address_is_https_and_nothing_but_an_address() {
    assert_eq!(check_public_url("https://box.tail1234.ts.net:8443/").map(|p| (p.url, p.origin)).unwrap(), (
        "https://box.tail1234.ts.net:8443".to_string(),
        "https://box.tail1234.ts.net:8443".to_string()
    ));
    assert_eq!(check_public_url("https://box.example/omakai").unwrap().origin, "https://box.example");
    assert!(check_public_url("http://127.0.0.1:18443").is_ok());
    assert!(check_public_url("http://[::1]:18443").is_ok());
    for bad in ["http://box.example", "http://192.0.2.1:18443", "ftp://box.example", "box.example", "https://user:pw@box.example", "https://box.example/?x=1", "https://box.example/#x", "javascript:alert(1)"] {
        let why = check_public_url(bad).err().unwrap_or_else(|| panic!("{bad} was taken"));
        assert!(why.contains("live_public_url"), "{why}");
    }
}

#[test]
fn a_token_is_128_random_bits() {
    let (a, b) = (new_token().unwrap(), new_token().unwrap());
    assert_eq!(a.len(), 32);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}

#[tokio::test]
async fn a_link_belongs_to_one_running_turn() {
    let live = start();
    let base = format!("http://{}", live.addr);
    // No channel turn runs (a desktop turn, a trigger, nothing at all): no link.
    assert_eq!(live.server.viewer_url("phone"), None);
    assert_eq!(live.get(&format!("{base}/s/")).await, 403);
    assert_eq!(live.get(&format!("{base}/s/00000000000000000000000000000000")).await, 403);
    // Nothing is served outside a token.
    for path in ["/", "/index.html", "/health", "/frame", "/s", "/stop"] {
        assert_eq!(live.get(&format!("{base}{path}")).await, 404, "{path}");
    }
    assert_eq!(live.post(&format!("{base}/stop"), json!({})).await, 404);

    let (cancel, url) = live.turn("phone", true);
    assert_eq!(live.server.viewer_url("phone").as_deref(), Some(url.as_str()), "one link while the turn lasts");
    assert_eq!(live.server.viewer_url("other"), None, "another channel has no turn");
    let page = live.http.get(&url).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let csp = page.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
    assert!(csp.contains("default-src 'none'") && csp.contains("connect-src 'self'"));
    assert!(page.headers().get("access-control-allow-origin").is_none());
    let html = page.text().await.unwrap();
    let token = url.rsplit('/').next().unwrap();
    assert!(html.contains("Take control") && !html.contains(token), "the token is not written into the page");
    // Only GET and POST, and only the paths the viewer uses.
    assert_eq!(live.http.put(&url).send().await.unwrap().status(), 405);
    assert_eq!(live.http.delete(format!("{url}/stop")).send().await.unwrap().status(), 405);
    assert_eq!(live.get(&format!("{url}/stop")).await, 404, "stopping is a POST");
    assert_eq!(live.get(&format!("{url}/control")).await, 404);
    assert!(!cancel.is_cancelled());

    // The turn ends: the link is dead, and the next turn gets another.
    live.server.turn_ended("phone");
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.post(&format!("{url}/stop"), json!({})).await, 403);
    let (cancel, next) = live.turn("phone", true);
    assert_ne!(next, url);
    assert_eq!(live.get(&url).await, 403, "an old link does not come back");
    assert_eq!(live.get(&next).await, 200);
    // Stopped in the chat: dead at once, before the turn has wound down.
    cancel.cancel();
    assert_eq!(live.get(&next).await, 403);
    assert_eq!(live.server.viewer_url("phone"), None);
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_link_runs_out() {
    let live = start();
    let (_cancel, url) = live.turn("phone", true);
    assert_eq!(live.post(&format!("{url}/control"), json!({ "active": true })).await, 200);
    for turn in lock(&live.server.shared.turns).iter_mut() {
        turn.link.as_mut().unwrap().expires_at = Instant::now();
    }
    assert_eq!(live.get(&url).await, 403);
    // Control taken through it goes back to the agent.
    live.server.shared.expire_control(CONTROL_IDLE);
    assert!(!live.cdp.is_taken_over());
    let fresh = live.server.viewer_url("phone").unwrap();
    assert_ne!(fresh, url);
    assert_eq!(live.get(&fresh).await, 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn stop_task_cancels_only_the_turn_the_link_was_made_for() {
    let live = start();
    let (phone, phone_url) = live.turn("phone", true);
    let (tablet, tablet_url) = live.turn("tablet", true);
    assert_ne!(phone_url, tablet_url);
    assert_eq!(live.post(&format!("{phone_url}/stop"), json!({})).await, 200);
    assert!(phone.is_cancelled());
    assert!(!tablet.is_cancelled(), "another channel's turn goes on");
    assert_eq!(live.get(&phone_url).await, 403, "a stopped turn's link is dead");
    assert_eq!(live.get(&tablet_url).await, 200);
    // One channel's turn ending leaves the other's link alone.
    live.server.turn_ended("phone");
    assert_eq!(live.get(&tablet_url).await, 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_read_only_channel_can_watch_and_stop_but_not_take_control() {
    let live = start();
    let (cancel, url) = live.turn("reader", false);
    let html = live.http.get(&url).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("const mayControl = false;"));
    assert_eq!(live.post(&format!("{url}/control"), json!({ "active": true })).await, 403);
    assert!(!live.cdp.is_taken_over());
    assert_eq!(live.post(&format!("{url}/input"), json!({ "kind": "text", "text": "x" })).await, 403);
    assert_eq!(live.post(&format!("{url}/stop"), json!({})).await, 200);
    assert!(cancel.is_cancelled());
    live.server.shutdown().await;
}

#[tokio::test]
async fn control_is_asked_for_held_by_one_chat_and_given_back() {
    let live = start();
    let (_phone, phone) = live.turn("phone", true);
    let (_tablet, tablet) = live.turn("tablet", true);
    let click = json!({ "kind": "click", "nx": 0.5, "ny": 0.5 });

    // Looking is not controlling.
    assert_eq!(live.post(&format!("{phone}/input"), click.clone()).await, 409);
    // A body that does not say what is wanted changes nothing.
    assert_eq!(live.post(&format!("{phone}/control"), json!({})).await, 400);
    assert_eq!(live.http.post(format!("{phone}/control")).body("active=true").send().await.unwrap().status(), 400);
    assert!(!live.cdp.is_taken_over());

    assert_eq!(live.post(&format!("{phone}/control"), json!({ "active": true })).await, 200);
    assert!(live.cdp.is_taken_over());
    // The other chat can neither act nor take it away nor hand it back.
    assert_eq!(live.post(&format!("{tablet}/input"), click.clone()).await, 409);
    assert_eq!(live.post(&format!("{tablet}/control"), json!({ "active": true })).await, 409);
    assert_eq!(live.post(&format!("{tablet}/control"), json!({ "active": false })).await, 200);
    assert!(live.cdp.is_taken_over());
    // No browser runs here, so the click fails; what was sent is not repeated back.
    let refused = live.http.post(format!("{phone}/input")).json(&json!({ "kind": "text", "text": "hunter2" })).send().await.unwrap();
    assert_eq!(refused.status(), 400);
    assert!(!refused.text().await.unwrap().contains("hunter2"));

    // A viewer that went silent does not hold the agent.
    live.server.shared.expire_control(CONTROL_IDLE);
    assert!(live.cdp.is_taken_over(), "still there a moment ago");
    live.server.shared.expire_control(Duration::ZERO);
    assert!(!live.cdp.is_taken_over());

    // Nor does a turn that ended.
    assert_eq!(live.post(&format!("{phone}/control"), json!({ "active": true })).await, 200);
    live.server.turn_ended("tablet");
    assert!(live.cdp.is_taken_over(), "the other channel's turn ending changes nothing");
    live.server.turn_ended("phone");
    assert!(!live.cdp.is_taken_over());

    // Nor one that was stopped from the viewer.
    let (_cancel, again) = live.turn("phone", true);
    assert_eq!(live.post(&format!("{again}/control"), json!({ "active": true })).await, 200);
    assert_eq!(live.post(&format!("{again}/stop"), json!({})).await, 200);
    assert!(!live.cdp.is_taken_over());
    live.server.shutdown().await;
}

#[tokio::test]
async fn the_agent_and_the_person_never_drive_the_browser_together() {
    let live = start();
    let cancel = CancellationToken::new();
    // A tool call is in the middle of acting: the takeover waits, then gives up.
    let acting = live.cdp.enter_tool(&cancel).await.unwrap();
    assert!(!live.cdp.take_over(Duration::from_millis(50)).await);
    assert!(!live.cdp.is_taken_over(), "a takeover that did not happen holds nothing");
    drop(acting);
    assert!(live.cdp.take_over(Duration::from_millis(50)).await);

    // While the person has the browser, a tool call waits.
    let waiting = {
        let (cdp, cancel) = (live.cdp.clone(), cancel.clone());
        tokio::spawn(async move { cdp.enter_tool(&cancel).await.map(|_| ()) })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    live.cdp.release_takeover();
    assert!(tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap().is_ok());

    // A stopped turn does not wait for the person.
    assert!(live.cdp.take_over(Duration::from_millis(50)).await);
    cancel.cancel();
    assert!(live.cdp.enter_tool(&cancel).await.is_err());
    live.server.shutdown().await;
    assert!(!live.cdp.is_taken_over(), "shutting down gives the browser back");
}

#[tokio::test]
async fn a_browser_omakai_did_not_launch_gets_no_link() {
    let live = start_with(|cfg| cfg.attach_existing = true);
    let cancel = CancellationToken::new();
    live.server.turn_started("phone", cancel, true);
    assert_eq!(live.server.viewer_url("phone"), None);
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_post_from_another_site_is_refused() {
    let live = start();
    let (cancel, url) = live.turn("phone", true);
    for origin in ["https://evil.example", "null", "http://127.0.0.1:1"] {
        let res = live.http.post(format!("{url}/stop")).header("Origin", origin).json(&json!({})).send().await.unwrap();
        assert_eq!(res.status(), 403, "{origin}");
        let res = live.http.post(format!("{url}/control")).header("Origin", origin).json(&json!({ "active": true })).send().await.unwrap();
        assert_eq!(res.status(), 403, "{origin}");
    }
    assert!(!cancel.is_cancelled());
    assert!(!live.cdp.is_taken_over());
    let own = format!("http://{}", live.addr);
    let res = live.http.post(format!("{url}/stop")).header("Origin", own).json(&json!({})).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(cancel.is_cancelled());
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_request_that_is_not_plain_is_refused_and_a_slow_one_is_dropped() {
    let live = start();
    let (cancel, url) = live.turn("phone", true);
    let path = url.strip_prefix(&format!("http://{}", live.addr)).unwrap();
    let stop = |headers: &str, body: &str| format!("POST {path}/stop HTTP/1.1\r\nHost: x\r\n{headers}\r\n{body}").into_bytes();

    assert!(live.raw(&stop("Transfer-Encoding: chunked\r\n", "0\r\n\r\n")).await.contains("400"));
    assert!(live.raw(&stop("Content-Length: 2\r\nContent-Length: 3\r\n", "{}")).await.contains("400"));
    assert!(live.raw(&stop("Content-Length: nine\r\n", "{}")).await.contains("400"));
    assert!(live.raw(&stop("Content-Length: 999999\r\n", "{}")).await.contains("413"));
    assert!(live.raw(&stop("A header with no colon\r\n", "")).await.contains("400"));
    assert!(live.raw(format!("POST {path}/stop HTTP/1.1 extra\r\n\r\n").as_bytes()).await.contains("400"));
    assert!(live.raw(format!("GET http://evil.example{path} HTTP/1.1\r\n\r\n").as_bytes()).await.contains("400"));
    let long = format!("GET {path} HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "a".repeat(2 * MAX_REQ_BYTES));
    assert!(live.raw(long.as_bytes()).await.contains("431"));
    // A body that never comes, and a head that never ends.
    assert!(live.raw(&stop("Content-Length: 2\r\n", "")).await.contains("408"));
    assert!(live.raw(b"GET /s/").await.contains("408"));
    assert!(!cancel.is_cancelled(), "none of them stopped the turn");

    // More connections than the server holds at once are closed, not queued.
    let mut idle = Vec::new();
    for _ in 0..MAX_CONNECTIONS + 8 {
        idle.push(TcpStream::connect(live.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut closed = 0;
    for stream in &mut idle {
        let mut byte = [0u8; 1];
        if let Ok(Ok(0)) = tokio::time::timeout(Duration::from_millis(20), stream.read(&mut byte)).await {
            closed += 1;
        }
    }
    assert_eq!(closed, 8);
    live.server.shutdown().await;
}

#[tokio::test]
async fn the_person_acts_on_web_pages_only() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = BrowserConfig { enabled: true, cdp_url: "http://127.0.0.1:9222".into(), ..BrowserConfig::default() };
    let cdp = CdpClient::new(cfg, dir.path().to_path_buf());
    assert!(cdp.person_may_act_on("https://example.org/login?next=1").is_ok());
    for url in [
        "http://127.0.0.1:9222/json",
        "http://localhost:9222/json/version",
        "http://[::1]:9222/",
        "file:///etc/passwd",
        "chrome://settings",
        "devtools://devtools/bundled/inspector.html",
        "javascript:alert(1)",
        "about:blank",
        "",
    ] {
        assert!(cdp.person_may_act_on(url).is_err(), "{url}");
    }
}

fn sample_secret_request(id: &str) -> SecretRequest {
    SecretRequest {
        id: id.into(),
        session: "sess-1".into(),
        name: "acme".into(),
        kind: "login".into(),
        origin: Some("https://acme.example".into()),
        username: Some("alice@acme.example".into()),
        env_var: None,
        prompt: "Sign in to </script><img src=x onerror=alert(1)>".into(),
    }
}

#[tokio::test]
async fn secret_entry_is_single_use_escapes_html_and_checks_origin() {
    let live = start();
    let req = sample_secret_request("sec-1");
    // No handler wired yet -> no link minted.
    assert!(live.server.secret_entry_url("phone", &req).is_none());

    let received: Arc<Mutex<Vec<SecretSubmission>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    live.server.set_secret_handler(Arc::new(move |sub| {
        let sink = sink.clone();
        Box::pin(async move {
            sink.lock().unwrap().push(sub);
            Ok(())
        })
    }));

    let url = live.server.secret_entry_url("phone", &req).expect("minted secret link");
    let token = url.rsplit('/').next().unwrap();

    // GET renders the Secure Store form with no-store, strict CSP, no token leakage, and escaped JSON.
    let page = live.http.get(&url).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(page.headers().get("referrer-policy").unwrap(), "no-referrer");
    let html = page.text().await.unwrap();
    assert!(html.contains("Secure Store"));
    assert!(!html.contains(token), "token must never appear inside the HTML");
    assert!(!html.contains("sec-1"), "internal request id must not appear inside the HTML");
    assert!(!html.contains("</script><img"), "prompt must be escaped before embedding in script tag");
    assert!(html.contains("\\u003c/script\\u003e\\u003cimg"));

    // Cross-origin POST is refused without consuming the token.
    let wrong_origin = live
        .http
        .post(format!("{url}/submit"))
        .header("Origin", "https://evil.example")
        .json(&json!({ "secret": "s3cr3t", "save": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);
    assert!(received.lock().unwrap().is_empty());

    // Empty secret returns 400 without consuming the token so the user can fix it.
    let empty = live.post(&format!("{url}/submit"), json!({ "secret": "", "save": true })).await;
    assert_eq!(empty, 400);
    assert_eq!(live.get(&url).await, 200);

    // Valid submit succeeds and consumes the token atomically.
    let ok = live
        .post(
            &format!("{url}/submit"),
            json!({ "username": "bob@acme.example", "secret": "hunter2", "save": false }),
        )
        .await;
    assert_eq!(ok, 200);
    {
        let items = received.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].cancelled);
        assert_eq!(items[0].username.as_deref(), Some("bob@acme.example"));
        assert_eq!(items[0].secret, "hunter2");
        assert!(!items[0].save);
    }

    // Replaying GET or POST after single-use consumption returns 403.
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.post(&format!("{url}/submit"), json!({ "secret": "again", "save": true })).await, 403);
    live.server.shutdown().await;
}

#[tokio::test]
async fn secret_entry_cancel_revoke_and_turn_end_invalidate_links() {
    let live = start();
    let cancelled_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = cancelled_ids.clone();
    live.server.set_secret_handler(Arc::new(move |sub| {
        let sink = sink.clone();
        Box::pin(async move {
            if sub.cancelled {
                sink.lock().unwrap().push(sub.request.id);
            }
            Ok(())
        })
    }));

    // Explicit cancel via POST /v/<token>/cancel consumes the token and notifies handler.
    let url1 = live.server.secret_entry_url("phone", &sample_secret_request("sec-cancel")).unwrap();
    assert_eq!(live.post(&format!("{url1}/cancel"), json!({})).await, 200);
    assert_eq!(live.get(&url1).await, 403);
    assert_eq!(*cancelled_ids.lock().unwrap(), vec!["sec-cancel".to_string()]);

    // Revoking by request_id (e.g. answered on desktop) immediately invalidates the link.
    let url2 = live.server.secret_entry_url("phone", &sample_secret_request("sec-desktop")).unwrap();
    assert_eq!(live.get(&url2).await, 200);
    live.server.revoke_secret("sec-desktop");
    assert_eq!(live.get(&url2).await, 403);

    // Ending one channel's turn revokes only that channel's pending secret links.
    let phone_url = live.server.secret_entry_url("phone", &sample_secret_request("sec-phone")).unwrap();
    let tablet_url = live.server.secret_entry_url("tablet", &sample_secret_request("sec-tablet")).unwrap();
    live.server.turn_ended("phone");
    assert_eq!(live.get(&phone_url).await, 403);
    assert_eq!(live.get(&tablet_url).await, 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn live_allowed_users_requires_matching_tailscale_user_login_header() {
    let live = start_with(|cfg| {
        cfg.live_allowed_users = vec!["Alice@Example.com".into()];
    });
    let (cancel, url) = live.turn("telegram", true);
    let path = url.strip_prefix(&format!("http://{}", live.addr)).unwrap();

    // Without the Tailscale identity header, every endpoint is refused (403) and the turn stays alive.
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.get(&format!("{url}/frame")).await, 403);
    assert_eq!(live.post(&format!("{url}/control"), json!({ "active": true })).await, 403);
    assert_eq!(live.post(&format!("{url}/stop"), json!({})).await, 403);
    assert!(!cancel.is_cancelled());

    // Another user on a shared tailnet is also refused (403).
    assert_eq!(live.http.get(&url).header("Tailscale-User-Login", "bob@example.com").send().await.unwrap().status(), 403);
    assert_eq!(live.http.get(&url).header("Tailscale-User-Login", "tagged-devices").send().await.unwrap().status(), 403);

    // Duplicate Tailscale-User-Login headers are rejected as 400 Bad Request.
    let dup = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: bob@example.com\r\nTailscale-User-Login: alice@example.com\r\n\r\n"
    );
    assert!(live.raw(dup.as_bytes()).await.contains("400"));

    // Exact match (case-insensitive) is allowed on HTML, control, and stop.
    assert_eq!(live.http.get(&url).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap().status(), 200);
    assert_eq!(
        live.http
            .post(format!("{url}/control"))
            .header("Tailscale-User-Login", "ALICE@EXAMPLE.COM")
            .json(&json!({ "active": true }))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        live.http
            .post(format!("{url}/stop"))
            .header("Tailscale-User-Login", "alice@example.com")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(cancel.is_cancelled());
    live.server.shutdown().await;
}

#[test]
fn a_required_login_fails_closed() {
    let alice = vec!["alice@example.com".to_string()];
    // A proxy of the person's own with no list: the link is the only key, as before.
    assert!(login_allowed(false, &[], None));
    assert!(login_allowed(false, &[], Some("anyone@example.com")));
    // Required with nobody on the list (the owner is not known yet, or cannot be): nobody.
    assert!(!login_allowed(true, &[], None));
    assert!(!login_allowed(true, &[], Some("alice@example.com")));
    assert!(!login_allowed(true, &[], Some("")));
    // A request that did not come through Tailscale Serve carries no login.
    assert!(!login_allowed(true, &alice, None));
    assert!(login_allowed(true, &alice, Some(" Alice@Example.COM ")));
    for bad in ["", " ", "bob@example.com", "alice@example.com,bob@example.com", "alice@example.com bob@example.com", "alice@example.com\0", "=?utf-8?q?alice@example.com?=", "alice%40example.com", "tagged-devices", "ålice@example.com"] {
        assert!(!login_allowed(true, &alice, Some(bad)), "{bad:?}");
    }
}

#[tokio::test]
async fn a_list_with_no_usable_login_lets_nobody_in() {
    // Written, but nothing in it is a login: it must not fall back to "the link is enough".
    let live = start_with(|cfg| {
        cfg.live_allowed_users = vec!["tagged-devices".into(), "two words".into()];
    });
    let (cancel, url) = live.turn("telegram", true);
    assert_eq!(live.get(&url).await, 403);
    for login in ["tagged-devices", "two words", "alice@example.com"] {
        assert_eq!(live.http.get(&url).header("Tailscale-User-Login", login).send().await.unwrap().status(), 403, "{login}");
    }
    assert_eq!(live.post(&format!("{url}/stop"), json!({})).await, 403);
    assert!(!cancel.is_cancelled());
    live.server.shutdown().await;
}
