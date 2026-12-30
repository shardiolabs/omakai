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

    // When a turn finishes normally, the link stays open across follow-up turns in the same
    // conversation so the person can inspect or guide the browser between turns.
    live.server.turn_ended("phone");
    assert_eq!(live.get(&url).await, 200);
    let (_cancel2, same) = live.turn("phone", true);
    assert_eq!(same, url, "follow-up turns in the same conversation reuse the live link");

    // Ending the conversation (e.g. /new or channel shutdown) revokes the link at once,
    // and the next conversation gets a fresh link.
    live.server.session_ended("phone");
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
    // While `phone` has an active running turn, `tablet` cannot attach to `phone`'s browser.
    let tablet_blocked = CancellationToken::new();
    live.server.turn_started("tablet", tablet_blocked.clone(), true);
    assert_eq!(live.server.viewer_url("tablet"), None);
    assert_eq!(live.server.ensure_viewer_url_outcome("tablet", true).await, EnsureViewerOutcome::Busy);

    assert_eq!(live.post(&format!("{phone_url}/stop"), json!({})).await, 200);
    assert!(phone.is_cancelled());
    assert!(!tablet_blocked.is_cancelled());
    assert_eq!(live.get(&phone_url).await, 403, "a stopped turn's link is dead");

    // Once `phone`'s turn is stopped, `tablet` can take ownership; `phone`'s old link cannot stop `tablet`.
    let (tablet, tablet_url) = live.turn("tablet", true);
    assert_ne!(phone_url, tablet_url);
    assert_eq!(live.post(&format!("{phone_url}/stop"), json!({})).await, 403);
    assert!(!tablet.is_cancelled());
    assert_eq!(live.get(&tablet_url).await, 200);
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
    let click = json!({ "kind": "click", "nx": 0.5, "ny": 0.5 });

    // Looking is not controlling.
    assert_eq!(live.post(&format!("{phone}/input"), click.clone()).await, 409);
    // A body that does not say what is wanted changes nothing; non-JSON media type is 415.
    assert_eq!(live.post(&format!("{phone}/control"), json!({})).await, 400);
    assert_eq!(live.http.post(format!("{phone}/control")).body("active=true").send().await.unwrap().status(), 415);
    assert_eq!(
        live.http
            .post(format!("{phone}/control"))
            .header("Content-Type", "application/json")
            .body("active=true")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(!live.cdp.is_taken_over());

    assert_eq!(live.post(&format!("{phone}/control"), json!({ "active": true })).await, 200);
    assert!(live.cdp.is_taken_over());
    // While `phone` is running/controlling, another chat is refused a viewer link altogether.
    assert_eq!(live.server.ensure_viewer_url_outcome("tablet", true).await, EnsureViewerOutcome::Busy);
    assert_eq!(live.server.ensure_viewer_url_outcome("tablet", false).await, EnsureViewerOutcome::Busy);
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

    // If `phone` takes control while idle between turns, `tablet` still cannot hijack ownership until `phone` releases control.
    assert_eq!(live.post(&format!("{phone}/control"), json!({ "active": true })).await, 200);
    assert_eq!(live.server.ensure_viewer_url_outcome("tablet", true).await, EnsureViewerOutcome::Busy);
    assert_eq!(live.post(&format!("{phone}/control"), json!({ "active": false })).await, 200);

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
    assert!(live.cdp.take_over(Duration::from_millis(50)).await.is_none());
    assert!(!live.cdp.is_taken_over(), "a takeover that did not happen holds nothing");
    drop(acting);
    let held = live.cdp.take_over(Duration::from_millis(50)).await.expect("the browser is idle");

    // While the person has the browser, a tool call waits.
    let waiting = {
        let (cdp, cancel) = (live.cdp.clone(), cancel.clone());
        tokio::spawn(async move { cdp.enter_tool(&cancel).await.map(|_| ()) })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    live.cdp.release_takeover(held);
    assert!(tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap().is_ok());

    // A stopped turn does not wait for the person.
    assert!(live.cdp.take_over(Duration::from_millis(50)).await.is_some());
    cancel.cancel();
    assert!(live.cdp.enter_tool(&cancel).await.is_err());
    live.server.shutdown().await;
    assert!(!live.cdp.is_taken_over(), "shutting down gives the browser back");
}

#[tokio::test]
async fn a_takeover_that_gives_up_or_ends_never_gives_back_another_one() {
    let live = start();
    let cancel = CancellationToken::new();

    // Two chats ask at once while a tool call is acting. Only the first waits for the
    // browser; the second holds nothing and is told to try again.
    let acting = live.cdp.enter_tool(&cancel).await.unwrap();
    let first = {
        let cdp = live.cdp.clone();
        tokio::spawn(async move { cdp.take_over(Duration::from_secs(5)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(live.cdp.take_over(Duration::from_millis(20)).await.is_none());
    // The second one giving up did not take the first one's hold away.
    assert!(live.cdp.is_taken_over());
    drop(acting);
    let first = first.await.unwrap().expect("the first takeover gets the browser");
    assert!(live.cdp.is_taken_over());

    // Giving back with a number that is not the holder's changes nothing: a takeover
    // that ended earlier, or one that never held the browser.
    live.cdp.release_takeover(first + 1);
    live.cdp.release_takeover(0);
    assert!(live.cdp.is_taken_over());
    live.cdp.release_takeover(first);
    assert!(!live.cdp.is_taken_over());

    // The next takeover is not ended by the first one being given back again.
    let second = live.cdp.take_over(Duration::from_millis(50)).await.unwrap();
    assert_ne!(second, first);
    live.cdp.release_takeover(first);
    assert!(live.cdp.is_taken_over());
    live.cdp.release_takeover(second);

    // A takeover dropped while it waits (its connection ran out of time) holds nothing.
    let acting = live.cdp.enter_tool(&cancel).await.unwrap();
    let dropped = tokio::time::timeout(Duration::from_millis(30), live.cdp.take_over(Duration::from_secs(5))).await;
    assert!(dropped.is_err());
    assert!(!live.cdp.is_taken_over(), "the agent is not held back by a takeover nobody is waiting for");
    drop(acting);
    live.server.shutdown().await;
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

type Received = Arc<Mutex<Vec<SecretSubmission>>>;

/// A handler that keeps what it is given, and refuses a submission whose secret is "refuse".
fn collect_secrets(live: &Live) -> Received {
    let received: Received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    live.server.set_secret_handler(Arc::new(move |sub| {
        let sink = sink.clone();
        Box::pin(async move {
            let refuse = sub.secret == "refuse";
            sink.lock().unwrap().push(sub);
            if refuse { Err("The vault did not take it.".to_string()) } else { Ok(()) }
        })
    }));
    received
}

impl Live {
    /// A Secure Store link. The tests have no HTTPS proxy, so they ask for one over HTTP.
    fn secret_url(&self, channel: &str, id: &str) -> String {
        self.server.secret_entry_url_over(channel, &sample_secret_request(id), true).expect("a secret link")
    }

    /// A post as the form sends it: JSON, from the page's own origin.
    fn form_post(&self, url: &str, body: Value) -> reqwest::RequestBuilder {
        self.http.post(url).header("Origin", format!("http://{}", self.addr)).json(&body)
    }

    async fn submit(&self, url: &str, body: Value) -> reqwest::StatusCode {
        self.form_post(&format!("{url}/submit"), body).send().await.unwrap().status()
    }
}

#[tokio::test]
async fn secret_entry_is_single_use_escapes_html_and_checks_origin() {
    let live = start();
    let req = sample_secret_request("sec-1");
    // No handler wired yet -> no link minted.
    assert!(live.server.secret_entry_url_over("phone", &req, true).is_none());
    let received = collect_secrets(&live);
    // A form that takes a password is never offered over plain HTTP, even to this machine.
    assert!(live.server.secret_entry_url("phone", &req).is_none());

    let url = live.secret_url("phone", "sec-1");
    let token = url.rsplit('/').next().unwrap();
    assert_eq!(token.len(), 32);

    // GET renders the form: not stored, and script and style run only with the answer's nonce.
    let page = live.http.get(&url).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(page.headers().get("referrer-policy").unwrap(), "no-referrer");
    let csp = page.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
    assert!(csp.contains("default-src 'none'") && csp.contains("form-action 'none'"), "{csp}");
    assert!(!csp.contains("unsafe-inline") && !csp.contains('*'), "{csp}");
    assert!(csp.contains("frame-ancestors https://web.telegram.org"), "{csp}");
    let nonce = csp.split("script-src 'nonce-").nth(1).unwrap().split('\'').next().unwrap().to_string();
    assert_eq!(nonce.len(), 32);
    let html = page.text().await.unwrap();
    assert!(html.contains(&format!("<script nonce=\"{nonce}\">")) && html.contains(&format!("<style nonce=\"{nonce}\">")));
    assert!(!html.contains("__NONCE__") && !html.contains("__META_JSON__"));
    assert!(html.contains("Secure Store"));
    assert!(!html.contains(token), "token must never appear inside the HTML");
    assert!(!html.contains("sec-1"), "internal request id must not appear inside the HTML");
    assert!(!html.contains("</script><img"), "prompt must be escaped before embedding in script tag");
    assert!(html.contains("\\u003c/script\\u003e\\u003cimg"));
    // What the vault will bind the secret to is in the page as the request holds it.
    assert!(html.contains("\"origin\":\"https://acme.example\"") && html.contains("\"name\":\"acme\""));
    // No script from anywhere else, and nothing of Telegram's is read.
    assert!(!html.contains("src=\"http") && !html.contains("Telegram") && !html.contains("location.hash"));
    // Another answer, another nonce.
    let again = live.http.get(&url).send().await.unwrap();
    assert!(!again.headers().get("content-security-policy").unwrap().to_str().unwrap().contains(&nonce));

    // A post from another origin, from no origin, or from `null` is refused and uses nothing up.
    let body = json!({ "secret": "s3cr3t", "save": true });
    for origin in [Some("https://evil.example"), Some("null"), None] {
        let mut post = live.http.post(format!("{url}/submit")).json(&body);
        if let Some(origin) = origin {
            post = post.header("Origin", origin);
        }
        assert_eq!(post.send().await.unwrap().status(), 403, "{origin:?}");
    }
    // Only JSON is read: a form post, which a page elsewhere can send without asking, is not.
    let form = live
        .http
        .post(format!("{url}/submit"))
        .header("Origin", format!("http://{}", live.addr))
        .header("Content-Type", "text/plain")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(form.status(), 415);
    // A secret in the address is never read.
    assert_eq!(live.get(&format!("{url}/submit?secret=s3cr3t")).await, 404);
    assert_eq!(live.get(&format!("{url}?secret=s3cr3t")).await, 200);
    assert!(received.lock().unwrap().is_empty());

    // Empty secret returns 400 without consuming the token so the user can fix it.
    assert_eq!(live.submit(&url, json!({ "secret": "", "save": true })).await, 400);
    assert_eq!(live.get(&url).await, 200);

    // Valid submit succeeds and consumes the token. The answer does not repeat the secret.
    let ok = live.form_post(&format!("{url}/submit"), json!({ "username": "bob@acme.example", "secret": "hunter2", "save": false })).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert!(!ok.text().await.unwrap().contains("hunter2"));
    {
        let items = received.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].cancelled);
        assert_eq!(items[0].request.id, "sec-1");
        assert_eq!(items[0].username.as_deref(), Some("bob@acme.example"));
        assert_eq!(items[0].secret, "hunter2");
        assert!(!items[0].save);
    }

    // A used link, an unknown one and a made-up one all get the same plain answer.
    for gone in [url.clone(), url.replace(token, &"0".repeat(32)), format!("{url}x")] {
        let answer = live.http.get(&gone).send().await.unwrap();
        assert_eq!(answer.status(), 403);
        assert_eq!(answer.text().await.unwrap(), "this secure entry link has expired or was already used");
    }
    assert_eq!(live.submit(&url, json!({ "secret": "again", "save": true })).await, 403);
    assert_eq!(received.lock().unwrap().len(), 1);
    live.server.shutdown().await;
}

#[tokio::test]
async fn secret_entry_asks_for_the_same_tailscale_login_as_the_live_view() {
    let live = start_with(|cfg| {
        cfg.live_allowed_users = vec!["alice@example.com".into()];
    });
    let received = collect_secrets(&live);
    let url = live.secret_url("phone", "sec-id");
    let body = json!({ "secret": "hunter2", "save": true });

    // No login, another user's, a tagged machine: the form, a submission and a cancel are refused.
    for login in [None, Some("bob@example.com"), Some("tagged-devices"), Some("")] {
        let with = |req: reqwest::RequestBuilder| match login {
            Some(login) => req.header("Tailscale-User-Login", login),
            None => req,
        };
        assert_eq!(with(live.http.get(&url)).send().await.unwrap().status(), 403, "{login:?}");
        assert_eq!(with(live.form_post(&format!("{url}/submit"), body.clone())).send().await.unwrap().status(), 403, "{login:?}");
        assert_eq!(with(live.form_post(&format!("{url}/cancel"), json!({}))).send().await.unwrap().status(), 403, "{login:?}");
    }
    // Two logins on one request are refused outright.
    let path = url.strip_prefix(&format!("http://{}", live.addr)).unwrap();
    let dup = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: bob@example.com\r\nTailscale-User-Login: alice@example.com\r\n\r\n");
    assert!(live.raw(dup.as_bytes()).await.contains("400"));
    assert!(received.lock().unwrap().is_empty(), "nothing refused reached the vault or used the link up");

    // The allowed user gets the form and can submit.
    assert_eq!(live.http.get(&url).header("Tailscale-User-Login", "Alice@Example.com").send().await.unwrap().status(), 200);
    let ok = live.form_post(&format!("{url}/submit"), body).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(received.lock().unwrap().len(), 1);
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_required_login_with_nobody_listed_refuses_the_secret_form() {
    // As under Tailscale Serve before the owner is known: a login is required, the list is empty.
    let live = start_with(|cfg| {
        cfg.live_allowed_users = vec!["tagged-devices".into()];
    });
    let received = collect_secrets(&live);
    let url = live.secret_url("phone", "sec-none");
    assert_eq!(live.get(&url).await, 403);
    let post = live.form_post(&format!("{url}/submit"), json!({ "secret": "x" })).header("Tailscale-User-Login", "alice@example.com");
    assert_eq!(post.send().await.unwrap().status(), 403);
    assert!(received.lock().unwrap().is_empty());
    live.server.shutdown().await;
}

#[tokio::test]
async fn of_two_submissions_at_once_exactly_one_reaches_the_vault() {
    let live = start();
    let received: Received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    // A slow vault, so both posts are in flight together.
    live.server.set_secret_handler(Arc::new(move |sub| {
        let sink = sink.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            sink.lock().unwrap().push(sub);
            Ok(())
        })
    }));
    let url = live.secret_url("phone", "sec-race");
    let (a, b) = tokio::join!(live.submit(&url, json!({ "secret": "one" })), live.submit(&url, json!({ "secret": "two" })));
    let mut statuses = [a.as_u16(), b.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 403]);
    assert_eq!(received.lock().unwrap().len(), 1);
    assert_eq!(live.get(&url).await, 403);
    live.server.shutdown().await;
}

#[tokio::test]
async fn failed_posts_are_counted_and_then_the_link_is_withdrawn_and_the_request_cancelled() {
    let live = start();
    let received = collect_secrets(&live);
    let url = live.secret_url("phone", "sec-tries");

    // The vault refusing leaves the link for another try, as an empty or unreadable post does.
    assert_eq!(live.submit(&url, json!({ "secret": "refuse" })).await, 400);
    assert_eq!(live.get(&url).await, 200);
    for _ in 2..MAX_SECRET_ATTEMPTS {
        assert_eq!(live.submit(&url, json!({ "secret": "" })).await, 400);
    }
    let unreadable = live.http.post(format!("{url}/submit")).header("Origin", format!("http://{}", live.addr)).header("Content-Type", "application/json").body("{");
    assert_eq!(unreadable.send().await.unwrap().status(), 403, "the last failed post withdraws the link");
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.submit(&url, json!({ "secret": "late" })).await, 403);
    {
        let items = received.lock().unwrap();
        assert_eq!(items.len(), 2, "the refused submission, then the cancellation");
        assert!(items[1].cancelled && items[1].secret.is_empty());
        assert_eq!(items[1].request.id, "sec-tries");
    }
    live.server.shutdown().await;
}

#[tokio::test]
async fn an_expired_secret_link_is_refused_and_its_request_is_cancelled() {
    let live = start();
    let received = collect_secrets(&live);
    let url = live.secret_url("phone", "sec-old");
    let other = live.secret_url("phone", "sec-new");
    lock(&live.server.shared.secrets)[0].expires_at = Instant::now() - Duration::from_secs(1);

    // Refused at once, whether or not the sweep has run yet.
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.submit(&url, json!({ "secret": "late" })).await, 403);
    expire_secrets(&live.server.shared, Instant::now()).await;
    {
        let items = received.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].cancelled);
        assert_eq!(items[0].request.id, "sec-old");
    }
    assert_eq!(live.get(&other).await, 200);
    // Nothing is left of any link once its time is over.
    expire_secrets(&live.server.shared, Instant::now() + SECRET_TOKEN_TTL).await;
    assert!(lock(&live.server.shared.secrets).is_empty());
    live.server.shutdown().await;
}

#[tokio::test]
async fn secret_entry_cancel_revoke_and_turn_end_invalidate_links() {
    let live = start();
    let received = collect_secrets(&live);
    let cancelled = || received.lock().unwrap().iter().filter(|s| s.cancelled).map(|s| s.request.id.clone()).collect::<Vec<_>>();

    // Explicit cancel via POST /v/<token>/cancel consumes the token and notifies handler.
    let url1 = live.secret_url("phone", "sec-cancel");
    assert_eq!(live.http.post(format!("{url1}/cancel")).json(&json!({})).send().await.unwrap().status(), 403, "no origin");
    assert_eq!(live.form_post(&format!("{url1}/cancel"), json!({})).send().await.unwrap().status(), 200);
    assert_eq!(live.get(&url1).await, 403);
    assert_eq!(cancelled(), vec!["sec-cancel".to_string()]);

    // Revoking by request_id (e.g. answered on desktop) immediately invalidates the link.
    let url2 = live.secret_url("phone", "sec-desktop");
    assert_eq!(live.get(&url2).await, 200);
    live.server.revoke_secret("sec-desktop");
    assert_eq!(live.get(&url2).await, 403);
    assert_eq!(live.submit(&url2, json!({ "secret": "late" })).await, 403);

    // A second link for the same request replaces the first.
    let first = live.secret_url("phone", "sec-twice");
    let second = live.secret_url("phone", "sec-twice");
    assert_eq!(live.get(&first).await, 403);
    assert_eq!(live.get(&second).await, 200);

    // Ending one channel's turn revokes only that channel's pending secret links.
    let phone_url = live.secret_url("phone", "sec-phone");
    let tablet_url = live.secret_url("tablet", "sec-tablet");
    live.server.turn_ended("phone");
    assert_eq!(live.get(&phone_url).await, 403);
    assert_eq!(live.get(&second).await, 403);
    assert_eq!(live.get(&tablet_url).await, 200);

    // Nothing survives the daemon stopping.
    live.server.shutdown().await;
    assert!(lock(&live.server.shared.secrets).is_empty());
    assert_eq!(cancelled().len(), 1, "a revoked link cancels nothing by itself");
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

#[tokio::test]
async fn the_vault_alone_gets_the_secret_form_but_never_the_live_view() {
    let request = sample_secret_request("sec-host");
    let handler: SecretHandler = Arc::new(|_| Box::pin(async { Ok(()) }));
    let host = |browser: bool, vault: bool, public: &str| {
        let dir = tempfile::tempdir().unwrap();
        let mut all = omakai_core::Config {
            browser: config(false, "127.0.0.1:0", public),
            ..Default::default()
        };
        all.browser.enabled = browser;
        all.browser.cdp_url = format!("http://{}", free_port());
        all.vault.enabled = vault;
        let host = crate::BrowserHost::with_profile(&all, dir.path().to_path_buf());
        host.set_secret_handler(handler.clone());
        host.live_turn_started("phone", CancellationToken::new(), true);
        (host, dir)
    };

    // The vault on and the browser off: a link to the form, and no way to watch a browser.
    let (vault_only, _dir) = host(false, true, "https://box.example");
    assert!(vault_only.secret_entry_url("phone", &request).is_some_and(|url| url.starts_with("https://box.example/v/")));
    assert!(vault_only.live_url("phone").is_none());
    assert!(omakai_core::ToolProvider::tools(vault_only.as_ref()).await.is_empty());
    vault_only.shutdown().await;

    // Neither on, or no address asked for: nothing listens and there is no link.
    let (neither, _dir) = host(false, false, "https://box.example");
    assert!(neither.secret_entry_url("phone", &request).is_none());
    let (no_address, _dir) = host(true, true, "");
    assert!(no_address.secret_entry_url("phone", &request).is_none());

    // An address that is plain HTTP on this machine serves the live view, never the form.
    let (plain, _dir) = host(true, true, "http://127.0.0.1:1");
    assert!(plain.live_url("phone").is_some());
    assert!(plain.secret_entry_url("phone", &request).is_none());
    plain.shutdown().await;
}

struct FakeArtifacts;

impl ArtifactProvider for FakeArtifacts {
    fn space_json(&self, space: &str) -> Option<Value> {
        if space != "research" {
            return None;
        }
        Some(json!({
            "space": { "name": "research", "description": "Notes" },
            "artifacts": [
                { "space": "research", "name": "dashboard", "format": "html", "version": 2, "updated_at": 100, "bytes": 42 },
                { "space": "research", "name": "data", "format": "json", "version": 1, "updated_at": 90, "bytes": 12 }
            ]
        }))
    }

    fn read_file(&self, space: &str, file: &str) -> Option<ArtifactFile> {
        if space != "research" {
            return None;
        }
        match file {
            "dashboard.html" => Some(ArtifactFile { content_type: "text/html; charset=utf-8", bytes: b"<h1>Dashboard</h1>".to_vec() }),
            "data.json" => Some(ArtifactFile { content_type: "application/json; charset=utf-8", bytes: b"{\"ok\":true}".to_vec() }),
            _ => None,
        }
    }

    fn diff_file(&self, space: &str, file: &str) -> Option<String> {
        (space == "research" && file == "dashboard.html").then(|| "--- v1\n+++ v2\n+ <h1>Dashboard</h1>\n".into())
    }
}

#[tokio::test]
async fn artifact_viewer_serves_scoped_space_files_and_checks_tailscale_login() {
    let live = start_with(|cfg| {
        cfg.live_allowed_users = vec!["alice@example.com".into()];
    });
    live.server.set_artifact_provider(Arc::new(FakeArtifacts));

    let url = live
        .server
        .artifact_view_url_over("phone", "research", Some("dashboard.html"), true)
        .expect("artifact viewer url");
    let url_data = live
        .server
        .artifact_view_url_over("phone", "research", Some("data.json"), true)
        .expect("artifact viewer url for second file");
    let (base_url, query) = url.split_once('?').expect("url carries ?file= query");
    assert_eq!(query, "file=dashboard.html");
    // One token per channel and Space: sibling artifacts share it and differ only by `?file=`.
    assert_eq!(url_data, format!("{base_url}?file=data.json"));

    // Missing or wrong Tailscale login is refused.
    assert_eq!(live.get(&url).await, 403);
    assert_eq!(live.http.get(&url).header("Tailscale-User-Login", "bob@example.com").send().await.unwrap().status(), 403);

    // Allowed login gets the viewer shell (with nonce CSP, opaque iframe sandbox, no token embedded).
    let page = live.http.get(&url).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap();
    assert_eq!(page.status(), 200);
    let csp = page.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
    assert!(csp.contains("frame-ancestors https://web.telegram.org") && csp.contains("nonce-"));
    let token = base_url.rsplit('/').next().unwrap();
    let html = page.text().await.unwrap();
    assert!(!html.contains(token), "token must not appear in viewer HTML");
    assert!(html.contains(r#"sandbox="allow-scripts""#) && !html.contains("allow-same-origin"), "iframe must be opaque-origin isolated");

    // Space JSON lists artifacts.
    let meta: Value = live
        .http
        .get(format!("{base_url}/api/space"))
        .header("Tailscale-User-Login", "alice@example.com")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(meta["artifacts"].as_array().unwrap().len(), 2);

    // The page carries a key for this opening, and a raw file is served only under it: the
    // link alone, a made-up key, or the key of another link opens none.
    let view = view_key(&html);
    assert_ne!(view, token);
    let as_alice = |url: String| live.http.get(url).header("Tailscale-User-Login", "alice@example.com").send();
    for no_key in [format!("{base_url}/raw/data.json"), format!("{base_url}/raw/{}/data.json", "0".repeat(32)), format!("{base_url}/raw//data.json")] {
        let refused = as_alice(no_key.clone()).await.unwrap();
        assert_eq!(refused.status(), 403, "{no_key}");
        assert!(refused.headers().get("access-control-allow-origin").is_none(), "a refusal is readable by nobody");
        assert!(refused.text().await.unwrap().contains("Reload the page"));
    }
    let other_link = live.server.artifact_view_url_over("tablet", "research", None, true).unwrap();
    let other_page = as_alice(other_link.clone()).await.unwrap().text().await.unwrap();
    assert_eq!(as_alice(format!("{base_url}/raw/{}/data.json", view_key(&other_page))).await.unwrap().status(), 403);
    // The rest of the link's routes are not readable from another site either.
    for route in ["", "/api/space", "/api/diff/dashboard.html"] {
        let answer = as_alice(format!("{base_url}{route}")).await.unwrap();
        assert!(answer.headers().get("access-control-allow-origin").is_none(), "{route}");
    }

    // A raw file isolates itself: `sandbox` without `allow-same-origin` in its own policy, so
    // model-written script has an opaque origin top-level or framed. It may be framed by the
    // viewer and by what may frame the viewer. The token is in no header. ACAO: null lets
    // the opaque frame fetch its sibling files.
    let raw = as_alice(format!("{base_url}/raw/{view}/data.json")).await.unwrap();
    assert_eq!(raw.status(), 200);
    let raw_csp = raw.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
    assert!(raw_csp.starts_with("sandbox allow-scripts;"), "{raw_csp}");
    assert!(!raw_csp.contains("allow-same-origin"), "{raw_csp}");
    assert!(raw_csp.ends_with("frame-ancestors 'self' https://web.telegram.org"), "{raw_csp}");
    assert!(raw_csp.contains("webrtc 'block'") && raw_csp.contains("form-action 'none'"), "{raw_csp}");
    assert!(raw.headers().get("x-frame-options").is_none(), "it would refuse the viewer's own frame in Telegram's web client");
    assert_eq!(raw.headers().get("referrer-policy").unwrap(), "no-referrer");
    assert_eq!(raw.headers().get("x-dns-prefetch-control").unwrap(), "off");
    assert!(raw_csp.contains(&format!("connect-src http://{}/a/;", live.addr)), "{raw_csp}");
    for (name, value) in raw.headers() {
        assert!(!value.to_str().unwrap_or("").contains(token), "the token is in the {name} header");
    }
    assert_eq!(raw.headers().get("access-control-allow-origin").unwrap(), "null");
    assert_eq!(raw.text().await.unwrap(), "{\"ok\":true}");

    let diff = live
        .http
        .get(format!("{base_url}/api/diff/dashboard.html"))
        .header("Tailscale-User-Login", "alice@example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(diff.status(), 200);
    assert!(diff.text().await.unwrap().contains("+ <h1>Dashboard</h1>"));

    assert_eq!(
        live.http.get(format!("{base_url}/raw/{view}/%2e%2e%2fsecret")).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap().status(),
        403
    );
    assert_eq!(
        live.http.get(format!("{base_url}/raw/{view}/.meta")).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap().status(),
        403
    );
    assert_eq!(
        live.http.post(format!("{base_url}/api/space")).header("Tailscale-User-Login", "alice@example.com").send().await.unwrap().status(),
        405
    );

    // A key ends with its time, and the oldest goes when the page was opened too often.
    lock(&live.server.shared.artifacts)[0].views[0].1 = Instant::now() - Duration::from_secs(1);
    assert_eq!(as_alice(format!("{base_url}/raw/{view}/data.json")).await.unwrap().status(), 403);
    let first = view_key(&as_alice(base_url.to_string()).await.unwrap().text().await.unwrap());
    for _ in 0..MAX_ARTIFACT_VIEWS {
        assert_eq!(as_alice(base_url.to_string()).await.unwrap().status(), 200);
    }
    assert_eq!(lock(&live.server.shared.artifacts)[0].views.len(), MAX_ARTIFACT_VIEWS);
    assert_eq!(as_alice(format!("{base_url}/raw/{first}/data.json")).await.unwrap().status(), 403);
    live.server.shutdown().await;
}

/// The key the viewer page was given for its raw files.
fn view_key(html: &str) -> String {
    let key = html.split("const VIEW = '").nth(1).expect("the page holds a key").split('\'').next().unwrap().to_string();
    assert_eq!(key.len(), 32, "{key}");
    key
}

#[tokio::test]
async fn has_active_viewer_tracks_open_live_page_per_channel() {
    let live = start();
    let (_cancel, url) = live.turn("phone", true);
    assert!(!live.server.has_active_viewer("phone"), "no viewer before the link is opened");

    assert_eq!(live.get(&url).await, 200);
    assert!(live.server.has_active_viewer("phone"), "opening the viewer marks it active");
    assert!(!live.server.has_active_viewer("tablet"), "viewer state is scoped to the channel");

    // Ending the turn keeps the live session active between turns.
    live.server.turn_ended("phone");
    assert!(live.server.has_active_viewer("phone"));

    // Ending the session clears the active viewer immediately.
    live.server.session_ended("phone");
    assert!(!live.server.has_active_viewer("phone"));

    live.server.shutdown().await;
}

#[tokio::test]
async fn another_conversation_using_the_browser_closes_previous_idle_live_link() {
    let live = start();
    let (_cancel_a, url_a) = live.turn("whatsapp", true);
    assert_eq!(live.get(&url_a).await, 200);
    // WhatsApp's turn finishes, leaving its persistent live link open while idle.
    live.server.turn_ended("whatsapp");
    assert_eq!(live.get(&url_a).await, 200);

    // A second channel starting a turn revokes WhatsApp's idle persistent link immediately.
    let (_cancel_b, url_b) = live.turn("telegram", true);
    assert_eq!(live.get(&url_a).await, 403, "idle channel A link must close when channel B starts");
    assert_eq!(live.get(&url_b).await, 200);

    // Telegram finishes its turn; then a desktop/trigger turn drives the browser (`None`),
    // which revokes Telegram's idle link as well.
    live.server.turn_ended("telegram");
    assert_eq!(live.get(&url_b).await, 200);
    live.server.close_other_sessions(None);
    assert_eq!(live.get(&url_b).await, 403, "desktop browser activity must close idle channel links");

    // A channel in the middle of a turn keeps its link whoever else uses the browser.
    let (_cancel_c, url_c) = live.turn("whatsapp", true);
    live.server.close_other_sessions(None);
    live.server.close_other_sessions(Some("telegram"));
    assert_eq!(live.get(&url_c).await, 200, "a running turn's link is not closed by another conversation");

    live.server.shutdown().await;
}

#[test]
fn a_new_turn_gives_a_link_more_time_but_never_past_its_maximum_age() {
    let made = Instant::now();
    assert_eq!(extended_expiry(made, made), made + TOKEN_TTL);
    let an_hour_in = made + Duration::from_secs(60 * 60);
    assert_eq!(extended_expiry(made, an_hour_in), an_hour_in + TOKEN_TTL);
    let near_the_end = made + LINK_MAX_AGE - Duration::from_secs(60);
    assert_eq!(extended_expiry(made, near_the_end), made + LINK_MAX_AGE);
    assert_eq!(extended_expiry(made, made + LINK_MAX_AGE * 2), made + LINK_MAX_AGE);
}

#[tokio::test]
async fn a_link_kept_open_by_chatting_still_ends_at_its_maximum_age() {
    let live = start();
    let (_cancel, url) = live.turn("phone", true);
    let made = lock(&live.server.shared.turns)[0].link.as_ref().unwrap().created_at;
    let expiry = |live: &Live| lock(&live.server.shared.turns)[0].link.as_ref().map(|l| l.expires_at);

    // The owner writes every ten minutes, all day: each turn finds the link still open.
    let every = Duration::from_secs(10 * 60);
    let mut at = made + every;
    while at < made + LINK_MAX_AGE {
        live.server.turn_ended("phone");
        live.server.turn_started_at("phone", CancellationToken::new(), true, at);
        assert_eq!(live.server.viewer_url("phone").as_deref(), Some(url.as_str()));
        assert!(expiry(&live).unwrap() <= made + LINK_MAX_AGE, "no turn moves the link past its maximum age");
        at += every;
    }
    assert_eq!(expiry(&live), Some(made + LINK_MAX_AGE));

    // The first turn after that ends the session; the next picture carries a new link.
    live.server.turn_ended("phone");
    live.server.turn_started_at("phone", CancellationToken::new(), true, made + LINK_MAX_AGE);
    assert_eq!(live.get(&url).await, 403, "the old link is dead");
    let fresh = live.server.viewer_url("phone").unwrap();
    assert_ne!(fresh, url);
    assert_eq!(live.get(&fresh).await, 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn closing_an_idle_view_from_the_page_clears_the_last_frame() {
    let live = start();
    let (_cancel, url) = live.turn("phone", true);
    live.server.turn_ended("phone");
    let shot = Preview { title: "Example Domain".into(), host: "example.org".into(), jpeg: vec![0xff, 0xd8, 0xff] };
    live.server.shared.frames_tx.send_modify(|f| f.preview = Some(shot));

    assert_eq!(live.post(&format!("{url}/stop"), json!({})).await, 200);
    assert!(live.server.shared.frames_rx.borrow().preview.is_none(), "the next conversation must not open on this page");
    assert_eq!(live.get(&url).await, 403);
    live.server.shutdown().await;
}

#[tokio::test]
async fn an_html_artifact_is_sandboxed_by_its_own_response() {
    let live = start();
    live.server.set_artifact_provider(Arc::new(FakeArtifacts));
    let url = live.server.artifact_view_url_over("phone", "research", None, true).unwrap();
    let view = view_key(&live.http.get(&url).send().await.unwrap().text().await.unwrap());
    let raw = live.http.get(format!("{url}/raw/{view}/dashboard.html")).send().await.unwrap();
    assert_eq!(raw.status(), 200);
    let csp = raw.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
    let directives: Vec<&str> = csp.split(';').map(str::trim).collect();
    assert!(directives.contains(&"sandbox allow-scripts"), "{csp}");
    // Every ancestor must be allowed, and in Telegram's web client the viewer that frames
    // this file is itself in Telegram's frame: with `'self'` alone the preview was blank.
    assert!(directives.contains(&"frame-ancestors 'self' https://web.telegram.org"), "{csp}");
    assert!(directives.contains(&"webrtc 'block'"), "{csp}");
    live.server.shutdown().await;
}

#[tokio::test]
async fn only_the_three_pages_may_be_framed_and_only_by_telegram() {
    let live = start();
    collect_secrets(&live);
    live.server.set_artifact_provider(Arc::new(FakeArtifacts));
    let (_cancel, viewer) = live.turn("phone", true);
    let secret = live.secret_url("phone", "sec-frame");
    let artifact = live.server.artifact_view_url_over("phone", "research", None, true).unwrap();
    let ancestors = |answer: &reqwest::Response| {
        let csp = answer.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
        let found: Vec<String> = csp.split(';').map(str::trim).filter(|d| d.starts_with("frame-ancestors")).map(str::to_string).collect();
        assert_eq!(found.len(), 1, "{csp}");
        found[0].clone()
    };

    // The pages Telegram opens as a Mini App: its web client frames them, nothing else may.
    // `X-Frame-Options` cannot say that, so it is left out rather than refuse Telegram.
    for page in [&viewer, &secret, &artifact] {
        let answer = live.http.get(page).send().await.unwrap();
        assert_eq!(answer.status(), 200, "{page}");
        assert_eq!(ancestors(&answer), "frame-ancestors https://web.telegram.org", "{page}");
        assert!(answer.headers().get("x-frame-options").is_none(), "{page}");
        assert_eq!(answer.headers().get("referrer-policy").unwrap(), "no-referrer", "{page}");
    }

    // Everything else is framed by nobody: what the pages load, a refusal, an unknown path.
    let base = format!("http://{}", live.addr);
    let others = [
        format!("{viewer}/frame?seq=0"),
        format!("{viewer}/nothing"),
        format!("{artifact}/api/space"),
        format!("{artifact}/api/diff/dashboard.html"),
        format!("{base}/s/{}", "0".repeat(32)),
        format!("{base}/v/{}", "0".repeat(32)),
        format!("{base}/a/{}", "0".repeat(32)),
        format!("{base}/"),
    ];
    for url in others {
        let answer = live.http.get(&url).send().await.unwrap();
        assert_eq!(ancestors(&answer), "frame-ancestors 'none'", "{url}");
        assert_eq!(answer.headers().get("x-frame-options").unwrap(), "DENY", "{url}");
        assert_eq!(answer.headers().get("referrer-policy").unwrap(), "no-referrer", "{url}");
        assert_eq!(answer.headers().get("x-dns-prefetch-control").unwrap(), "off", "{url}");
    }
    let posted = live.http.post(format!("{viewer}/stop")).header("Origin", "https://evil.example").send().await.unwrap();
    assert_eq!(posted.status(), 403);
    assert_eq!(ancestors(&posted), "frame-ancestors 'none'");
    live.server.shutdown().await;
}

#[tokio::test]
async fn a_submission_dropped_while_the_vault_works_gives_the_link_back() {
    let live = start();
    let received: Received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    // A vault that never answers a submission, as when the connection's time runs out first.
    live.server.set_secret_handler(Arc::new(move |sub| {
        let sink = sink.clone();
        Box::pin(async move {
            if !sub.cancelled {
                std::future::pending::<()>().await;
            }
            sink.lock().unwrap().push(sub);
            Ok(())
        })
    }));
    let url = live.secret_url("phone", "sec-dropped");
    let token = url.rsplit('/').next().unwrap().to_string();
    let request = Request {
        method: "POST".into(),
        target: format!("/v/{token}/submit"),
        origin: Some(format!("http://{}", live.addr)),
        content_type: Some("application/json".into()),
        tailscale_user: None,
        body: br#"{"secret":"s3cr3t"}"#.to_vec(),
    };
    let (mut server_end, _client_end) = tokio::io::duplex(4096);
    let shared = live.server.shared.clone();
    let rest = format!("{token}/submit");
    let handling = handle_secret(&mut server_end, &request, &rest, &shared);
    assert!(tokio::time::timeout(Duration::from_millis(100), handling).await.is_err(), "the task was dropped mid-submission");

    // The link is not left busy: it is not counted as a failed try, and when its time is
    // over it goes and the request is cancelled, so no turn waits on it.
    {
        let secrets = lock(&live.server.shared.secrets);
        assert!(!secrets[0].busy);
        assert_eq!(secrets[0].failed, 0);
    }
    expire_secrets(&live.server.shared, Instant::now() + SECRET_TOKEN_TTL).await;
    assert!(lock(&live.server.shared.secrets).is_empty());
    let items = received.lock().unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].cancelled && items[0].request.id == "sec-dropped");
}

#[tokio::test]
async fn an_artifact_link_belongs_to_one_channel_and_ends_with_it() {
    let live = start();
    live.server.set_artifact_provider(Arc::new(FakeArtifacts));
    let phone = live.server.artifact_view_url_over("phone", "research", None, true).unwrap();
    let tablet = live.server.artifact_view_url_over("tablet", "research", None, true).unwrap();
    assert_ne!(phone, tablet, "two channels never share a link");
    assert_eq!(live.server.artifact_view_url_over("phone", "research", None, true).unwrap(), phone);
    assert_eq!(live.get(&format!("{phone}/api/space")).await, 200);

    // `/new` in one chat, or that channel going away, ends its links and leaves the other's.
    live.server.revoke_artifact_links("phone");
    let gone = live.http.get(format!("{phone}/api/space")).send().await.unwrap();
    assert_eq!(gone.status(), 403);
    assert!(gone.text().await.unwrap().contains("Send /spaces"), "an expired link says what to do next");
    assert_eq!(live.get(&format!("{tablet}/api/space")).await, 200);
    assert_ne!(live.server.artifact_view_url_over("phone", "research", None, true).unwrap(), phone);
    live.server.shutdown().await;
}

#[tokio::test]
async fn artifacts_are_not_served_to_channels_unless_remote_view_is_on() {
    let host = |remote_view: bool| {
        let dir = tempfile::tempdir().unwrap();
        let mut all = omakai_core::Config::default();
        assert!(!all.spaces.remote_view, "off by default");
        assert!(all.spaces.artifact_server, "the loopback preview is a different switch");
        all.browser = config(false, "127.0.0.1:0", "https://box.example");
        all.browser.enabled = false;
        all.browser.cdp_url = format!("http://{}", free_port());
        all.spaces.remote_view = remote_view;
        let host = crate::BrowserHost::with_profile(&all, dir.path().to_path_buf());
        host.set_artifact_provider(Arc::new(FakeArtifacts));
        (host, dir)
    };

    // Browser and vault off, an address set, the default config: nothing listens, no link.
    let (off, _dir) = host(false);
    assert!(off.live.is_none(), "no listener exists for artifacts alone");
    assert!(off.artifact_view_url("phone", "research", None).is_none());

    let (on, _dir) = host(true);
    assert!(on.artifact_view_url("phone", "research", None).is_some_and(|url| url.starts_with("https://box.example/a/")));
    assert!(on.live_url("phone").is_none(), "the remote view does not turn the live view on");
    on.shutdown().await;

    // The browser on and the remote view off: the server runs, and `/a/` is not one of its routes.
    let live = start();
    assert!(live.server.artifact_view_url_over("phone", "research", None, true).is_none());
    let answer = live.http.get(format!("http://{}/a/anything/api/space", live.addr)).send().await.unwrap();
    assert_eq!(answer.status(), 404);
    assert_eq!(answer.text().await.unwrap(), "not found");
    live.server.shutdown().await;
}

#[tokio::test]
async fn turns_and_the_control_watchdog_never_wait_on_each_other() {
    let live = start();
    let shared = live.server.shared.clone();
    let server = live.server.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let watchdog = {
        let (shared, done) = (shared.clone(), done_tx.clone());
        std::thread::spawn(move || {
            for _ in 0..20_000 {
                *lock(&shared.control) = Some(Control { owner: "phone".into(), seen: Instant::now(), acted: false, takeover: 0 });
                shared.expire_control(CONTROL_IDLE);
            }
            let _ = done.send(());
        })
    };
    let turns = std::thread::spawn(move || {
        for n in 0..20_000 {
            let owner = if n % 2 == 0 { "phone" } else { "tablet" };
            server.turn_started(owner, CancellationToken::new(), true);
            server.turn_ended(owner);
            server.close_other_sessions(None);
        }
        let _ = done_tx.send(());
    });
    for _ in 0..2 {
        done_rx.recv_timeout(Duration::from_secs(30)).expect("both loops finish: no path holds one lock while waiting for the other");
    }
    watchdog.join().unwrap();
    turns.join().unwrap();
    live.server.shutdown().await;
}

#[tokio::test]
async fn live_browser_mode_and_owner_scoped_approvals_work_and_respect_readonly() {
    struct FakeMode(Mutex<String>);
    impl ModeProvider for FakeMode {
        fn approval_mode(&self, _channel: &str, may_control: bool) -> String {
            if !may_control {
                return "read-only".into();
            }
            self.0.lock().unwrap().clone()
        }
        fn set_approval_mode(&self, _channel: &str, may_control: bool, mode: &str) -> Result<String, String> {
            if !may_control {
                return Err("read-only".into());
            }
            if !matches!(mode, "ask" | "auto" | "bypass") {
                return Err(format!("unknown mode {mode}"));
            }
            *self.0.lock().unwrap() = mode.to_string();
            Ok(mode.to_string())
        }
    }

    struct FakeApprovals {
        pending: Mutex<Vec<(String, LiveApproval)>>,
        resolved: Mutex<Vec<(String, String, omakai_proto::Decision)>>,
    }
    impl ApprovalProvider for FakeApprovals {
        fn pending_approvals(&self, owner: &str) -> Vec<LiveApproval> {
            self.pending
                .lock()
                .unwrap()
                .iter()
                .filter(|(ch, _)| ch == owner)
                .map(|(_, a)| a.clone())
                .collect()
        }
        fn resolve_approval(&self, owner: &str, id: &str, decision: omakai_proto::Decision) -> Result<(), String> {
            let mut list = self.pending.lock().unwrap();
            let Some(pos) = list.iter().position(|(ch, a)| ch == owner && a.id == id) else {
                return Err("not found".into());
            };
            if decision == omakai_proto::Decision::AllowSession && !list[pos].1.allow_always {
                return Err("once only".into());
            }
            list.remove(pos);
            self.resolved.lock().unwrap().push((owner.to_string(), id.to_string(), decision));
            Ok(())
        }
    }

    let live = start();
    let mode = Arc::new(FakeMode(Mutex::new("ask".into())));
    let approvals = Arc::new(FakeApprovals {
        pending: Mutex::new(vec![
            (
                "phone".into(),
                LiveApproval {
                    id: "ap-site".into(),
                    tool: "browser__click".into(),
                    summary: "browser click #1".into(),
                    reason: "clicks on page".into(),
                    always_ask: true,
                    allow_always: true,
                    site: Some("example.com".into()),
                },
            ),
            (
                "other".into(),
                LiveApproval {
                    id: "ap-other".into(),
                    tool: "shell".into(),
                    summary: "omakai mode bypass".into(),
                    reason: "self-control".into(),
                    always_ask: true,
                    allow_always: false,
                    site: None,
                },
            ),
        ]),
        resolved: Mutex::new(Vec::new()),
    });
    live.server.set_mode_provider(mode.clone());
    live.server.set_approval_provider(approvals.clone());

    let (_cancel, browser_url) = live.turn("phone", true);

    // Mode GET / POST works for writable link and rejects bogus values.
    let get_m = live.http.get(format!("{browser_url}/mode")).send().await.unwrap();
    assert_eq!(get_m.status(), 200);
    assert_eq!(get_m.json::<Value>().await.unwrap()["mode"], "ask");

    let set_auto = live.http.post(format!("{browser_url}/mode")).json(&json!({"mode": "auto"})).send().await.unwrap();
    assert_eq!(set_auto.status(), 200);
    assert_eq!(set_auto.json::<Value>().await.unwrap()["mode"], "auto");

    let bad = live.http.post(format!("{browser_url}/mode")).json(&json!({"mode": "bogus"})).send().await.unwrap();
    assert_eq!(bad.status(), 400);

    // Approvals GET returns only phone's approvals, and POST resolves with Allow / Always / Deny.
    let ap_resp = live.http.get(format!("{browser_url}/approvals")).send().await.unwrap();
    assert_eq!(ap_resp.status(), 200);
    let ap_json: Value = ap_resp.json().await.unwrap();
    assert_eq!(ap_json["pending_approvals"].as_array().unwrap().len(), 1);
    assert_eq!(ap_json["pending_approvals"][0]["id"], "ap-site");

    // Cross-channel approval cannot be resolved by phone.
    let hijack = live
        .http
        .post(format!("{browser_url}/approve"))
        .json(&json!({"id": "ap-other", "decision": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(hijack.status(), 400);

    // Own site approval accepts "always".
    let ok_always = live
        .http
        .post(format!("{browser_url}/approve"))
        .json(&json!({"id": "ap-site", "decision": "always"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_always.status(), 200);
    assert_eq!(
        approvals.resolved.lock().unwrap().as_slice(),
        [("phone".to_string(), "ap-site".to_string(), omakai_proto::Decision::AllowSession)]
    );

    // Ended top-level GET returns styled HTML refusal with DEFAULT_CSP; API routes keep text/plain.
    live.server.session_ended("phone");
    let ended_page = live.http.get(&browser_url).send().await.unwrap();
    assert_eq!(ended_page.status(), 403);
    assert!(ended_page.headers().get("content-type").unwrap().to_str().unwrap().starts_with("text/html"));
    assert!(ended_page.headers().get("content-security-policy").unwrap().to_str().unwrap().contains("frame-ancestors 'none'"));
    let body = ended_page.text().await.unwrap();
    assert!(body.contains("Live browser view ended"));

    let ended_api = live.http.get(format!("{browser_url}/mode")).send().await.unwrap();
    assert_eq!(ended_api.status(), 403);
    assert_eq!(ended_api.headers().get("content-type").unwrap().to_str().unwrap(), "text/plain");

    // Read-only link cannot change mode or view/answer approvals.
    let (_ro_cancel, ro_url) = live.turn("guest", false);
    let ro_m = live.http.get(format!("{ro_url}/mode")).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(ro_m["mode"], "read-only");
    assert_eq!(live.http.post(format!("{ro_url}/mode")).json(&json!({"mode": "bypass"})).send().await.unwrap().status(), 403);
    assert_eq!(
        live.http.post(format!("{ro_url}/approve")).json(&json!({"id": "ap-other", "decision": "allow"})).send().await.unwrap().status(),
        403
    );

    live.server.shutdown().await;
}

#[tokio::test]
async fn live_viewer_posts_require_json_content_type() {
    let live = start();
    let (cancel, url) = live.turn("phone", true);
    for route in ["mode", "approve", "control", "input", "stop"] {
        let endpoint = format!("{url}/{route}");
        // Missing Content-Type -> 415
        let res = live.http.post(&endpoint).body("{}").send().await.unwrap();
        assert_eq!(res.status(), 415, "missing Content-Type on /{route}");
        // Form Content-Type -> 415
        let res = live
            .http
            .post(&endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("mode=bypass")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 415, "form Content-Type on /{route}");
        // text/plain Content-Type -> 415
        let res = live
            .http
            .post(&endpoint)
            .header("Content-Type", "text/plain")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 415, "text/plain Content-Type on /{route}");
    }
    assert!(!cancel.is_cancelled(), "rejected /stop without JSON Content-Type must not cancel turn");
    live.server.shutdown().await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FakeControlState {
    Idle,
    ViewerTakeover { session_key: String, generation: u64 },
    EmergencyStopped { generation: u64 },
}

struct FakeDesktop {
    control: Mutex<(FakeControlState, u64)>,
    actions: Mutex<Vec<String>>,
    /// `(owner_channel, approval)` pairs so tests can exercise owner-scoped approvals.
    approvals: Mutex<Vec<(String, DesktopApproval)>>,
    /// Optional barrier: when set, `submit_voice` waits until either notified or `cancel` fires.
    voice_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    voice_started: Arc<tokio::sync::Notify>,
}

impl FakeDesktop {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            control: Mutex::new((FakeControlState::Idle, 0)),
            actions: Mutex::new(Vec::new()),
            approvals: Mutex::new(vec![(
                "phone".into(),
                DesktopApproval {
                    id: "ap-1".into(),
                    tool: "computer__click".into(),
                    summary: "computer click (500, 500)".into(),
                    always_ask: false,
                    allow_always: true,
                    site: None,
                },
            )]),
            voice_gate: Mutex::new(None),
            voice_started: Arc::new(tokio::sync::Notify::new()),
        })
    }
}

#[async_trait::async_trait]
impl DesktopProvider for FakeDesktop {
    async fn capture_jpeg(&self) -> Result<Vec<u8>, String> {
        Ok(vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9])
    }
    fn active_window(&self) -> String {
        "Alacritty (demo)".into()
    }
    fn is_paused(&self) -> bool {
        !matches!(self.control.lock().unwrap().0, FakeControlState::Idle)
    }
    fn is_emergency_stopped(&self) -> bool {
        matches!(self.control.lock().unwrap().0, FakeControlState::EmergencyStopped { .. })
    }
    fn can_viewer_inject(&self, owner: &str) -> bool {
        matches!(
            &self.control.lock().unwrap().0,
            FakeControlState::ViewerTakeover { session_key, .. } if session_key == owner
        )
    }
    fn take_viewer_control(&self, owner: &str) -> Result<(), String> {
        let mut guard = self.control.lock().unwrap();
        match &guard.0 {
            FakeControlState::Idle => {
                guard.1 += 1;
                let generation = guard.1;
                guard.0 = FakeControlState::ViewerTakeover { session_key: owner.to_string(), generation };
                self.actions.lock().unwrap().push(format!("takeover:{owner}"));
                Ok(())
            }
            FakeControlState::ViewerTakeover { session_key, .. } if session_key == owner => Ok(()),
            FakeControlState::ViewerTakeover { .. } => Err("Another viewer currently holds desktop control.".into()),
            FakeControlState::EmergencyStopped { .. } => Err("Desktop is emergency stopped.".into()),
        }
    }
    fn release_viewer_control(&self, owner: &str) -> Result<(), String> {
        let mut guard = self.control.lock().unwrap();
        match &guard.0 {
            FakeControlState::Idle => Ok(()),
            FakeControlState::ViewerTakeover { session_key, .. } if session_key == owner => {
                guard.0 = FakeControlState::Idle;
                self.actions.lock().unwrap().push(format!("release:{owner}"));
                Ok(())
            }
            FakeControlState::ViewerTakeover { .. } => Err("Another viewer currently holds desktop control.".into()),
            FakeControlState::EmergencyStopped { .. } => Err("Desktop is emergency stopped.".into()),
        }
    }
    fn emergency_stop(&self) {
        let mut guard = self.control.lock().unwrap();
        guard.1 += 1;
        let generation = guard.1;
        guard.0 = FakeControlState::EmergencyStopped { generation };
        self.actions.lock().unwrap().push("emergency_stop".into());
    }
    fn resume_emergency_stop(&self) {
        let mut guard = self.control.lock().unwrap();
        guard.0 = FakeControlState::Idle;
        self.actions.lock().unwrap().push("resume_emergency_stop".into());
    }
    async fn dispatch_click(&self, owner: &str, nx: f64, ny: f64, button: &str, double: bool) -> Result<(), String> {
        if !self.can_viewer_inject(owner) {
            return Err("not in control".into());
        }
        self.actions.lock().unwrap().push(format!("click:{owner}:{nx:.2},{ny:.2}:{button}:{double}"));
        Ok(())
    }
    async fn dispatch_scroll(&self, owner: &str, nx: f64, ny: f64, dx: f64, dy: f64) -> Result<(), String> {
        if !self.can_viewer_inject(owner) {
            return Err("not in control".into());
        }
        self.actions.lock().unwrap().push(format!("scroll:{owner}:{nx:.2},{ny:.2}:{dx:.0},{dy:.0}"));
        Ok(())
    }
    async fn dispatch_text(&self, owner: &str, text: &str) -> Result<(), String> {
        if !self.can_viewer_inject(owner) {
            return Err("not in control".into());
        }
        self.actions.lock().unwrap().push(format!("text:{owner}:{text}"));
        Ok(())
    }
    async fn dispatch_key(&self, owner: &str, combo: &str) -> Result<(), String> {
        if !self.can_viewer_inject(owner) {
            return Err("not in control".into());
        }
        self.actions.lock().unwrap().push(format!("key:{owner}:{combo}"));
        Ok(())
    }
    fn pending_approvals(&self, owner: Option<&str>) -> Vec<DesktopApproval> {
        let Some(owner) = owner else { return Vec::new() };
        self.approvals
            .lock()
            .unwrap()
            .iter()
            .filter(|(ch, _)| ch == owner)
            .map(|(_, a)| a.clone())
            .collect()
    }
    fn resolve_approval(
        &self,
        owner: Option<&str>,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> Result<(), String> {
        let Some(owner) = owner else { return Err("not pending".into()) };
        let mut list = self.approvals.lock().unwrap();
        let before = list.len();
        list.retain(|(ch, a)| !(ch == owner && a.id == id));
        if list.len() == before {
            return Err("not pending".into());
        }
        let word = match decision {
            omakai_proto::Decision::Allow => "allow",
            omakai_proto::Decision::AllowSession => "always",
            omakai_proto::Decision::Deny => "deny",
        };
        self.actions.lock().unwrap().push(format!("approve:{owner}:{id}:{word}"));
        Ok(())
    }
    async fn submit_voice(
        &self,
        channel: &str,
        may_control: bool,
        audio: Option<(Vec<u8>, String)>,
        text: Option<String>,
        want_tts: bool,
        cancel: CancellationToken,
    ) -> Result<DesktopVoiceReply, String> {
        let transcript = match (text, audio) {
            (Some(t), _) => t,
            (None, Some((bytes, mime))) => format!("audio({}B,{mime})", bytes.len()),
            (None, None) => return Err("empty".into()),
        };
        let gate = self.voice_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            self.voice_started.notify_waiters();
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.actions.lock().unwrap().push(format!("voice_cancelled:{channel}:{transcript}"));
                    return Err("cancelled".into());
                }
                _ = gate.notified() => {}
            }
        }
        self.actions
            .lock()
            .unwrap()
            .push(format!("voice:{channel}:{may_control}:{want_tts}:{transcript}"));
        Ok(DesktopVoiceReply {
            transcript: transcript.clone(),
            reply: format!("handled: {transcript}"),
            steered: false,
            audio_base64: None,
            audio_mime: None,
            tts_source: None,
            tts_error: None,
        })
    }
    fn stop_channel(&self, channel: &str) {
        self.actions.lock().unwrap().push(format!("stop:{channel}"));
    }
}

#[tokio::test]
async fn live_desktop_route_is_404_without_provider_and_enforces_takeover_readonly_voice_and_stop() {
    let live = start();
    let missing = live.http.get(format!("http://{}/d/anything", live.addr)).send().await.unwrap();
    assert_eq!(missing.status(), 404);

    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());

    let phone = live.server.desktop_view_url_over("phone", true, true).unwrap();
    let guest = live.server.desktop_view_url_over("guest", false, true).unwrap();
    assert_ne!(phone, guest);

    let page = live.http.get(&phone).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.headers().get("content-security-policy").unwrap().to_str().unwrap().contains("https://web.telegram.org"));
    assert!(page.text().await.unwrap().contains("Live desktop"));

    let frame = live.http.get(format!("{phone}/frame?seq=0")).send().await.unwrap();
    assert_eq!(frame.status(), 200);
    assert_eq!(frame.headers().get("x-window").unwrap(), "Alacritty (demo)");
    assert_eq!(frame.bytes().await.unwrap().as_ref(), &[0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9]);

    // Input before taking control returns 409 Conflict.
    let pre = live
        .http
        .post(format!("{phone}/input"))
        .json(&serde_json::json!({"kind": "click", "nx": 0.5, "ny": 0.5}))
        .send()
        .await
        .unwrap();
    assert_eq!(pre.status(), 409);

    // Read-only channel cannot take control or approve.
    assert_eq!(
        live.http.post(format!("{guest}/control")).json(&serde_json::json!({"active": true})).send().await.unwrap().status(),
        403
    );
    assert_eq!(
        live.http.post(format!("{guest}/approve")).json(&serde_json::json!({"id": "ap-1", "allow": true})).send().await.unwrap().status(),
        403
    );

    // Writable channel takes control, clicks, approves, and sends text + raw audio voice.
    assert_eq!(
        live.http.post(format!("{phone}/control")).json(&serde_json::json!({"active": true})).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        live.http.post(format!("{phone}/input")).json(&serde_json::json!({"kind": "click", "nx": 0.25, "ny": 0.75})).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        live.http
            .post(format!("{phone}/approve"))
            .json(&serde_json::json!({"id": "ap-1", "decision": "always"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(
        desk.actions.lock().unwrap().iter().any(|a| a == "approve:phone:ap-1:always"),
        "expected always decision recorded"
    );

    let v_text = live
        .http
        .post(format!("{phone}/voice"))
        .json(&serde_json::json!({"text": "click save"}))
        .send()
        .await
        .unwrap();
    assert_eq!(v_text.status(), 200);
    assert_eq!(v_text.json::<Value>().await.unwrap()["reply"], "handled: click save");

    let v_audio = live
        .http
        .post(format!("{phone}/voice"))
        .header("content-type", "audio/webm")
        .body(vec![1u8, 2, 3, 4, 5])
        .send()
        .await
        .unwrap();
    assert_eq!(v_audio.status(), 200);
    assert_eq!(v_audio.json::<Value>().await.unwrap()["transcript"], "audio(5B,audio/webm)");

    // Async mode returns 202 immediately with a job_id and passes `speak: false` through.
    let v_async = live
        .http
        .post(format!("{phone}/voice"))
        .json(&serde_json::json!({"text": "muted turn", "speak": false, "async": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(v_async.status(), 202);
    let job_id = v_async.json::<Value>().await.unwrap()["job_id"].as_str().unwrap().to_string();
    let mut done = None;
    for _ in 0..40 {
        let j = live.http.get(format!("{phone}/job?id={job_id}")).send().await.unwrap();
        assert_eq!(j.status(), 200);
        let body = j.json::<Value>().await.unwrap();
        if body["status"] == "done" {
            done = Some(body);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let done = done.expect("async job should finish");
    assert_eq!(done["reply"], "handled: muted turn");
    assert!(
        desk.actions.lock().unwrap().iter().any(|a| a == "voice:phone:true:false:muted turn"),
        "expected want_tts=false recorded"
    );

    // Stop kill-switch pauses desktop and immediately revokes the link.
    assert_eq!(
        live.http.post(format!("{phone}/stop")).json(&serde_json::json!({})).send().await.unwrap().status(),
        200
    );
    assert_eq!(live.http.get(&phone).send().await.unwrap().status(), 403);

    // Guest link stays valid until revoked.
    assert_eq!(live.http.get(&guest).send().await.unwrap().status(), 200);
    live.server.revoke_desktop_links("guest");
    assert_eq!(live.http.get(&guest).send().await.unwrap().status(), 403);

    live.server.shutdown().await;
}

#[tokio::test]
async fn approval_mode_endpoints_work_on_both_browser_and_desktop_views_and_respect_readonly() {
    struct FakeMode(Mutex<String>);
    impl ModeProvider for FakeMode {
        fn approval_mode(&self, _channel: &str, may_control: bool) -> String {
            if !may_control {
                return "read-only".into();
            }
            self.0.lock().unwrap().clone()
        }
        fn set_approval_mode(&self, _channel: &str, may_control: bool, mode: &str) -> Result<String, String> {
            if !may_control {
                return Err("read-only".into());
            }
            if !matches!(mode, "ask" | "auto" | "bypass") {
                return Err(format!("unknown mode {mode}"));
            }
            *self.0.lock().unwrap() = mode.to_string();
            Ok(mode.to_string())
        }
    }

    let live = start();
    let mode = Arc::new(FakeMode(Mutex::new("ask".into())));
    let desk = FakeDesktop::new();
    live.server.set_mode_provider(mode.clone());
    live.server.set_desktop_provider(desk.clone());

    // Live browser view (/s/<token>): writable can switch; read-only stays read-only.
    let (_cancel, browser_url) = live.turn("phone", true);
    let get_m = live.http.get(format!("{browser_url}/mode")).send().await.unwrap();
    assert_eq!(get_m.status(), 200);
    assert_eq!(get_m.json::<Value>().await.unwrap()["mode"], "ask");

    let set_auto = live
        .http
        .post(format!("{browser_url}/mode"))
        .json(&serde_json::json!({"mode": "auto"}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_auto.status(), 200);
    assert_eq!(set_auto.json::<Value>().await.unwrap()["mode"], "auto");

    let bad = live
        .http
        .post(format!("{browser_url}/mode"))
        .json(&serde_json::json!({"mode": "bogus"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    // Live desktop view (/d/<token>): /state reflects the updated mode and /mode switches to bypass.
    let desktop_url = live.server.desktop_view_url_over("phone", true, true).unwrap();
    let st = live.http.get(format!("{desktop_url}/state")).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(st["approval_mode"], "auto");

    let set_bypass = live
        .http
        .post(format!("{desktop_url}/mode"))
        .json(&serde_json::json!({"mode": "bypass"}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_bypass.status(), 200);
    assert_eq!(set_bypass.json::<Value>().await.unwrap()["mode"], "bypass");

    // Read-only link cannot change mode on either view.
    let ro_desk = live.server.desktop_view_url_over("guest", false, true).unwrap();
    let ro_st = live.http.get(format!("{ro_desk}/state")).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(ro_st["approval_mode"], "read-only");
    let ro_post = live
        .http
        .post(format!("{ro_desk}/mode"))
        .json(&serde_json::json!({"mode": "bypass"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ro_post.status(), 403);

    live.server.shutdown().await;
}

#[tokio::test]
async fn desktop_permission_changes_revoke_the_old_link_and_lease() {
    let live = start();
    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());
    let writable = live.server.desktop_view_url_over("phone", true, true).unwrap();
    desk.take_viewer_control("phone").unwrap();
    let readonly = live.server.desktop_view_url_over("phone", false, true).unwrap();
    assert!(!desk.is_paused());
    assert_eq!(live.get(&writable).await, 403);
    let replacement = live.server.desktop_view_url_over("phone", true, true).unwrap();
    assert_eq!(live.get(&readonly).await, 403);
    assert_eq!(live.get(&replacement).await, 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn desktop_watchdog_releases_expired_takeover_without_clearing_emergency_stop() {
    let live = start();
    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());
    for emergency in [false, true] {
        live.server.desktop_view_url_over("phone", true, true).unwrap();
        desk.take_viewer_control("phone").unwrap();
        if emergency {
            desk.emergency_stop();
        }
        live.server.shared.expire_desktop(Instant::now() + TOKEN_TTL, CONTROL_IDLE);
        assert!(lock(&live.server.shared.desktop_links).is_empty());
        assert!(!desk.can_viewer_inject("phone"));
        assert_eq!(desk.is_paused(), emergency);
        assert_eq!(desk.is_emergency_stopped(), emergency);
    }
    live.server.shutdown().await;
}

#[tokio::test]
async fn emergency_stop_blocks_remote_desktop_input_and_cannot_be_cleared_by_takeover_release() {
    let live = start();
    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());

    let phone = live.server.desktop_view_url_over("phone", true, true).unwrap();
    let tablet = live.server.desktop_view_url_over("tablet", true, true).unwrap();

    // `phone` acquires viewer takeover; `phone` can inject input, `tablet` cannot.
    let take = live
        .http
        .post(format!("{phone}/control"))
        .json(&serde_json::json!({"active": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(take.status(), 200);
    let body = take.json::<Value>().await.unwrap();
    assert_eq!(body["paused"], true);
    assert_eq!(body["in_control"], true);
    assert_eq!(body["emergency_stopped"], false);

    assert_eq!(
        live.http
            .post(format!("{phone}/input"))
            .json(&serde_json::json!({"kind": "click", "nx": 0.4, "ny": 0.6}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        live.http
            .post(format!("{tablet}/input"))
            .json(&serde_json::json!({"kind": "click", "nx": 0.4, "ny": 0.6}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    // `tablet` cannot release `phone`'s takeover lease.
    assert_eq!(
        live.http
            .post(format!("{tablet}/control"))
            .json(&serde_json::json!({"active": false}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert!(desk.can_viewer_inject("phone"));

    // Local emergency stop fires: pauses desktop AND blocks remote /d/<token> input.
    desk.emergency_stop();
    assert!(desk.is_paused());
    assert!(desk.is_emergency_stopped());
    assert!(!desk.can_viewer_inject("phone"));

    let st = live.http.get(format!("{phone}/state")).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(st["paused"], true);
    assert_eq!(st["in_control"], false);
    assert_eq!(st["emergency_stopped"], true);

    // Remote input MUST be denied (409) during emergency stop even though `paused == true`.
    let denied_input = live
        .http
        .post(format!("{phone}/input"))
        .json(&serde_json::json!({"kind": "click", "nx": 0.5, "ny": 0.5}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_input.status(), 409);

    // Releasing viewer takeover (or trying to take control again) CANNOT clear emergency stop.
    let release_resp = live
        .http
        .post(format!("{phone}/control"))
        .json(&serde_json::json!({"active": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(release_resp.status(), 409);
    assert!(desk.is_emergency_stopped());
    assert!(desk.is_paused());

    let retake_resp = live
        .http
        .post(format!("{phone}/control"))
        .json(&serde_json::json!({"active": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(retake_resp.status(), 409);
    assert!(desk.is_emergency_stopped());
    assert!(!desk.can_viewer_inject("phone"));

    // Revoking links while emergency stopped also cannot clear emergency stop.
    live.server.revoke_desktop_links("tablet");
    assert!(desk.is_emergency_stopped());
    assert!(desk.is_paused());

    // Explicit desktop resume clears emergency stop; afterwards takeover works again.
    desk.resume_emergency_stop();
    assert!(!desk.is_emergency_stopped());
    assert!(!desk.is_paused());

    assert_eq!(
        live.http
            .post(format!("{phone}/control"))
            .json(&serde_json::json!({"active": true}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        live.http
            .post(format!("{phone}/input"))
            .json(&serde_json::json!({"kind": "text", "text": "ok"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // Releasing viewer takeover returns cleanly to Idle.
    assert_eq!(
        live.http
            .post(format!("{phone}/control"))
            .json(&serde_json::json!({"active": false}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(!desk.is_paused());
    assert!(!desk.can_viewer_inject("phone"));

    live.server.shutdown().await;
}

#[tokio::test]
async fn live_desktop_approvals_are_scoped_to_their_authenticated_owner() {
    let live = start();
    let desk = FakeDesktop::new();
    desk.approvals.lock().unwrap().push((
        "work".into(),
        DesktopApproval {
            id: "ap-work".into(),
            tool: "shell".into(),
            summary: "rm -rf /tmp/work".into(),
            always_ask: false,
            allow_always: true,
            site: None,
        },
    ));
    live.server.set_desktop_provider(desk.clone());

    let phone = live.server.desktop_view_url_over("phone", true, true).unwrap();
    let work = live.server.desktop_view_url_over("work", true, true).unwrap();

    // `phone` only sees `ap-1`, never `ap-work`.
    let phone_state = live.http.get(format!("{phone}/state")).send().await.unwrap().json::<Value>().await.unwrap();
    let phone_ids: Vec<&str> = phone_state["pending_approvals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(phone_ids, vec!["ap-1"]);
    let phone_frame = live.http.get(format!("{phone}/frame")).send().await.unwrap();
    assert_eq!(phone_frame.headers().get("x-pending").unwrap(), "1");

    // `phone` cannot resolve `work`'s approval.
    let hijack = live
        .http
        .post(format!("{phone}/approve"))
        .json(&serde_json::json!({"id": "ap-work", "decision": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(hijack.status(), 400);

    // `work` still sees and can resolve its own approval.
    let work_state = live.http.get(format!("{work}/state")).send().await.unwrap().json::<Value>().await.unwrap();
    let work_ids: Vec<&str> = work_state["pending_approvals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(work_ids, vec!["ap-work"]);

    let ok = live
        .http
        .post(format!("{work}/approve"))
        .json(&serde_json::json!({"id": "ap-work", "decision": "allow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert!(desk.actions.lock().unwrap().iter().any(|a| a == "approve:work:ap-work:allow"));

    live.server.shutdown().await;
}

#[tokio::test]
async fn live_desktop_json_posts_require_json_content_type() {
    let live = start();
    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());
    let phone = live.server.desktop_view_url_over("phone", true, true).unwrap();

    for route in ["mode", "approve", "control", "input", "stop"] {
        let endpoint = format!("{phone}/{route}");
        let res = live.http.post(&endpoint).body("{}").send().await.unwrap();
        assert_eq!(res.status(), 415, "missing Content-Type on /d/<token>/{route}");

        let res = live
            .http
            .post(&endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("active=true")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 415, "form Content-Type on /d/<token>/{route}");

        let res = live
            .http
            .post(&endpoint)
            .header("Content-Type", "text/plain")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 415, "text/plain Content-Type on /d/<token>/{route}");
    }
    // Rejected /stop without JSON Content-Type must not trigger emergency stop or revoke link.
    assert!(!desk.is_emergency_stopped());
    assert_eq!(live.http.get(&phone).send().await.unwrap().status(), 200);
    live.server.shutdown().await;
}

#[tokio::test]
async fn desktop_watchdog_expires_idle_takeover_and_revoking_link_cancels_in_flight_voice_job() {
    let live = start();
    let desk = FakeDesktop::new();
    live.server.set_desktop_provider(desk.clone());

    let phone = live.server.desktop_view_url_over("phone", true, true).unwrap();

    // 1. Acquire viewer takeover, then simulate CONTROL_IDLE elapsing without viewer polls.
    assert_eq!(
        live.http.post(format!("{phone}/control")).json(&json!({"active": true})).send().await.unwrap().status(),
        200
    );
    assert!(desk.can_viewer_inject("phone"));
    assert!(desk.is_paused());

    // Calling expire_desktop past CONTROL_IDLE releases takeover cleanly without emergency stop.
    live.server.shared.expire_desktop(Instant::now() + CONTROL_IDLE + Duration::from_secs(1), CONTROL_IDLE);
    assert!(!desk.can_viewer_inject("phone"), "idle takeover must be released by watchdog");
    assert!(!desk.is_paused());

    // 2. Start a gated async voice job; a second concurrent voice job for the same channel is rejected (409).
    let gate = Arc::new(tokio::sync::Notify::new());
    *desk.voice_gate.lock().unwrap() = Some(gate.clone());
    let started = desk.voice_started.notified();
    let first = live
        .http
        .post(format!("{phone}/voice"))
        .json(&json!({"text": "long task", "async": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 202);
    tokio::time::timeout(Duration::from_secs(2), started).await.unwrap();

    let second = live
        .http
        .post(format!("{phone}/voice"))
        .json(&json!({"text": "overlap", "async": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 409, "at most 1 in-flight desktop voice job per channel");

    // 3. Revoking the desktop link cancels the in-flight voice job immediately.
    live.server.revoke_desktop_links("phone");
    for _ in 0..40 {
        if desk.actions.lock().unwrap().iter().any(|a| a == "voice_cancelled:phone:long task") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        desk.actions.lock().unwrap().iter().any(|a| a == "voice_cancelled:phone:long task"),
        "revoking desktop link must cancel in-flight desktop voice job"
    );
    assert!(lock(&live.server.shared.desktop_jobs).is_empty());

    // 4. Token expiry in expire_desktop also cancels an in-flight job and removes the link.
    let phone2 = live.server.desktop_view_url_over("phone", true, true).unwrap();
    let started2 = desk.voice_started.notified();
    let res = live
        .http
        .post(format!("{phone2}/voice"))
        .json(&json!({"text": "expiring task", "async": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    tokio::time::timeout(Duration::from_secs(2), started2).await.unwrap();

    live.server.shared.expire_desktop(Instant::now() + TOKEN_TTL + Duration::from_secs(1), CONTROL_IDLE);
    for _ in 0..40 {
        if desk.actions.lock().unwrap().iter().any(|a| a == "voice_cancelled:phone:expiring task") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        desk.actions.lock().unwrap().iter().any(|a| a == "voice_cancelled:phone:expiring task"),
        "expiring desktop link must cancel in-flight desktop voice job"
    );
    assert_eq!(live.http.get(&phone2).send().await.unwrap().status(), 403);

    live.server.shutdown().await;
}

#[test]
fn desktop_live_html_binds_in_control_and_emergency_stopped_and_has_valid_css_vars() {
    assert!(DESKTOP_HTML.contains("X-In-Control"), "must parse X-In-Control header");
    assert!(DESKTOP_HTML.contains("X-Emergency-Stopped"), "must parse X-Emergency-Stopped header");
    assert!(DESKTOP_HTML.contains("st.in_control"), "must read st.in_control from /state");
    assert!(DESKTOP_HTML.contains("st.emergency_stopped"), "must read st.emergency_stopped from /state");
    assert!(DESKTOP_HTML.contains("data.in_control"), "must read data.in_control from /control");
    assert!(DESKTOP_HTML.contains("data.emergency_stopped"), "must read data.emergency_stopped from /control");
    assert!(DESKTOP_HTML.contains("Emergency stopped (run omakai resume locally)"));
    assert!(DESKTOP_HTML.contains("Paused — Take control to interact"));
    assert!(DESKTOP_HTML.contains("svg class=\"brand-mark\""), "must include origami samurai brand mark");
    assert!(!DESKTOP_HTML.contains("var(--fg)"), "must not use undefined --fg CSS variable");
    assert!(!DESKTOP_HTML.contains("var(--border-hi)"), "must not use undefined --border-hi CSS variable");
}

#[tokio::test]
async fn cross_channel_isolation_clears_frames_preserves_mid_turn_cancel_and_wakes_revoked_long_poll() {
    let live = start();

    // 1. Channel A running turn -> read-only Channel B and writable Channel B are both refused.
    let (cancel_a, url_a) = live.turn("channel-a", true);
    let gen_a = live.server.shared.current_owner_gen();
    live.server.shared.frames_tx.send_modify(|f| {
        f.seq = 1;
        f.owner_gen = gen_a;
        f.preview = Some(Preview {
            title: "Secret A".into(),
            host: "bank.example".into(),
            jpeg: vec![0xFF, 0xD8, 0xAA, 0xFF, 0xD9],
        });
    });
    assert_eq!(live.get(&format!("{url_a}/frame?seq=0")).await, 200);

    assert_eq!(live.server.ensure_viewer_url("channel-b-ro", false).await, None);
    assert_eq!(live.server.ensure_viewer_url_outcome("channel-b-ro", false).await, EnsureViewerOutcome::Busy);
    assert_eq!(live.server.ensure_viewer_url("channel-b-rw", true).await, None);
    assert_eq!(live.server.ensure_viewer_url_outcome("channel-b-rw", true).await, EnsureViewerOutcome::Busy);
    assert!(live.server.is_busy_for("channel-b-rw"));
    assert!(!live.server.is_busy_for("channel-a"));

    // 2. Mid-turn link expiry + `ensure_viewer_url` renewal preserves `cancel_a` (Stop task) and releases control.
    assert_eq!(live.post(&format!("{url_a}/control"), json!({ "active": true })).await, 200);
    assert!(live.cdp.is_taken_over());
    for turn in lock(&live.server.shared.turns).iter_mut() {
        turn.link.as_mut().unwrap().expires_at = Instant::now() - Duration::from_secs(1);
    }
    assert_eq!(live.get(&url_a).await, 403, "expired link must 403");
    let renewed_a = live.server.ensure_viewer_url("channel-a", true).await.expect("same owner renews mid-turn");
    assert_ne!(renewed_a, url_a);
    assert!(!live.cdp.is_taken_over(), "control under expired link must be released on renewal");
    let frame_resp = live.http.get(format!("{renewed_a}/frame?seq=0")).send().await.unwrap();
    assert_eq!(frame_resp.status(), 200);
    assert_eq!(frame_resp.headers().get("x-running").unwrap().to_str().unwrap(), "1");

    // Stop task on renewed mid-turn URL still cancels the active turn!
    assert!(!cancel_a.is_cancelled());
    assert_eq!(live.post(&format!("{renewed_a}/stop"), json!({})).await, 200);
    assert!(cancel_a.is_cancelled(), "renewed mid-turn link must preserve cancel token");

    // 3. Ownership switch A (idle, with cached preview frame) -> B clears preview buffer and revokes A's token.
    let (_cancel_a2, url_a2) = live.turn("channel-a", true);
    let gen_a2 = live.server.shared.current_owner_gen();
    live.server.shared.frames_tx.send_modify(|f| {
        f.seq = f.seq.saturating_add(1);
        f.owner_gen = gen_a2;
        f.preview = Some(Preview {
            title: "Private A2".into(),
            host: "mail.example".into(),
            jpeg: vec![0xFF, 0xD8, 0xBB, 0xFF, 0xD9],
        });
    });
    live.server.turn_ended("channel-a");
    assert_eq!(live.get(&format!("{url_a2}/frame?seq=0")).await, 200);

    let url_b = live.server.ensure_viewer_url("channel-b", false).await.expect("idle switch to B succeeds");
    assert_eq!(live.get(&url_a2).await, 403, "Channel A's idle token must be revoked immediately");
    assert_eq!(live.get(&format!("{url_a2}/frame?seq=0")).await, 403);
    let b_frame = live.http.get(format!("{url_b}/frame?seq=0")).send().await.unwrap();
    assert_eq!(b_frame.status(), 204, "Channel B must never see Channel A's last preview frame");

    // 4. Mid-long-poll `/new` (`session_ended`) wakes the poll immediately and returns 403 refusal.
    let http_poll = live.http.clone();
    let poll_url = format!("{url_b}/frame?seq=999999");
    let poll_started = Instant::now();
    let poll_task = tokio::spawn(async move { http_poll.get(poll_url).send().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(60)).await;
    live.server.session_ended("channel-b");
    let poll_resp = tokio::time::timeout(Duration::from_secs(2), poll_task).await.unwrap().unwrap();
    assert!(
        poll_started.elapsed() < Duration::from_secs(2),
        "session_ended must wake long-poll immediately without waiting full 4s FRAME_POLL_WAIT"
    );
    assert_eq!(poll_resp.status(), 403, "revoked long-poll must return 403 SESSION ENDED");

    live.server.shutdown().await;
}

#[tokio::test]
async fn browser_share_modes_and_custom_share_ttl_enforce_http_capabilities() {
    struct SimpleMode;
    impl ModeProvider for SimpleMode {
        fn approval_mode(&self, _channel: &str, may_control: bool) -> String {
            if may_control { "ask".into() } else { "read-only".into() }
        }
        fn set_approval_mode(&self, _channel: &str, may_control: bool, mode: &str) -> Result<String, String> {
            if !may_control {
                return Err("read-only".into());
            }
            Ok(mode.to_string())
        }
    }

    struct SimpleApprovals;
    impl ApprovalProvider for SimpleApprovals {
        fn pending_approvals(&self, _owner: &str) -> Vec<LiveApproval> {
            vec![LiveApproval {
                id: "ap-1".into(),
                tool: "browser__click".into(),
                summary: "click".into(),
                reason: "test".into(),
                always_ask: true,
                allow_always: false,
                site: None,
            }]
        }
        fn resolve_approval(&self, _owner: &str, _id: &str, _decision: omakai_proto::Decision) -> Result<(), String> {
            Ok(())
        }
    }

    // 1. `share_mode = "off"`: `/s/` links are never minted and `/s/` routes 403, while `/v/` secret links still work!
    let live_off = start_with(|cfg| {
        cfg.share_mode = BrowserShareMode::Off;
    });
    let _secrets = collect_secrets(&live_off);
    live_off.server.turn_started("phone", CancellationToken::new(), true);
    assert_eq!(live_off.server.viewer_url("phone"), None);
    assert_eq!(live_off.server.ensure_viewer_url_outcome("phone", true).await, EnsureViewerOutcome::Off);
    assert_eq!(live_off.get(&format!("http://{}/s/0123456789abcdef0123456789abcdef", live_off.addr)).await, 403);
    let sec_url = live_off.secret_url("phone", "sec-still-works");
    assert_eq!(live_off.get(&sec_url).await, 200, "/v/ secret links remain unaffected when browser share_mode = off");
    live_off.server.shutdown().await;

    // 2. `share_mode = "view"`: even a writable channel (`may_control = true`) is strictly watch-only on HTTP routes!
    let live_view = start_with(|cfg| {
        cfg.share_mode = BrowserShareMode::View;
    });
    live_view.server.set_mode_provider(Arc::new(SimpleMode));
    live_view.server.set_approval_provider(Arc::new(SimpleApprovals));
    let (cancel_view, view_url) = live_view.turn("writable-chat", true);
    let html = live_view.http.get(&view_url).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("const mayControl = false;"));

    let gen_v = live_view.server.shared.current_owner_gen();
    live_view.server.shared.frames_tx.send_modify(|f| {
        f.seq = 1;
        f.owner_gen = gen_v;
        f.preview = Some(Preview {
            title: "Watch Only".into(),
            host: "example.com".into(),
            jpeg: vec![0xFF, 0xD8, 0x01, 0xFF, 0xD9],
        });
    });
    let frame_v = live_view.http.get(format!("{view_url}/frame?seq=0")).send().await.unwrap();
    assert_eq!(frame_v.status(), 200);
    assert_eq!(frame_v.headers().get("x-pending-approval").unwrap().to_str().unwrap(), "0");

    let mode_v = live_view.http.get(format!("{view_url}/mode")).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(mode_v["may_control"], false);
    assert_eq!(mode_v["mode"], "read-only");

    assert_eq!(live_view.post(&format!("{view_url}/control"), json!({ "active": true })).await, 403);
    assert_eq!(live_view.post(&format!("{view_url}/input"), json!({ "kind": "text", "text": "hi" })).await, 403);
    assert_eq!(
        live_view.post(&format!("{view_url}/approve"), json!({ "id": "ap-1", "decision": "allow" })).await,
        403
    );
    assert_eq!(live_view.post(&format!("{view_url}/mode"), json!({ "mode": "bypass" })).await, 403);
    assert_eq!(live_view.post(&format!("{view_url}/stop"), json!({})).await, 200);
    assert!(cancel_view.is_cancelled());
    live_view.server.shutdown().await;

    // 3. `share_mode = "takeover"` + custom `share_ttl_secs = 45` sets link lifetime to 45s instead of 900s!
    let live_takeover = start_with(|cfg| {
        cfg.share_mode = BrowserShareMode::Takeover;
        cfg.share_ttl_secs = 45;
    });
    live_takeover.server.set_mode_provider(Arc::new(SimpleMode));
    live_takeover.server.set_approval_provider(Arc::new(SimpleApprovals));
    let (_cancel_t, takeover_url) = live_takeover.turn("writable-chat", true);
    {
        let turns = lock(&live_takeover.server.shared.turns);
        let link = turns[0].link.as_ref().unwrap();
        let ttl = link.expires_at.duration_since(link.created_at);
        assert_eq!(ttl, Duration::from_secs(45));
    }
    assert_eq!(live_takeover.post(&format!("{takeover_url}/control"), json!({ "active": true })).await, 200);
    assert_eq!(
        live_takeover.post(&format!("{takeover_url}/approve"), json!({ "id": "ap-1", "decision": "allow" })).await,
        200
    );
    assert_eq!(live_takeover.post(&format!("{takeover_url}/mode"), json!({ "mode": "auto" })).await, 200);

    // Advance expiry past custom TTL and verify HTTP 403 across routes.
    for turn in lock(&live_takeover.server.shared.turns).iter_mut() {
        turn.link.as_mut().unwrap().expires_at = Instant::now() - Duration::from_millis(1);
    }
    assert_eq!(live_takeover.get(&takeover_url).await, 403);
    assert_eq!(live_takeover.get(&format!("{takeover_url}/frame?seq=0")).await, 403);
    assert_eq!(live_takeover.post(&format!("{takeover_url}/control"), json!({ "active": false })).await, 403);
    live_takeover.server.shutdown().await;
}

#[tokio::test]
async fn late_turn_promotion_wires_stop_cancel_and_text_only_turns_preserve_idle_viewer() {
    let live = start();

    // 1. Text-only turns on Channel B, Desktop, and Trigger do NOT revoke Channel A's idle `/browser` link.
    let url_a_idle = live.server.ensure_viewer_url("channel-a", true).await.expect("idle /browser for A");
    assert_eq!(live.get(&url_a_idle).await, 200);

    let text_b_cancel = CancellationToken::new();
    live.server.turn_started("channel-b", text_b_cancel, true);
    assert_eq!(
        live.get(&url_a_idle).await,
        200,
        "starting a text-only turn on Channel B must not revoke Channel A's idle /browser link"
    );
    live.server.turn_ended("channel-b");
    assert_eq!(live.get(&url_a_idle).await, 200);

    {
        let _desktop_text = live.cdp.register_turn(crate::DESKTOP_BROWSER_OWNER, CancellationToken::new());
        let _trigger_text = live.cdp.register_turn(crate::TRIGGER_BROWSER_OWNER, CancellationToken::new());
        assert_eq!(
            live.get(&url_a_idle).await,
            200,
            "text-only desktop and trigger turns must not revoke Channel A's idle /browser link"
        );
        assert!(!live.server.is_busy_for("channel-a"));
    }

    // 2. Late turn promotion: Channel A runs a browser turn -> Channel B starts a turn while A runs ->
    // A finishes -> B calls `/browser` -> B gets Ready link AND POST /s/<token>/stop cancels B's CancellationToken!
    let (_cancel_a, url_a_run) = live.turn("channel-a", true);
    assert_eq!(url_a_run, url_a_idle);

    let cancel_b = CancellationToken::new();
    live.server.turn_started("channel-b", cancel_b.clone(), true);
    assert_eq!(live.server.ensure_viewer_url_outcome("channel-b", true).await, EnsureViewerOutcome::Busy);

    // Channel A's turn finishes while Channel B's turn is still running.
    live.server.turn_ended("channel-a");

    let url_b = match live.server.ensure_viewer_url_outcome("channel-b", true).await {
        EnsureViewerOutcome::Ready(u) => u,
        other => panic!("expected Ready for late-promoted Channel B, got {other:?}"),
    };
    assert_eq!(live.get(&url_a_run).await, 403, "Channel A's idle link must be revoked once B claims /browser");

    let b_poll = live.http.get(format!("{url_b}/frame?seq=0")).send().await.unwrap();
    assert_eq!(b_poll.status(), 204);
    assert_eq!(b_poll.headers().get("x-running").unwrap().to_str().unwrap(), "1");

    assert!(!cancel_b.is_cancelled());
    assert_eq!(live.post(&format!("{url_b}/stop"), json!({})).await, 200);
    assert!(
        cancel_b.is_cancelled(),
        "Stop button on late-promoted viewer link must cancel Channel B's running turn"
    );
    live.server.turn_ended("channel-b");

    // 3. Desktop and Trigger turns actively using the browser make channel `/browser` return `Busy` until they end.
    for non_channel in [crate::DESKTOP_BROWSER_OWNER, crate::TRIGGER_BROWSER_OWNER] {
        let nc_cancel = CancellationToken::new();
        let nc_turn = live.cdp.register_turn(non_channel, nc_cancel.clone());
        {
            let _tool_lease = live.cdp.enter_tool_for_owner(non_channel, &nc_cancel).await.unwrap();
            assert!(live.server.is_busy_for("channel-a"));
            assert_eq!(
                live.server.ensure_viewer_url_outcome("channel-a", true).await,
                EnsureViewerOutcome::Busy
            );
        }
        // Even between tool calls while the desktop/trigger turn is still thinking/running, `/browser` stays Busy!
        assert!(live.server.is_busy_for("channel-a"), "{non_channel} turn still running");
        assert_eq!(
            live.server.ensure_viewer_url_outcome("channel-a", true).await,
            EnsureViewerOutcome::Busy
        );

        // Once the desktop/trigger turn finishes (`nc_turn` drops), Channel A can claim `/browser` immediately.
        drop(nc_turn);
        assert!(!live.server.is_busy_for("channel-a"));
        assert!(matches!(
            live.server.ensure_viewer_url_outcome("channel-a", true).await,
            EnsureViewerOutcome::Ready(_)
        ));
    }

    live.server.shutdown().await;
}

#[tokio::test]
async fn viewer_url_survives_turn_ended_for_undisturbed_active_owner_final_picture() {
    let live = start();

    // 1. Owner A starts a turn, obtains a viewer link mid-turn, and finishes its turn (`turn_ended("A")`).
    //    Immediately calling `viewer_url("A")` (as the channel runner does for the deferred post-turn
    //    final picture) still returns `Some(url)` while A remains the undisturbed `active_owner`.
    let (_cancel_a, url_a_mid) = live.turn("A", true);
    assert_eq!(live.get(&url_a_mid).await, 200);
    live.server.turn_ended("A");

    let url_a_post = live
        .server
        .viewer_url("A")
        .expect("undisturbed active_owner A must retain viewer_url right after turn_ended");
    assert_eq!(url_a_post, url_a_mid);
    assert_eq!(live.get(&url_a_post).await, 200);
    assert_eq!(
        live.server.viewer_url("B"),
        None,
        "non-active conversation B without a running turn must not acquire viewer_url"
    );

    // 2. Fast browser turn where A2 used a `browser__*` tool (claiming `active_owner` via
    //    `enter_tool_for_owner`) and finished BEFORE any mid-turn picture minted `turn.link`:
    //    calling `viewer_url("A2")` right after `turn_ended("A2")` still mints and returns `Some(url)`!
    let cancel_a2 = CancellationToken::new();
    live.server.turn_started("A2", cancel_a2.clone(), true);
    {
        let _lease = live.cdp.enter_tool_for_owner("A2", &cancel_a2).await.unwrap();
    }
    live.server.turn_ended("A2");
    let url_a2_post = live
        .server
        .viewer_url("A2")
        .expect("fast browser turn on undisturbed active_owner A2 must mint viewer_url post-turn");
    assert_eq!(live.get(&url_a2_post).await, 200);

    // 3. Once another conversation claims the browser (or `session_ended` runs), post-turn
    //    `viewer_url` for the superseded owner returns `None`.
    let url_b = live.server.ensure_viewer_url("B", true).await.expect("B claims idle viewer");
    assert_eq!(live.get(&url_b).await, 200);
    assert_eq!(live.server.viewer_url("A2"), None);
    assert_eq!(live.get(&url_a2_post).await, 403);

    live.server.session_ended("B");
    assert_eq!(live.server.viewer_url("B"), None);

    live.server.shutdown().await;
}
