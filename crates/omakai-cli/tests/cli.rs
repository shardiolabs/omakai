//! Runs the real `omakai` binary against a fake daemon: a unix listener that answers each
//! request with scripted frames.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use omakai_proto::*;

struct Fake {
    dir: tempfile::TempDir,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Fake {
    /// Start a daemon whose `handler` returns the frames to send for each request.
    fn start(mut handler: impl FnMut(&Request) -> Vec<Frame> + Send + 'static) -> Fake {
        Fake::start_routed(move |conn, request| handler(request).into_iter().map(|f| (conn, f)).collect())
    }

    /// Like `start`, but the handler sees which connection (0, 1, ...) sent the request and
    /// says which connection each frame goes to.
    fn start_routed(handler: impl FnMut(usize, &Request) -> Vec<(usize, Frame)> + Send + 'static) -> Fake {
        let fake = Fake::down();
        let listener = UnixListener::bind(fake.dir.path().join("run/omakaid.sock")).unwrap();
        let requests = fake.requests.clone();
        let handler = Arc::new(Mutex::new(handler));
        let conns: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>> = Arc::default();
        std::thread::spawn(move || {
            for (conn, stream) in listener.incoming().enumerate() {
                let Ok(stream) = stream else { break };
                conns.lock().unwrap().push(stream.try_clone().unwrap());
                let (requests, handler, conns) = (requests.clone(), handler.clone(), conns.clone());
                std::thread::spawn(move || {
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        let request: Request = serde_json::from_str(&line).unwrap();
                        let frames = (handler.lock().unwrap())(conn, &request);
                        requests.lock().unwrap().push(request);
                        for (to, frame) in frames {
                            // A client that already left is not this test's concern.
                            let _ = (&conns.lock().unwrap()[to]).write_all(encode(&frame).as_bytes());
                        }
                    }
                });
            }
        });
        fake
    }

    /// Directories only; nothing listens on the socket.
    fn down() -> Fake {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["run", "config", "bin", "sysbin"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        // Standard utilities the tests and stub scripts need, without exposing a real
        // /usr/bin/keystone from the host ahead of <temp>/bin stubs.
        let sysbin = dir.path().join("sysbin");
        for tool in [
            "sh", "bash", "sleep", "touch", "cat", "echo", "true", "false", "rm", "cp", "mv", "mkdir", "git", "env",
            "printf", "grep", "sed", "awk", "stty", "head", "tail", "cut", "tr", "wc", "sort", "ls",
        ] {
            if let Some(real) = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()) {
                let _ = std::os::unix::fs::symlink(real, sysbin.join(tool));
            }
        }
        Fake { dir, requests: Arc::default() }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    /// Put an executable shell script on the PATH the binary will see.
    fn stub(&self, name: &str, body: &str) {
        let path = self.dir.path().join("bin").join(name);
        omakai_testkit::write_executable(&path, &format!("#!/bin/sh\n{body}\n"));
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> Run {
        self.run_with_stdin(args, None)
    }

    /// The binary with this fake's directories, ready to be given more.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_omakai"));
        cmd.args(args)
            .env("OMAKAI_STATE_DIR", self.dir.path().join("state"))
            .env("OMAKAI_RUNTIME_DIR", self.dir.path().join("run"))
            .env("OMAKAI_CONFIG_DIR", self.config())
            // Recipes are read by the CLI itself: never the ones of whoever runs the tests.
            .env("OMAKAI_DATA_DIR", self.dir.path().join("data"))
            .env("OMAKAI_CACHE_DIR", self.dir.path().join("cache"))
            .env("OMAKAI_SHARE_DIR", self.dir.path().join("share"))
            .env("PATH", format!("{}:{}", self.dir.path().join("bin").display(), self.dir.path().join("sysbin").display()))
            // Keystone is also looked for in ~/.local/bin: a home of its own keeps a real one out.
            .env("HOME", self.dir.path().join("home"))
            .env("STUB_LOG", self.dir.path().join("log"))
            .current_dir(self.dir.path());
        cmd
    }

    fn run_with_stdin(&self, args: &[&str], stdin_data: Option<&str>) -> Run {
        let mut cmd = self.command(args);
        if let Some(data) = stdin_data {
            let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(data.as_bytes()).unwrap();
            Run::from(child.wait_with_output().unwrap())
        } else {
            Run::from(cmd.stdin(Stdio::null()).output().unwrap())
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.requests.lock().unwrap().iter().map(|r| r.call.clone()).collect()
    }
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl From<Output> for Run {
    fn from(o: Output) -> Run {
        Run {
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8(o.stdout).unwrap(),
            stderr: String::from_utf8(o.stderr).unwrap(),
        }
    }
}

fn ok(id: u64, result: Reply) -> Frame {
    Frame::Result { id, result }
}

fn ev(id: u64, event: Event) -> Frame {
    Frame::Event { id, event }
}

fn status(state: State) -> Status {
    Status {
        protocol: PROTOCOL_VERSION,
        version: "0.1.0".into(),
        state,
        model: Some(ActiveModel { recipe: "fast".into(), model: "fast".into(), context_tokens: 32768, location: "local".into() }),
        pending_approvals: vec![],
        pending_secrets: vec![],
        busy_sessions: vec![],
        keep: Default::default(),
        approval_mode: Default::default(),
        asleep: None,
        model_problem: None,
        artifacts_url: None,
        fixed_prompt_tokens: None,
        computer_enabled: false,
        desktop_paused: false,
        desktop_emergency_stopped: false,
        desktop_overlay: None,
    }
}

fn recipes() -> Vec<RecipeInfo> {
    vec![
        RecipeInfo {
            name: "fast".into(),
            description: "Small and quick".into(),
            context_tokens: Some(32768),
            tokens_per_second: Some(45.0),
            tool_call_score: Some("28/30".into()),
            download_mib: Some(5200),
            downloaded: true,
            active: true,
            source: "shipped".into(),
            provider: "keystone".into(),
            recommended: false,
            optional: false,
            ..Default::default()
        },
        RecipeInfo {
            name: "max".into(),
            description: "Long context".into(),
            context_tokens: Some(300000),
            unfit_reason: Some("needs 24 GB of GPU memory".into()),
            source: "community".into(),
            provider: "omarchy".into(),
            recommended: false,
            optional: false,
            ..Default::default()
        },
    ]
}

fn approval() -> Approval {
    Approval {
        id: "a1".into(),
        session: "s1".into(),
        tool: "omarchy".into(),
        summary: "omarchy theme set nord".into(),
        reason: "changes the desktop".into(),
        always_ask: false,
        once_only: false,
        site: None,
        channel: None,
    }
}

fn lines<T: serde::de::DeserializeOwned>(stdout: &str) -> Vec<T> {
    stdout.lines().map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"))).collect()
}

const NOT_RUNNING: &str = "omakaid is not running. Start it with: omakai daemon start";

// ---- connection ----

#[test]
fn missing_socket_says_how_to_start_the_daemon() {
    let run = Fake::down().run(&["status"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.stderr.trim(), NOT_RUNNING);
    assert_eq!(run.stdout, "");
}

#[test]
fn daemon_error_is_exit_1_with_its_message() {
    let fake = Fake::start(|r| {
        vec![Frame::Error { id: r.id, error: ErrorBody { code: "internal".into(), message: "The database is locked.".into() } }]
    });
    let run = fake.run(&["sessions"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.stderr.trim(), "The database is locked.");
}

#[test]
fn usage_errors_are_exit_2() {
    let fake = Fake::down();
    assert_eq!(fake.run(&["model", "use"]).code, 2);
    assert_eq!(fake.run(&["approve", "a1", "--deny", "--session"]).code, 2);
    assert_eq!(fake.run(&["approve", "a1", "--deny", "--always"]).code, 2);
    assert_eq!(fake.run(&["--no-such-flag"]).code, 2);
    // The chat needs a terminal; the tests have none.
    let run = fake.run(&[]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("needs a terminal"), "{}", run.stderr);
}

// ---- status and watch ----

#[test]
fn status_json_is_the_protocol_status() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]);
    let run = fake.run(&["status", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, encode(&status(State::Idle)));
    assert_eq!(fake.calls(), [Call::Status]);
}

#[test]
fn a_model_that_could_not_be_loaded_is_shown_with_the_reason_not_as_asleep() {
    let fake = Fake::start(|r| {
        let mut s = status(State::ModelDown);
        s.model = None;
        s.asleep = Some("fast".into());
        s.model_problem = Some("fast could not be loaded: Keystone's server role is not running. Start it with `keystone start server`".into());
        vec![ok(r.id, Reply::Status { status: s })]
    });
    for command in ["status", "doctor"] {
        let run = fake.run(&[command]);
        assert!(run.stdout.contains("not running. fast could not be loaded") && run.stdout.contains("keystone start server"), "{command}: {}", run.stdout);
        assert!(!run.stdout.contains("asleep") && !run.stdout.contains("loads when you ask"), "{command}: {}", run.stdout);
    }
}

#[test]
fn status_for_people_is_compact() {
    let fake = Fake::start(|r| {
        let mut s = status(State::WaitingApproval);
        s.pending_approvals.push(approval());
        vec![ok(r.id, Reply::Status { status: s })]
    });
    let run = fake.run(&["status"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.contains("waiting for approval"), "{}", run.stdout);
    assert!(run.stdout.contains("fast"), "{}", run.stdout);
    assert!(run.stdout.contains("32k"), "{}", run.stdout);
    assert!(run.stdout.contains("a1"), "{}", run.stdout);
    assert!(run.stdout.contains("omarchy theme set nord"), "{}", run.stdout);
    assert!(run.stdout.lines().count() <= 4, "{}", run.stdout);
}

#[test]
fn watch_json_prints_one_status_per_change() {
    let fake = Fake::start(|r| {
        vec![
            ev(r.id, Event::Status { status: status(State::Idle) }),
            ev(r.id, Event::Status { status: status(State::Thinking) }),
            ok(r.id, Reply::Ok),
        ]
    });
    let run = fake.run(&["watch", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(lines::<Status>(&run.stdout), [status(State::Idle), status(State::Thinking)]);
    assert_eq!(fake.calls(), [Call::Subscribe]);
}

#[test]
fn watch_without_the_daemon_is_exit_1() {
    let run = Fake::down().run(&["watch", "--json"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.stdout, "");
}

#[test]
fn bypass_switches_use_the_mode_request() {
    use omakai_proto::ApprovalMode;
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]);
    assert_eq!(fake.run(&["bypass", "on"]).code, 0);
    assert_eq!(fake.run(&["bypass", "off"]).code, 0);
    assert_eq!(fake.calls(), [Call::Mode { mode: ApprovalMode::Bypass }, Call::Mode { mode: ApprovalMode::Ask }]);
}

// ---- model ----

#[test]
fn model_endpoint_add_and_remove_send_where_the_key_is_never_the_key() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: recipes() })]);
    let run = fake.run(&["model", "endpoint", "add", "big", "https://api.example.invalid/v1", "--model", "big-1", "--key-env", "BIG_KEY", "--context", "128000"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Added big") && run.stdout.contains("omakai model use big"), "{}", run.stdout);
    let run = fake.run(&["model", "endpoint", "add", "desk", "http://127.0.0.1:8080/v1", "--model", "qwen", "--key-file", "/etc/omakai-test/desk.key"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let run = fake.run(&["model", "endpoint", "remove", "big"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout.trim(), "Removed big.");
    assert_eq!(
        fake.calls(),
        [
            Call::ModelEndpointAdd(omakai_proto::EndpointParams {
                name: "big".into(),
                base_url: "https://api.example.invalid/v1".into(),
                model: "big-1".into(),
                api_key_env: Some("BIG_KEY".into()),
                api_key_file: None,
                context_tokens: Some(128000),
            }),
            Call::ModelEndpointAdd(omakai_proto::EndpointParams {
                name: "desk".into(),
                base_url: "http://127.0.0.1:8080/v1".into(),
                model: "qwen".into(),
                api_key_env: None,
                api_key_file: Some("/etc/omakai-test/desk.key".into()),
                context_tokens: None,
            }),
            Call::ModelEndpointRemove { name: "big".into() },
        ]
    );
    // The model id is required, and a key comes from one place.
    assert_eq!(fake.run(&["model", "endpoint", "add", "x", "http://127.0.0.1:1/v1"]).code, 2);
    assert_eq!(fake.run(&["model", "endpoint", "add", "x", "http://127.0.0.1:1/v1", "--model", "m", "--key-env", "A", "--key-file", "b"]).code, 2);
}

#[test]
fn model_connect_auto_discovers_v1_models_saves_key_and_switches() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = sock.read(&mut buf).unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
        assert!(req.contains("get /v1/models"), "{req}");
        assert!(req.contains("authorization: bearer sk-pipe-test"), "{req}");
        let body = r#"{"data":[{"id":"qwen4-remote","context_length":65536}]}"#;
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        sock.write_all(resp.as_bytes()).unwrap();
    });

    let fake = Fake::start(|r| match &r.call {
        Call::ModelList | Call::ModelEndpointAdd(_) => vec![ok(r.id, Reply::Models { models: recipes() })],
        Call::ModelUse { name, .. } => vec![ok(
            r.id,
            Reply::Model { model: ActiveModel { recipe: name.clone(), model: name.clone(), context_tokens: 65536, location: "local".into() } },
        )],
        other => panic!("unexpected call: {other:?}"),
    });

    let raw_url = format!("127.0.0.1:{}", addr.port());
    let run = fake.run_with_stdin(&["model", "connect", &raw_url, "--key-stdin"], Some("sk-pipe-test\n"));
    server.join().unwrap();
    assert_eq!(run.code, 0, "stderr: {}\nstdout: {}", run.stderr, run.stdout);
    assert!(run.stdout.contains("Connected qwen4-remote"), "{}", run.stdout);

    let calls = fake.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    let Call::ModelEndpointAdd(params) = &calls[1] else { panic!("expected ModelEndpointAdd: {calls:?}") };
    assert_eq!(params.name, "qwen4-remote");
    assert_eq!(params.base_url, format!("http://127.0.0.1:{}/v1", addr.port()));
    assert_eq!(params.model, "qwen4-remote");
    assert_eq!(params.context_tokens, Some(65536));
    let key_file = params.api_key_file.as_ref().expect("managed key file");
    assert_eq!(std::fs::read_to_string(key_file).unwrap().trim(), "sk-pipe-test");
    assert_eq!(calls[2], Call::ModelUse { name: "qwen4-remote".into(), download_ok: None, engine_ok: None });
}

#[test]
fn model_connect_with_unset_key_env_and_explicit_model_proceeds_for_daemon() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf);
        let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        sock.write_all(resp.as_bytes()).unwrap();
    });

    let fake = Fake::start(|r| match &r.call {
        Call::ModelList | Call::ModelEndpointAdd(_) => vec![ok(r.id, Reply::Models { models: recipes() })],
        Call::ModelUse { name, .. } => vec![ok(
            r.id,
            Reply::Model { model: ActiveModel { recipe: name.clone(), model: name.clone(), context_tokens: 32768, location: "local".into() } },
        )],
        other => panic!("unexpected call: {other:?}"),
    });

    let raw_url = format!("127.0.0.1:{}", addr.port());
    let run = fake.run(&["model", "connect", &raw_url, "--model", "remote-1", "--key-env", "OMAKAI_UNSET_DAEMON_KEY"]);
    server.join().unwrap();
    assert_eq!(run.code, 0, "stderr: {}\nstdout: {}", run.stderr, run.stdout);
    let calls = fake.calls();
    let Call::ModelEndpointAdd(params) = &calls[1] else { panic!("expected ModelEndpointAdd: {calls:?}") };
    assert_eq!(params.api_key_env.as_deref(), Some("OMAKAI_UNSET_DAEMON_KEY"));
    assert_eq!(params.api_key_file, None);
}

#[test]
fn model_connect_explicit_auto_uses_top_eligible_discovered_context() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        let body = r#"{
            "data": [
                {"id": "bge-m3", "context_length": 8192, "shardio": {"availability_state": "available", "class": "embed", "supports_tools": false}},
                {"id": "muse-offline", "context_length": 131072, "shardio": {"availability_state": "temporarily_unavailable", "class": "reasoning", "supports_tools": true}},
                {"id": "qwen4-35b-a3b", "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true, "context_limit": 65536}}
            ]
        }"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).unwrap();
    });

    let fake = Fake::start(|r| match &r.call {
        Call::ModelList | Call::ModelEndpointAdd(_) => vec![ok(r.id, Reply::Models { models: recipes() })],
        Call::ModelUse { name, .. } => vec![ok(
            r.id,
            Reply::Model {
                model: ActiveModel {
                    recipe: name.clone(),
                    model: "qwen4-35b-a3b".into(),
                    context_tokens: 65536,
                    location: "local".into(),
                },
            },
        )],
        other => panic!("unexpected call: {other:?}"),
    });

    let raw_url = format!("http://127.0.0.1:{}/v1", addr.port());
    let run = fake.run(&["model", "connect", &raw_url, "--model", "AUTO", "--name", "shardio"]);
    server.join().unwrap();
    assert_eq!(run.code, 0, "stderr: {}\nstdout: {}", run.stderr, run.stdout);

    let calls = fake.calls();
    let Call::ModelEndpointAdd(params) = &calls[1] else { panic!("expected ModelEndpointAdd: {calls:?}") };
    assert_eq!(params.name, "shardio");
    assert_eq!(params.model, "auto");
    assert_eq!(params.context_tokens, Some(65536));
}

#[test]
fn model_list_json_is_one_recipe_per_line() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: recipes() })]);
    let run = fake.run(&["model", "list", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(lines::<RecipeInfo>(&run.stdout), recipes());
    assert_eq!(fake.calls(), [Call::ModelList]);
}

/// The new field is only there when something needs setting up, and comes through as it is.
#[test]
fn model_list_json_carries_what_needs_setup_and_nothing_else_new() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: new_machine() })]);
    let run = fake.run(&["model", "list", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    // Every model, one per line, in the daemon's order: no heading, nothing left out.
    assert_eq!(lines::<RecipeInfo>(&run.stdout), new_machine());
    let rows = lines::<serde_json::Value>(&run.stdout);
    assert_eq!(rows[2]["needs_setup"], "needs Keystone, which is not installed");
    assert!(rows[0].get("needs_setup").is_none(), "{}", rows[0]);
    let known = [
        "name", "description", "context_tokens", "tokens_per_second", "tool_call_score", "gpu_mib", "ram_mib", "download_mib", "downloaded", "active",
        "unfit_reason", "source", "provider", "recommended", "optional",
    ];
    let mut keys: Vec<&str> = rows[0].as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut known = known.to_vec();
    known.sort_unstable();
    assert_eq!(keys, known);
}

/// What `omakai model list` answers on a machine that just got Omakai: Omarchy's models,
/// most of which it cannot run, and Omakai's own recipes waiting for Keystone.
fn new_machine() -> Vec<RecipeInfo> {
    let omarchy = |name: &str, unfit: Option<&str>| RecipeInfo {
        name: name.into(),
        description: format!("{name}, an Omarchy local model."),
        context_tokens: Some(262144),
        downloaded: unfit.is_none(),
        unfit_reason: unfit.map(str::to_string),
        source: "omarchy".into(),
        provider: "omarchy".into(),
        ..Default::default()
    };
    let recipe = |name: &str, about: &str, recommended: bool| RecipeInfo {
        name: name.into(),
        description: about.into(),
        context_tokens: Some(32768),
        tokens_per_second: Some(40.0),
        download_mib: Some(20285),
        source: "shipped".into(),
        provider: "keystone".into(),
        recommended,
        optional: !recommended,
        needs_setup: Some("needs Keystone, which is not installed".into()),
        ..Default::default()
    };
    vec![
        omarchy("big-one", Some("runtime vllm can't run on this GPU")),
        omarchy("inkling-mini", None),
        recipe("qwen4-35b-a3b-8gib", "Qwen4 35B-A3B for an 8 GB NVIDIA GPU.", true),
        recipe("gemma4-26b-8gib", "Optional. Gemma 4 26B-A4B.", false),
        omarchy("huge-one", Some("runtime vllm can't run on this GPU")),
    ]
}

#[test]
fn model_list_has_headings_and_shows_what_is_in_use_first() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: recipes() })]);
    let run = fake.run(&["model", "list"]);
    assert_eq!(run.code, 0);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 4, "{}", run.stdout);
    assert_eq!(rows[0].split_whitespace().collect::<Vec<_>>(), ["MODEL", "SOURCE", "CONTEXT", "SPEED", "TOOLS", "SIZE", "STATE", "ABOUT"]);
    // Each heading sits over its column.
    for (heading, cell) in [("SOURCE", "keystone"), ("CONTEXT", "32k"), ("SPEED", "45 t/s"), ("TOOLS", "28/30"), ("STATE", "downloaded"), ("ABOUT", "Small and quick")] {
        assert_eq!(rows[0].find(heading), rows[1].find(cell), "{heading}:\n{}", run.stdout);
    }
    assert!(rows[1].starts_with("* fast"), "{}", rows[1]);
    // The one that does not fit is counted, not listed; not a terminal, so nothing is dimmed.
    assert_eq!(rows[2], "1 more does not fit this machine. See it with: omakai model list --all");
    // Nobody here has added a recipe yet, so where more come from is said.
    assert_eq!(rows[3], "Find more models with: omakai model browse");
    assert!(!run.stdout.contains('\u{1b}'), "{}", run.stdout);
}

#[test]
fn model_list_all_adds_the_models_that_do_not_fit_with_the_reason() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: recipes() })]);
    let run = fake.run(&["model", "list", "--all"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 4, "{}", run.stdout);
    assert!(rows[1].starts_with("* fast"), "{}", rows[1]);
    assert!(rows[2].starts_with("  max"), "{}", rows[2]);
    assert!(rows[2].contains("omarchy") && rows[2].contains("300k"), "{}", rows[2]);
    assert!(rows[2].ends_with("does not fit: needs 24 GB of GPU memory"), "{}", rows[2]);
}

#[test]
fn model_list_on_a_new_machine_puts_what_can_be_used_first_and_says_what_to_run() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: new_machine() })]);
    let run = fake.run(&["model", "list"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let rows: Vec<&str> = run.stdout.lines().collect();
    let names: Vec<&str> = rows[1..4].iter().map(|r| r.split_whitespace().next().unwrap()).collect();
    assert_eq!(names, ["qwen4-35b-a3b-8gib", "inkling-mini", "gemma4-26b-8gib"], "recommended, ready, then waiting:\n{}", run.stdout);
    assert!(rows[1].contains("needs setup") && rows[1].contains("recommended for this machine. needs Keystone, which is not installed. Qwen4"), "{}", rows[1]);
    assert!(rows[2].contains("downloaded") && !rows[2].contains("needs"), "{}", rows[2]);
    assert_eq!(
        rows[4..],
        [
            "2 more do not fit this machine. See them with: omakai model list --all",
            "To use a model that needs Keystone, run: omakai model setup",
            "Find more models with: omakai model browse"
        ],
        "{}",
        run.stdout
    );

    let run = fake.run(&["model", "list", "--all"]);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 8, "{}", run.stdout);
    assert!(rows[4].starts_with("  big-one") && rows[5].starts_with("  huge-one"), "{}", run.stdout);
    assert_eq!(rows[6], "To use a model that needs Keystone, run: omakai model setup");
}

#[test]
fn model_list_with_nothing_to_use_yet_ends_with_what_a_new_user_does() {
    // Only Omakai's recipes, waiting for Keystone.
    let waiting: Vec<RecipeInfo> = new_machine().into_iter().filter(|r| r.provider == "keystone").collect();
    let fake = Fake::start(move |r| vec![ok(r.id, Reply::Models { models: waiting.clone() })]);
    let run = fake.run(&["model", "list"]);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 5, "{}", run.stdout);
    assert_eq!(rows[3..], ["No model can be used yet. Set one up with: omakai model setup", "Find more models with: omakai model browse"]);

    // Nothing fits at all: the models are listed anyway, with the reason, and the same line.
    let unfit: Vec<RecipeInfo> = new_machine().into_iter().filter(|r| r.unfit_reason.is_some()).collect();
    let fake = Fake::start(move |r| vec![ok(r.id, Reply::Models { models: unfit.clone() })]);
    let run = fake.run(&["model", "list"]);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 5, "{}", run.stdout);
    assert!(rows[1].starts_with("  big-one") && rows[1].contains("does not fit: runtime vllm"), "{}", rows[1]);
    assert!(rows[2].starts_with("  huge-one"), "{}", rows[2]);
    assert_eq!(rows[3], "No model can be used yet. Set one up with: omakai model setup");
    assert_eq!(rows[4], "Find more models with: omakai model browse");

    // Someone who added a recipe knows where they come from: the line is not repeated to them.
    let mut mine = recipes();
    mine[0].source = "community".into();
    let fake = Fake::start(move |r| vec![ok(r.id, Reply::Models { models: mine.clone() })]);
    assert!(!fake.run(&["model", "list"]).stdout.contains("omakai model browse"));

    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: vec![] })]);
    let run = fake.run(&["model", "list"]);
    assert_eq!(run.stdout.trim(), "No models found. Set one up with: omakai model setup, or find a recipe with: omakai model browse");
}

#[test]
fn model_use_of_a_recipe_that_needs_keystone_says_what_to_run() {
    // The daemon's own words for a recipe whose program is missing: shown as they are.
    let message = "qwen4-35b-a3b-8gib needs Keystone, which is not installed. Set it up with: omakai model setup. Then run `omakai model use qwen4-35b-a3b-8gib` again.";
    let fake = Fake::start(move |r| vec![Frame::Error { id: r.id, error: ErrorBody { code: "internal".into(), message: message.into() } }]);
    let run = fake.run(&["model", "use", "qwen4-35b-a3b-8gib"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.stderr.trim(), message);
}

#[test]
fn model_without_a_terminal_lists_instead_of_opening_the_picker() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Models { models: recipes() })]);
    let run = fake.run(&["model"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.starts_with("  MODEL") && run.stdout.contains("* fast"), "{}", run.stdout);
}

#[test]
fn model_use_shows_progress_then_the_new_model() {
    let fake = Fake::start(|r| {
        vec![
            ev(r.id, Event::Progress { stage: "stop".into(), message: "Stopping max".into() }),
            ev(r.id, Event::Progress { stage: "start".into(), message: "Starting fast".into() }),
            ok(
                r.id,
                Reply::Model { model: ActiveModel { recipe: "fast".into(), model: "fast".into(), context_tokens: 32768, location: "local".into() } },
            ),
        ]
    });
    let run = fake.run(&["model", "use", "fast"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("Stopping max"), "{}", run.stderr);
    assert!(run.stderr.contains("Starting fast"), "{}", run.stderr);
    assert_eq!(run.stdout.trim(), "Now using fast (32k context, local).");
    assert_eq!(fake.calls(), [Call::ModelUse { name: "fast".into(), download_ok: None, engine_ok: None }]);
}

#[test]
fn model_use_failure_explains_and_exits_1() {
    let fake = Fake::start(|r| {
        vec![Frame::Error {
            id: r.id,
            error: ErrorBody { code: "model_down".into(), message: "fast failed its tool-call check; went back to max.".into() },
        }]
    });
    let run = fake.run(&["model", "use", "fast"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("went back to max"), "{}", run.stderr);
}

#[test]
fn model_stop_sends_its_call() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Ok)]);
    assert_eq!(fake.run(&["model", "stop"]).code, 0);
    assert_eq!(fake.calls(), [Call::ModelStop]);
}

// ---- model browse, add, remove: recipe files, no daemon ----

/// A directory laid out like a recipe repository: a recipe per directory, grouped by engine.
fn recipe_source(fake: &Fake) -> String {
    let up = fake.dir.path().join("upstream");
    let write = |path: &str, deployment: &str| {
        let dir = up.join(path);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deployment.yaml"), deployment).unwrap();
        dir
    };
    let gemma = write(
        "llamacpp/gemma-8gib",
        "name: gemma4-8gib\nengine: llamacpp\nmodel:\n  source:\n    type: huggingface\n    repo: google/gemma\nresources: {gpu: 0.5GiB, ram: 1GiB}\nengine_config:\n  context_length: 32768\n",
    );
    std::fs::write(gemma.join("README.md"), "# Gemma 4 on llama.cpp, 8 GiB\n").unwrap();
    write("llamacpp/by-hand", "name: by-hand\nengine: llamacpp\nmodel: Some-GGUF\n");
    write("llamacpp/clef", "# A decision model\nname: clef\nengine: llamacpp\nmodel: Clef-GGUF\napi: decisions\n");
    write("vllm/gemma-fp8", "# Gemma 4 FP8 on vLLM\nname: gemma-fp8\nengine: vllm\nmodel: {hf: org/gemma@abc}\nengine_config:\n  context_length: 65536\n");
    write("vllm/qwen", "name: qwen\nengine: vllm\nmodel: {hf: org/qwen@abc}\n");
    let scripted = write("llamacpp/scripted", "name: scripted\nengine: llamacpp\nmodel: Scripted\n");
    std::fs::write(scripted.join("omakai.toml"), "description = \"Fetched by a script.\"\n[download]\ncommand = \"bash download.sh\"\ncheck_path = \"model.gguf\"\n").unwrap();
    std::fs::write(scripted.join("download.sh"), "touch \"$STUB_LOG.ran\"; touch model.gguf\n").unwrap();
    write("broken", "kind: deployment\n");
    up.to_string_lossy().to_string()
}

/// A Keystone that runs and has the `llamacpp` engine.
fn keystone_with_llamacpp(fake: &Fake) {
    fake.stub(
        "keystone",
        r#"case "$1 $2" in "list deployments") echo '[]';; "list engines") echo '{"engines":[{"profile":"llamacpp","host":"here","custom":false}]}';; esac"#,
    );
}

#[test]
fn model_browse_lists_what_a_source_offers_and_adds_nothing() {
    let fake = Fake::down();
    keystone_with_llamacpp(&fake);
    let up = recipe_source(&fake);

    let run = fake.run(&["model", "browse", &up]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            format!("Recipes in {up}. None is measured by Omakai.").as_str(),
            "  MODEL        ENGINE    CONTEXT  MEMORY                STATE         ABOUT",
            "  by-hand      llamacpp  -        not stated            can be added  This recipe does not say how to fetch its model (`Some-GGUF` in Keystone's model store, ~/models); see its README or deployment.yaml.",
            "  gemma4-8gib  llamacpp  32k      512 MB GPU, 1 GB RAM  can be added  Gemma 4 on llama.cpp, 8 GiB. Keystone downloads the model the first time it starts.",
            "  scripted     llamacpp  -        not stated            can be added  Fetched by a script.",
            "  gemma-fp8    vllm      64k      not stated            needs engine  needs the engine `vllm`, which is not registered with Keystone. Gemma 4 FP8 on vLLM. Keystone downloads the model the first time it starts.",
            "  qwen         vllm      -        not stated            needs engine  needs the engine `vllm`, which is not registered with Keystone. Keystone downloads the model the first time it starts.",
            format!("1 more does not fit this machine. See it with: omakai model browse {up} --all").as_str(),
            format!("1 directory could not be read as a recipe. See why with: omakai model browse {up} --all").as_str(),
            format!("Add one with: omakai model add {up} <NAME>").as_str(),
        ]
    );
    // Looking adds nothing, runs nothing and needs no daemon.
    assert!(!fake.dir.path().join("data").exists() && !fake.config().join("recipes").exists());
    assert!(!fake.dir.path().join("log.ran").exists());

    let run = fake.run(&["model", "browse", &up, "--all"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("  clef         llamacpp  -        not stated            does not fit  does not fit: answers `decisions` requests, not chat"), "{}", run.stdout);
    assert!(run.stdout.contains("Skipped broken: ") && run.stdout.contains("has no `name:`"), "{}", run.stdout);
    assert!(!run.stdout.contains("--all"), "{}", run.stdout);
    assert!(run.stdout.trim_end().ends_with(&format!("Add one with: omakai model add {up} <NAME>")));
}

#[test]
fn model_browse_filters_by_engine_and_text_and_prints_json() {
    let fake = Fake::down();
    keystone_with_llamacpp(&fake);
    let up = recipe_source(&fake);
    let names = |run: &Run| -> Vec<String> {
        run.stdout.lines().filter(|l| l.starts_with("  ") && !l.starts_with("  MODEL")).map(|l| l.split_whitespace().next().unwrap().to_string()).collect()
    };

    let run = fake.run(&["model", "browse", &up, "--engine", "vllm"]);
    assert_eq!(names(&run), ["gemma-fp8", "qwen"], "{}", run.stdout);
    let run = fake.run(&["model", "browse", &up, "--match", "gemma"]);
    assert_eq!(names(&run), ["gemma4-8gib", "gemma-fp8"], "{}", run.stdout);
    let run = fake.run(&["model", "browse", &up, "--engine", "llamacpp", "--match", "gemma"]);
    assert_eq!(names(&run), ["gemma4-8gib"], "{}", run.stdout);
    // The command to see the rest keeps the filters it was given.
    let run = fake.run(&["model", "browse", &up, "--engine", "llamacpp"]);
    assert!(run.stdout.contains(&format!("See it with: omakai model browse {up} --engine llamacpp --all")), "{}", run.stdout);
    let run = fake.run(&["model", "browse", &up, "--match", "no such thing"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.starts_with(&format!("No recipe in {up} matches. See them all with: omakai model browse {up}")), "{}", run.stdout);

    // One object per line, every recipe, like `model list --json`.
    let run = fake.run(&["model", "browse", &up, "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let rows: Vec<serde_json::Value> = run.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 6);
    let fp8 = rows.iter().find(|r| r["name"] == "gemma-fp8").unwrap();
    assert_eq!((&fp8["engine"], &fp8["path"], &fp8["weights"], &fp8["in_list"]), (&"vllm".into(), &"vllm/gemma-fp8".into(), &"keystone".into(), &false.into()));
    assert_eq!(fp8["needs_setup"], "needs the engine `vllm`, which is not registered with Keystone");
    assert_eq!(rows.iter().find(|r| r["name"] == "clef").unwrap()["unfit_reason"], "answers `decisions` requests, not chat");
    // A row is a RecipeInfo too.
    assert!(run.stdout.lines().all(|l| serde_json::from_str::<RecipeInfo>(l).is_ok()));
    let run = fake.run(&["model", "browse", &up, "--json", "--engine", "vllm"]);
    assert_eq!(run.stdout.lines().count(), 2);
}

#[test]
fn model_browse_says_what_is_missing_without_keystone_and_what_a_word_is() {
    let fake = Fake::down();
    let up = recipe_source(&fake);
    // No Keystone on the PATH or in ~/.local/bin.
    let run = fake.run(&["model", "browse", &up, "--match", "gemma4"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("gemma4-8gib  llamacpp  32k      512 MB GPU, 1 GB RAM  needs setup  Gemma 4 on llama.cpp, 8 GiB. Keystone downloads"), "{}", run.stdout);
    assert!(run.stdout.contains("These need Keystone. Set it up with: omakai model setup"), "{}", run.stdout);

    // `browse gemma` names no place: the way to search is said.
    let run = fake.run(&["model", "browse", "gemma"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("`gemma` is not a directory, a file or a git URL"), "{}", run.stderr);
    assert!(run.stderr.contains("omakai model browse --match gemma"), "{}", run.stderr);
    let help = fake.run(&["model", "browse", "--help"]).stdout;
    assert!(help.contains("https://github.com/shardiolabs/recipes") && help.contains("--match <TEXT>") && help.contains("--engine <ENGINE>"), "{help}");
}

#[test]
fn model_add_takes_names_and_says_what_comes_next() {
    let fake = Fake::down();
    keystone_with_llamacpp(&fake);
    let up = recipe_source(&fake);

    // Too many to add whole.
    let run = fake.run(&["model", "add", &up]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("holds 6 recipes") && run.stderr.contains(&format!("omakai model browse {up}")), "{}", run.stderr);
    assert!(run.stderr.contains(&format!("omakai model add {up} <NAME>...")) && run.stderr.contains(&format!("omakai model add {up} --all")), "{}", run.stderr);

    let run = fake.run(&["model", "add", &up, "gemma"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("There is no recipe named `gemma`") && run.stderr.contains("The closest are: gemma-fp8, gemma4-8gib."), "{}", run.stderr);
    assert!(!fake.config().join("recipes").exists());

    let run = fake.run(&["model", "add", &up, "gemma4-8gib", "gemma-fp8", "scripted"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        run.stdout.lines().collect::<Vec<_>>(),
        [
            "Added gemma4-8gib.",
            "  Keystone downloads its model the first time it starts, which can take a long while.",
            "  Use it with: omakai model use gemma4-8gib",
            "Added gemma-fp8.",
            "  Its engine `vllm` is not registered with Keystone. Register it first: keystone engine add <path-to-the-engine> --name vllm",
            "  The recipe's README says which engine and version.",
            "  Keystone downloads its model the first time it starts, which can take a long while.",
            "  Use it with: omakai model use gemma-fp8",
            "Added scripted.",
            "  Its model is fetched by `bash download.sh`, a command that did not ship with Omakai: `omakai model use scripted` shows it and asks before running it.",
            "  Use it with: omakai model use scripted",
        ]
    );
    let recipes = fake.config().join("recipes");
    let mut added: Vec<String> = std::fs::read_dir(&recipes).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
    added.sort();
    assert_eq!(added, ["gemma-fp8", "gemma4-8gib", "scripted"], "only what was named");
    assert!(!fake.dir.path().join("log.ran").exists() && !recipes.join("scripted/model.gguf").exists(), "adding runs nothing");

    let run = fake.run(&["model", "add", &up, "scripted"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("A recipe named scripted is already there") && run.stderr.contains("omakai model remove scripted"), "{}", run.stderr);

    // The listing now says which are there.
    let run = fake.run(&["model", "browse", &up, "--match", "scripted"]);
    assert!(run.stdout.contains("  scripted  llamacpp  -        not stated  in your list"), "{}", run.stdout);

    let run = fake.run(&["model", "add", &up, "--all"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Added by-hand.") && run.stdout.contains("Added clef.") && run.stdout.contains("Added qwen."), "{}", run.stdout);
    assert!(run.stdout.contains("  It does not fit this machine: it answers `decisions` requests, not chat.\n  Remove it with: omakai model remove clef"), "{}", run.stdout);
    assert_eq!(std::fs::read_dir(&recipes).unwrap().count(), 6);
    assert_eq!(fake.run(&["model", "add", &up, "--all", "qwen"]).code, 2, "names and --all do not go together");

    let help = fake.run(&["model", "add", "--help"]).stdout;
    assert!(help.contains("https://github.com/shardiolabs/recipes") && help.contains("[NAME]...") && help.contains("omakai model browse"), "{help}");
}

#[test]
fn model_remove_deletes_an_added_recipe_but_not_the_one_in_use() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]);
    let up = recipe_source(&fake);
    assert_eq!(fake.run(&["model", "add", &up, "scripted", "qwen"]).code, 0);
    let recipes = fake.config().join("recipes");

    let run = fake.run(&["model", "remove", "qwen"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout.trim(), format!("Removed qwen ({}). Model files it downloaded are left where they are.", recipes.join("qwen").display()));
    assert!(!recipes.join("qwen").exists() && recipes.join("scripted").is_dir());
    let run = fake.run(&["model", "remove", "qwen"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("There is no recipe named `qwen`"), "{}", run.stderr);

    // The daemon says which model is in use; that one stays.
    let in_use = Fake::start(|r| {
        let model = ActiveModel { recipe: "scripted".into(), model: "scripted".into(), context_tokens: 32768, location: "local".into() };
        vec![ok(r.id, Reply::Status { status: Status { model: Some(model), ..status(State::Idle) } })]
    });
    let up = recipe_source(&in_use);
    assert_eq!(in_use.run(&["model", "add", &up, "scripted"]).code, 0);
    let run = in_use.run(&["model", "remove", "scripted"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("scripted is the model in use") && run.stderr.contains("omakai model stop"), "{}", run.stderr);
    assert!(in_use.config().join("recipes/scripted").is_dir());

    // Without a daemon the recorded choice stands in for it.
    let down = Fake::down();
    let up = recipe_source(&down);
    assert_eq!(down.run(&["model", "add", &up, "scripted", "qwen"]).code, 0);
    std::fs::write(down.config().join("model.toml"), "provider = \"keystone\"\nrecipe = \"scripted\"\n").unwrap();
    assert_eq!(down.run(&["model", "remove", "scripted"]).code, 1);
    assert_eq!(down.run(&["model", "remove", "qwen"]).code, 0);
}

/// A recipe from elsewhere brings a download command nobody here has read. `model use`
/// shows it and asks, which takes a terminal; without one it refuses, and the daemon is
/// not even asked to switch.
#[test]
fn model_use_refuses_an_unread_download_command_without_a_terminal() {
    let fake = Fake::start(|r| {
        vec![ok(r.id, Reply::Model { model: ActiveModel { recipe: "scripted".into(), model: "scripted".into(), context_tokens: 32768, location: "local".into() } })]
    });
    let up = recipe_source(&fake);
    assert_eq!(fake.run(&["model", "add", &up, "scripted", "gemma4-8gib"]).code, 0);
    let dir = fake.config().join("recipes/scripted");

    for answer in [None, Some("y\n")] {
        let run = fake.run_with_stdin(&["model", "use", "scripted"], answer);
        assert_eq!(run.code, 1, "{}", run.stdout);
        assert!(run.stderr.contains("did not ship with Omakai") && run.stderr.contains("`bash download.sh`"), "{}", run.stderr);
        assert!(run.stderr.contains(&format!("run in {}", dir.display())) && run.stderr.contains("Run `omakai model use scripted` in a terminal"), "{}", run.stderr);
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert!(!fake.dir.path().join("log.ran").exists() && !dir.join("model.gguf").exists());

    // A recipe with no command of its own is switched to as ever, agreeing to nothing.
    assert_eq!(fake.run(&["model", "use", "gemma4-8gib"]).code, 0);
    // Once the model is there, there is nothing left to ask about.
    std::fs::write(dir.join("model.gguf"), "").unwrap();
    assert_eq!(fake.run(&["model", "use", "scripted"]).code, 0);
    assert_eq!(
        fake.calls(),
        [Call::ModelUse { name: "gemma4-8gib".into(), download_ok: None, engine_ok: None }, Call::ModelUse { name: "scripted".into(), download_ok: None, engine_ok: None }]
    );
}

/// A recipe from elsewhere with a `manifest.yaml` registers an engine, a program Keystone
/// runs. `model use` shows it and asks, which takes a terminal; without one it refuses
/// before the daemon is asked. Once Keystone has the deployment, nothing is registered.
#[test]
fn model_use_refuses_an_unread_custom_engine_without_a_terminal() {
    let fake = Fake::start(|r| {
        vec![ok(r.id, Reply::Model { model: ActiveModel { recipe: "custom".into(), model: "custom".into(), context_tokens: 32768, location: "local".into() } })]
    });
    let dir = fake.config().join("recipes/custom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("deployment.yaml"), "name: custom\nengine: my-engine\nmodel: {hf: org/model@abc}\n").unwrap();
    std::fs::write(dir.join("manifest.yaml"), "kind: custom_engine\nenvironment: /opt/elsewhere/bin\nargs: [--host, \"{host}\"]\n").unwrap();
    fake.stub("keystone", r#"case "$1 $2" in "list deployments") echo '[]';; esac"#);

    for answer in [None, Some("y\n")] {
        let run = fake.run_with_stdin(&["model", "use", "custom"], answer);
        assert_eq!(run.code, 1, "{}", run.stdout);
        assert!(run.stderr.contains("brings its own engine `my-engine`") && run.stderr.contains("/opt/elsewhere/bin/llama-server"), "{}", run.stderr);
        assert!(run.stderr.contains("Run `omakai model use custom` in a terminal"), "{}", run.stderr);
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());

    fake.stub("keystone", r#"case "$1 $2" in "list deployments") echo '[{"name":"custom","observed_state":"stopped","ready_instances":0}]';; esac"#);
    assert_eq!(fake.run(&["model", "use", "custom"]).code, 0);
    assert_eq!(fake.calls(), [Call::ModelUse { name: "custom".into(), download_ok: None, engine_ok: None }]);
}

// ---- model setup ----

/// The stand-in for Keystone: what it has is kept as files under `$HOME/state`.
const PROGRAM_STUB: &str = r#"echo "keystone $*" >> "$STUB_LOG"
case "$1 $2" in
"--version ") echo "keystone 0.5.0" ;;
"engine list") if [ -e "$HOME/state/engine" ]; then echo '[{"name":"llamacpp","engine":"llamacpp"}]'; else echo '[]'; fi ;;
"engine add") : > "$HOME/state/engine"; echo "Registered llamacpp" ;;
"list deployments") if [ -e "$HOME/state/server" ]; then echo '[]'; else echo '{"error":{"code":"management_unavailable"}}' >&2; exit 1; fi ;;
esac"#;

/// A machine for `omakai model setup`: a home of its own, one recipe that ships, an
/// NVIDIA GPU, and a `PATH` that holds nothing but stubs, so that a step the test forgot
/// cannot reach a real `curl`, `git` or `cmake`. The stubs use the shell's own commands
/// and a few programs by their full path, for the same reason.
fn setup_machine(fake: &Fake) {
    let root = fake.dir.path();
    for dir in ["home/state", "home/.local/bin", "data", "share/recipes/qwen-8gib"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let recipe = root.join("share/recipes/qwen-8gib");
    std::fs::write(recipe.join("deployment.yaml"), "schema_version: 1\nkind: deployment\nname: qwen-8gib\nengine: llamacpp\nmodel: Qwen\n").unwrap();
    // Little RAM asked for, so the recipe fits whatever machine runs the test.
    let index = "gpu_mib = 7168\nram_mib = 512\ndownload_mib = 20285\n\n[download]\ncommand = \"bash download.sh\"\ncheck_path = \"~/models/Qwen/part-2.gguf\"\n";
    std::fs::write(recipe.join("omakai.toml"), index).unwrap();

    fake.stub("nvidia-smi", "echo 8192");
    for tool in ["c++", "make", "nvcc", "hf"] {
        fake.stub(tool, "exit 0");
    }
    // The installer it "downloads" puts the Keystone stand-in where the real one goes.
    omakai_testkit::write_executable(&root.join("home/program.stub"), &format!("#!/bin/sh\n{PROGRAM_STUB}\n"));
    fake.stub(
        "curl",
        r#"echo "curl $*" >> "$STUB_LOG"
while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done
[ -e "$HOME/state/no-network" ] && { echo "curl: (6) Could not resolve host" >&2; exit 6; }
printf '%s\n' 'echo "installer $*" >> "$STUB_LOG"' '[ -e "$HOME/state/broken-installer" ] && { echo "glibc is too old"; exit 3; }' '/bin/cp "$HOME/program.stub" "$HOME/.local/bin/keystone"' ': > "$HOME/state/unit-keystone-standalone.service"' > "$out""#,
    );
    fake.stub(
        "systemctl",
        r#"echo "systemctl $*" >> "$STUB_LOG"
case "$2" in
cat) [ -e "$HOME/state/unit-$3" ] || exit 1 ;;
is-active) [ -e "$HOME/state/active-$4" ] || exit 3 ;;
enable) [ -e "$HOME/state/engine" ] && { program=${4%%-*}; : > "$HOME/state/server"; /bin/mkdir -p "$HOME/.local/state/$program/identity"; echo "api_key: stub" > "$HOME/.local/state/$program/identity/credentials"; } ;;
esac
exit 0"#,
    );
    fake.stub(
        "git",
        r#"echo "git $1" >> "$STUB_LOG"
for last; do :; done
case "$1" in
clone) /bin/mkdir -p "$last"; : > "$last/CMakeLists.txt"; echo "Cloning into llama.cpp" ;;
-C) echo 7b923e60af99239b876f33c192b736623ab573cf ;;
esac"#,
    );
    fake.stub(
        "cmake",
        r#"echo "cmake $1" >> "$STUB_LOG"
case "$1" in
-S) echo "-- Configuring done" ;;
--build) /bin/mkdir -p "$2/bin"; echo '#!/bin/sh' > "$2/bin/llama-server"; echo "[100%] Built target llama-server" ;;
esac"#,
    );
}

fn setup(fake: &Fake, args: &[&str]) -> Run {
    let root = fake.dir.path();
    let mut argv = vec!["model", "setup"];
    argv.extend(args);
    let mut cmd = fake.command(&argv);
    cmd.env("HOME", root.join("home")).env("PATH", root.join("bin")).env("OMAKAI_DATA_DIR", root.join("data")).env("OMAKAI_SHARE_DIR", root.join("share"));
    Run::from(cmd.stdin(Stdio::null()).output().unwrap())
}

/// A daemon with no model until one is asked for.
fn daemon_without_a_model() -> Fake {
    let mut running: Option<ActiveModel> = None;
    Fake::start(move |r| match &r.call {
        Call::ModelList => {
            let row = RecipeInfo { name: "qwen-8gib".into(), download_mib: Some(20285), source: "shipped".into(), provider: "keystone".into(), recommended: true, ..Default::default() };
            vec![ok(r.id, Reply::Models { models: vec![row] })]
        }
        Call::ModelUse { .. } => {
            let model = ActiveModel { recipe: "qwen-8gib".into(), model: "qwen-8gib".into(), context_tokens: 32768, location: "local".into() };
            running = Some(model.clone());
            vec![ev(r.id, Event::Progress { stage: "download".into(), message: "Downloading the model for qwen-8gib (20285 MiB).".into() }), ok(r.id, Reply::Model { model })]
        }
        _ => {
            let state = if running.is_some() { State::Idle } else { State::ModelDown };
            vec![ok(r.id, Reply::Status { status: Status { model: running.clone(), ..status(state) } })]
        }
    })
}

#[test]
fn model_setup_check_says_what_a_fresh_machine_lacks_and_changes_nothing() {
    let fake = Fake::down();
    setup_machine(&fake);
    let run = setup(&fake, &["--check"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert!(rows[0].starts_with("ok  hardware  NVIDIA GPU with 8192 MiB") && rows[0].ends_with("qwen-8gib fits"), "{}", rows[0]);
    assert_eq!(
        rows[1..],
        [
            "--  keystone  not installed. Install it with: omakai model setup",
            "--  engine    not looked at: Keystone comes first",
            "--  service   not looked at: Keystone comes first",
            "--  model     unknown: the Omakai daemon is not running. Start it with: omakai daemon start",
            "",
            "Set up what is missing with: omakai model setup",
        ]
    );

    // With nobody to ask and no --yes it does the same, and says why.
    let run = setup(&fake, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(run.stdout.starts_with("There is no terminal to ask in, so nothing is changed"), "{}", run.stdout);
    assert!(run.stdout.contains("omakai model setup --yes") && run.stdout.contains("--  keystone  not installed"), "{}", run.stdout);
    assert_eq!(fake.log(), "", "nothing was downloaded, built or started");
    assert!(!fake.config().join("config.toml").exists());

    // The two flags contradict each other.
    assert_eq!(setup(&fake, &["--check", "--yes"]).code, 2);
}

#[test]
fn model_setup_yes_sets_up_a_fresh_machine_and_a_second_run_finds_it_done() {
    let fake = daemon_without_a_model();
    setup_machine(&fake);
    let home = fake.dir.path().join("home");
    let run = setup(&fake, &["--yes"]);
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    // What the programs print is on the terminal while they run.
    for said in ["Cloning into llama.cpp", "[100%] Built target llama-server", "download: Downloading the model for qwen-8gib (20285 MiB).", "Download qwen-8gib now, then start it? yes (--yes)"] {
        assert!(run.stdout.contains(said), "{said}\n{}", run.stdout);
    }
    assert!(run.stdout.ends_with("Running model: qwen-8gib (32k context, local)\n"), "{}", run.stdout);

    // In order: the installer from a file, the build, the engine, then the service.
    let log = fake.log();
    let looks = ["keystone --version", "keystone engine list", "keystone list deployments", "systemctl --user cat", "systemctl --user is-active", "git -C"];
    let steps: Vec<&str> = log.lines().filter(|line| !looks.iter().any(|look| line.starts_with(look))).collect();
    assert!(steps[0].starts_with("curl -fsSL --proto =https --tlsv1.2 -o ") && steps[0].ends_with("/keystone-install.sh https://labs.shardio.ai/keystone/install.sh"), "{}", steps[0]);
    let server = fake.dir.path().join("data/llama.cpp/v1.2.0/build/bin/llama-server");
    assert_eq!(
        steps[1..],
        [
            "installer --systemd standalone",
            "git clone",
            "cmake -S",
            "cmake --build",
            &format!("keystone engine add {} --name llamacpp", server.display()),
            "systemctl --user enable --now keystone-standalone",
            "systemctl --user restart omakai.service",
        ]
    );
    assert!(!fake.dir.path().join("run/model-setup").exists(), "the downloaded installer is removed");
    assert!(fake.calls().contains(&Call::ModelUse { name: "keystone:qwen-8gib".into(), download_ok: None, engine_ok: None }));

    // The daemon is told where the key file is; the key is not in the file. It finds
    // Keystone in ~/.local/bin by itself.
    let config = std::fs::read_to_string(fake.config().join("config.toml")).unwrap();
    let expected = format!(
        "# Keystone, as `omakai model setup` found it.\n[keystone]\napi_key_file = \"{0}/.local/state/keystone/identity/credentials\"\n",
        home.display()
    );
    assert_eq!(config, expected);

    // Again: every step finds its part there, nothing runs, and the check passes.
    std::fs::remove_file(fake.dir.path().join("log")).unwrap();
    let again = setup(&fake, &["--yes"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert!(again.stdout.contains("A model is already running: qwen-8gib (32k context, local)."), "{}", again.stdout);
    assert!(!again.stdout.contains("Done now"), "{}", again.stdout);
    for line in fake.log().lines() {
        assert!(["keystone --version", "keystone engine list", "keystone list deployments"].iter().any(|look| line.starts_with(look)), "{line}");
    }
    assert_eq!(std::fs::read_to_string(fake.config().join("config.toml")).unwrap(), expected);
    let check = setup(&fake, &["--check"]);
    assert_eq!(check.code, 0, "{}", check.stdout);
    assert!(check.stdout.ends_with("Nothing is missing.\n") && !check.stdout.contains("--  "), "{}", check.stdout);
}

#[test]
fn model_setup_leaves_a_working_keystone_as_it_is() {
    let fake = daemon_without_a_model();
    setup_machine(&fake);
    let root = fake.dir.path();
    omakai_testkit::write_executable(&root.join("bin/keystone"), &format!("#!/bin/sh\n{PROGRAM_STUB}\n"));
    for mark in ["engine", "server", "unit-keystone-standalone.service", "active-keystone-standalone.service"] {
        std::fs::write(root.join("home/state").join(mark), "").unwrap();
    }
    let key = root.join("home/.local/state/keystone/identity/credentials");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, "api_key: stub\n").unwrap();
    std::fs::create_dir_all(fake.config()).unwrap();
    std::fs::write(fake.config().join("config.toml"), format!("[keystone]\napi_key_file = \"{}\"\n", key.display())).unwrap();

    let check = setup(&fake, &["--check"]);
    let rows: Vec<&str> = check.stdout.lines().collect();
    assert_eq!(
        rows[1..5],
        [
            format!("ok  keystone  0.5.0 at {}", root.join("bin/keystone").display()).as_str(),
            "ok  engine    llamacpp is registered with Keystone",
            "ok  service   Keystone's server answers",
            "ok  settings  config.toml has what the daemon needs to reach Keystone",
        ],
        "{}",
        check.stdout
    );
    let run = setup(&fake, &["--yes"]);
    assert_eq!(run.code, 0, "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("Already there: Keystone 0.5.0 at") && run.stdout.contains("Keystone's server, which answers"), "{}", run.stdout);
    let log = fake.log();
    assert!(!log.contains("curl") && !log.contains("systemctl --user enable") && !log.contains("disable"), "{log}");
}

#[test]
fn model_setup_stops_at_a_download_or_an_installer_that_fails() {
    let fake = daemon_without_a_model();
    setup_machine(&fake);
    let state = fake.dir.path().join("home/state");

    std::fs::write(state.join("no-network"), "").unwrap();
    let run = setup(&fake, &["--yes"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("Downloading Keystone's installer from https://labs.shardio.ai/keystone/install.sh failed: curl: (6) Could not resolve host."), "{}", run.stderr);
    assert!(!fake.log().contains("installer"), "{}", fake.log());
    std::fs::remove_file(state.join("no-network")).unwrap();

    std::fs::write(state.join("broken-installer"), "").unwrap();
    let run = setup(&fake, &["--yes"]);
    assert_eq!(run.code, 1);
    assert!(run.stdout.contains("glibc is too old") && run.stdout.contains("Nothing was changed."), "{}", run.stdout);
    assert!(run.stderr.contains("Keystone's installer failed (exit code 3).") && run.stderr.contains("run `omakai model setup` again"), "{}", run.stderr);
    assert!(!fake.log().contains("git clone") && !fake.log().contains("systemctl"), "{}", fake.log());
    assert!(fake.calls().iter().all(|call| !matches!(call, Call::ModelUse { .. })));
}

// ---- mcp ----

fn servers() -> Vec<McpServerInfo> {
    vec![McpServerInfo {
        name: "files".into(),
        target: "npx -y files-server".into(),
        transport: "stdio".into(),
        enabled: true,
        state: "error".into(),
        detail: Some("npx was not found".into()),
        tools: 0,
    }]
}

#[test]
fn mcp_add_sends_name_target_and_env() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);
    let run = fake.run(&["mcp", "add", "files", "npx -y files-server", "--env", "TOKEN=a=b", "--env", "ROOT=/tmp"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        fake.calls(),
        [Call::McpAdd(McpAddParams {
            name: "files".into(),
            target: "npx -y files-server".into(),
            env: vec![("TOKEN".into(), "a=b".into()), ("ROOT".into(), "/tmp".into())],
            ..Default::default()
        })]
    );
    assert!(run.stdout.contains("files"), "{}", run.stdout);
    assert!(run.stdout.contains("npx was not found"), "{}", run.stdout);
}

#[test]
fn mcp_add_joins_a_command_line_given_after_two_dashes() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);
    assert_eq!(fake.run(&["mcp", "add", "files", "--", "npx", "-y", "files-server"]).code, 0);
    let Call::McpAdd(params) = &fake.calls()[0] else { panic!() };
    assert_eq!(params.target, "npx -y files-server");
    assert_eq!(fake.run(&["mcp", "add", "files", "x", "--env", "novalue"]).code, 2);
}

#[test]
fn mcp_list_remove_enable_disable() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);
    let run = fake.run(&["mcp", "list", "--json"]);
    assert_eq!(lines::<McpServerInfo>(&run.stdout), servers());
    assert_eq!(fake.run(&["mcp"]).code, 0);
    assert_eq!(fake.run(&["mcp", "remove", "files"]).code, 0);
    assert_eq!(fake.run(&["mcp", "enable", "files"]).code, 0);
    assert_eq!(fake.run(&["mcp", "disable", "files"]).code, 0);
    assert_eq!(
        fake.calls(),
        [
            Call::McpList,
            Call::McpList,
            Call::McpRemove { name: "files".into() },
            Call::McpSetEnabled { name: "files".into(), enabled: true },
            Call::McpSetEnabled { name: "files".into(), enabled: false },
        ]
    );
}

#[test]
fn mcp_login_prints_the_url_and_opens_the_browser() {
    let fake = Fake::start(|r| {
        vec![ev(r.id, Event::AuthUrl { url: "https://auth.example/authorize?x=1".into() }), ok(r.id, Reply::McpServers { servers: servers() })]
    });
    fake.stub("xdg-open", "echo \"xdg-open $@\" >> \"$STUB_LOG\"");
    let run = fake.run(&["mcp", "login", "files"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("https://auth.example/authorize?x=1"), "{}", run.stdout);
    // The browser is started and not waited for, so give the stub a moment.
    for _ in 0..100 {
        if !fake.log().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(fake.log().trim(), "xdg-open https://auth.example/authorize?x=1");
    assert_eq!(fake.calls(), [Call::McpLogin { name: "files".into() }]);
}

#[test]
fn mcp_catalog_lists_every_preset_with_its_command_without_a_daemon() {
    let down = Fake::down();
    let run = down.run(&["mcp", "catalog"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    for id in ["filesystem", "fetch", "memory", "playwright", "context7", "linear", "notion", "github", "brave-search"] {
        assert!(run.stdout.contains(&format!("omakai mcp add --preset {id}")), "missing preset `{id}`:\n{}", run.stdout);
    }
    assert!(run.stdout.contains("--env BRAVE_API_KEY=<your key>"), "{}", run.stdout);
    // The file a key goes to is the one in use here, not a fixed path.
    let stored = format!("stored in {} (mode 0600)", down.config().join("mcp.toml").display());
    assert!(run.stdout.contains(&stored), "{}", run.stdout);
    assert!(run.stdout.contains("omakai mcp login <name>"), "{}", run.stdout);
    // What each one runs is shown before it is added, at one exact version.
    for preset in omakai_mcp::catalog() {
        let does = if preset.transport() == "http" { "connects to" } else { "runs" };
        assert!(run.stdout.contains(&format!("    {does}: {}", preset.target)), "{}:\n{}", preset.id, run.stdout);
    }
    assert!(run.stdout.contains("without a sandbox unless --sandbox is given"), "{}", run.stdout);

    let json = down.run(&["mcp", "catalog", "--json"]);
    assert_eq!(json.code, 0, "{}", json.stderr);
    let entries: Vec<serde_json::Value> = lines(&json.stdout);
    assert_eq!(entries.len(), 9);
    assert!(entries.iter().any(|e| e["id"] == "linear" && e["transport"] == "http" && e["auth"] == "sign-in"));
    assert!(entries.iter().any(|e| e["id"] == "github" && e["transport"] == "stdio" && e["auth"] == "key"));
}

fn preset_target(id: &str) -> &'static str {
    omakai_mcp::find_preset(id).map(|preset| preset.target).unwrap_or_else(|| panic!("no preset `{id}`"))
}

#[test]
fn mcp_add_preset_sends_the_preset_and_says_what_comes_next() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);

    let run = fake.run(&["mcp", "add", "--preset", "linear"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Sign in with: omakai mcp login linear"), "{}", run.stdout);

    let run = fake.run(&["mcp", "add", "--preset", "filesystem", "--name", "docs", "/srv/my docs"]);
    assert_eq!(run.code, 0, "{}", run.stderr);

    let run = fake.run(&["mcp", "add", "--preset", "brave-search", "--env", "BRAVE_API_KEY=example"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("mcp.toml (mode 0600)"), "{}", run.stdout);
    // Where the key went is said; the key is not.
    assert!(!run.stdout.contains("example"), "{}", run.stdout);

    assert_eq!(
        fake.calls(),
        [
            Call::McpAdd(McpAddParams {
                name: "linear".into(),
                target: "https://mcp.linear.app/mcp".into(),
                ..Default::default()
            }),
            Call::McpAdd(McpAddParams {
                name: "docs".into(),
                target: format!("{} '/srv/my docs'", preset_target("filesystem")),
                ..Default::default()
            }),
            Call::McpAdd(McpAddParams {
                name: "brave-search".into(),
                target: preset_target("brave-search").to_string(),
                env: vec![("BRAVE_API_KEY".into(), "example".into())],
                ..Default::default()
            }),
        ]
    );
}

#[test]
fn mcp_add_refuses_an_incomplete_request_with_the_command_to_run() {
    // Each is refused before the daemon is asked, so nothing half set up is ever stored.
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);
    for (args, next) in [
        (&["mcp", "add", "--preset", "does-not-exist"][..], "omakai mcp catalog"),
        (&["mcp", "add", "--preset", "github"], "Run: omakai mcp add --preset github --env GITHUB_PERSONAL_ACCESS_TOKEN=<your key>"),
        (&["mcp", "add", "--preset", "github", "--name", "gh"], "Run: omakai mcp add --preset github --name gh --env"),
        (&["mcp", "add", "--preset", "filesystem"], "Run: omakai mcp add --preset filesystem <directory>"),
        (&["mcp", "add", "--preset", "linear", "extra"], "Run: omakai mcp add --preset linear"),
        (&["mcp", "add"], "omakai mcp add <name> <command-or-url>"),
        (&["mcp", "add", "docs"], "omakai mcp add <name> <command-or-url>"),
    ] {
        let run = fake.run(args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(next), "{args:?}: {}", run.stderr);
    }
    assert_eq!(fake.calls(), []);
}

#[test]
fn mcp_add_shows_the_daemons_refusal_of_a_taken_name() {
    let taken = "an MCP server named `linear` already exists. Remove it with: omakai mcp remove linear, or pick another name (--name with a preset)";
    let fake = Fake::start(move |r| vec![Frame::Error { id: r.id, error: ErrorBody { code: "internal".into(), message: taken.into() } }]);
    let run = fake.run(&["mcp", "add", "--preset", "linear"]);
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("omakai mcp remove linear") && run.stderr.contains("--name with a preset"), "{}", run.stderr);
    // No "sign in" after a failure.
    assert!(!run.stdout.contains("omakai mcp login"), "{}", run.stdout);
}

#[test]
fn mcp_add_sends_headers_and_rejects_bad_headers_without_echoing_value() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::McpServers { servers: servers() })]);
    let run = fake.run(&[
        "mcp",
        "add",
        "docs",
        "https://example.com/mcp",
        "--header",
        "Authorization=Bearer ${secret:token}",
        "--header",
        "X-Literal=p${w0rd!}x",
    ]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(
        fake.calls(),
        [Call::McpAdd(McpAddParams {
            name: "docs".into(),
            target: "https://example.com/mcp".into(),
            headers: vec![
                ("Authorization".into(), "Bearer ${secret:token}".into()),
                ("X-Literal".into(), "p${w0rd!}x".into()),
            ],
            ..Default::default()
        })]
    );

    // Bad header format or control char exits 2 and never echoes the header value.
    assert_eq!(fake.run(&["mcp", "add", "docs", "https://example.com/mcp", "--header", "NoEquals"]).code, 2);
    let bad_name = fake.run(&["mcp", "add", "docs", "https://example.com/mcp", "--header", "X-Key: secret123=val"]);
    assert_eq!(bad_name.code, 2);
    assert!(bad_name.stderr.contains("--header") && !bad_name.stderr.contains("secret123"), "{}", bad_name.stderr);
    let bad_val = fake.run(&["mcp", "add", "docs", "https://example.com/mcp", "--header", "X-Key=secret123\nInjected: 1"]);
    assert_eq!(bad_val.code, 2);
    assert!(bad_val.stderr.contains("X-Key") && !bad_val.stderr.contains("secret123"), "{}", bad_val.stderr);
}

#[test]
fn mcp_secret_set_list_clear_send_rpc_calls() {
    let fake = Fake::start(|r| match &r.call {
        Call::McpSecretSet { .. } => vec![ok(r.id, Reply::Ok)],
        Call::McpSecretList { .. } => vec![ok(r.id, Reply::McpSecrets { keys: vec!["api_key".into(), "token".into()] })],
        Call::McpSecretClear { key, .. } => vec![ok(r.id, Reply::McpSecretCleared { removed: key == "token" })],
        Call::McpList => {
            let docs = McpServerInfo {
                name: "docs".into(),
                target: "https://example.invalid/mcp".into(),
                transport: "http".into(),
                enabled: true,
                state: "connected".into(),
                detail: None,
                tools: 1,
            };
            vec![ok(r.id, Reply::McpServers { servers: vec![docs] })]
        }
        _ => vec![ok(r.id, Reply::Ok)],
    });

    // A secret for a server that is not there is kept (it may be added next), and said.
    let early = fake.run_with_stdin(&["mcp", "secret", "set", "dcos", "token"], Some("my-secret-val\n"));
    assert_eq!(early.code, 0, "{}", early.stderr);
    assert!(early.stdout.contains("Saved secret `token` for `dcos`"), "{}", early.stdout);
    assert!(early.stdout.contains("There is no MCP server named `dcos` yet") && early.stdout.contains("omakai mcp secret clear dcos token"), "{}", early.stdout);

    let set = fake.run_with_stdin(&["mcp", "secret", "set", "docs", "token"], Some("my-secret-val\n"));
    assert_eq!(set.code, 0, "{}", set.stderr);
    assert!(set.stdout.contains("Saved secret `token` for `docs`") && !set.stdout.contains("my-secret-val"), "{}", set.stdout);
    assert!(!set.stdout.contains("There is no MCP server"), "{}", set.stdout);

    let list = fake.run(&["mcp", "secret", "list", "docs"]);
    assert_eq!(list.code, 0, "{}", list.stderr);
    assert_eq!(list.stdout.lines().collect::<Vec<_>>(), ["api_key", "token"]);

    let clear_hit = fake.run(&["mcp", "secret", "clear", "docs", "token"]);
    assert_eq!(clear_hit.code, 0, "{}", clear_hit.stderr);
    assert!(clear_hit.stdout.contains("Removed secret `token` for `docs`"), "{}", clear_hit.stdout);

    let clear_miss = fake.run(&["mcp", "secret", "clear", "docs", "missing"]);
    assert_eq!(clear_miss.code, 0, "{}", clear_miss.stderr);
    assert!(clear_miss.stdout.contains("No secret `missing` stored for `docs`"), "{}", clear_miss.stdout);

    assert_eq!(
        fake.calls()[2..],
        [
            Call::McpSecretSet { server: "docs".into(), key: "token".into(), value: "my-secret-val".into() },
            Call::McpList,
            Call::McpSecretList { server: "docs".into() },
            Call::McpSecretClear { server: "docs".into(), key: "token".into() },
            Call::McpSecretClear { server: "docs".into(), key: "missing".into() },
        ]
    );

    // Empty stdin on `secret set` fails cleanly with exit 2 and actionable message.
    let empty = fake.run(&["mcp", "secret", "set", "docs", "token"]);
    assert_eq!(empty.code, 2);
    assert!(empty.stderr.contains("cannot be empty") && empty.stderr.contains("omakai mcp secret set docs token"), "{}", empty.stderr);

    // Invalid server or key name exits 2 before even needing a daemon.
    let down = Fake::down();
    assert_eq!(down.run(&["mcp", "secret", "set", "bad__name", "token"]).code, 2);
    assert_eq!(down.run(&["mcp", "secret", "set", "docs", "-bad"]).code, 2);
}

// ---- skills and sessions ----

#[test]
fn skill_and_session_lists_have_json() {
    let skills = vec![
        SkillInfo {
            name: "my-deploy".into(),
            description: "Deploy app".into(),
            path: "/u/SKILL.md".into(),
            enabled: false,
            source: "user".into(),
        },
        SkillInfo {
            name: "omarchy-themes".into(),
            description: "Change the theme".into(),
            path: "/x/SKILL.md".into(),
            enabled: true,
            source: "bundled".into(),
        },
    ];
    let sessions = vec![SessionInfo { id: "s1".into(), title: "Dark theme".into(), updated_at: 1, turns: 3, origin: "desktop".into(), space: None }];
    let (sk, se) = (skills.clone(), sessions.clone());
    let fake = Fake::start(move |r| match r.call {
        // As the daemon sends it: the disabled skills in their own field.
        Call::SkillsList => {
            let (skills, disabled) = sk.iter().cloned().partition(|s| s.enabled);
            vec![ok(r.id, Reply::Skills { skills, disabled })]
        }
        _ => vec![ok(r.id, Reply::Sessions { sessions: se.clone() })],
    });
    assert_eq!(lines::<SkillInfo>(&fake.run(&["skill", "list", "--json"]).stdout), skills);
    assert_eq!(lines::<SessionInfo>(&fake.run(&["sessions", "--json"]).stdout), sessions);
    let human = fake.run(&["skill"]);
    assert!(human.stdout.contains("omarchy-themes") && human.stdout.contains("enabled") && human.stdout.contains("bundled") && human.stdout.contains("Change the theme"), "{}", human.stdout);
    assert!(human.stdout.contains("my-deploy") && human.stdout.contains("disabled") && human.stdout.contains("user"), "{}", human.stdout);
    let human = fake.run(&["sessions"]);
    assert!(human.stdout.contains("s1") && human.stdout.contains("Dark theme"), "{}", human.stdout);
}

/// A daemon with one session of each origin, the desktop's the oldest. Like the real
/// one, it lists only desktop sessions unless asked for all.
fn daemon_with_every_origin() -> Fake {
    let session = |id: &str, title: &str, at: i64, origin: &str| SessionInfo { id: id.into(), title: title.into(), updated_at: at, turns: 1, origin: origin.into(), space: None };
    let sessions = [
        session("t3", "Tidy downloads", 3, "trigger"),
        session("c2", "Lights off", 2, "channel:telegram"),
        session("d1", "Dark theme", 1, "desktop"),
    ];
    Fake::start(move |r| match r.call {
        Call::SessionsList { limit, all } => {
            let listed = sessions.iter().filter(|s| all || s.origin == ORIGIN_DESKTOP).take(limit as usize).cloned().collect();
            vec![ok(r.id, Reply::Sessions { sessions: listed })]
        }
        _ => turn(r.id),
    })
}

#[test]
fn site_lists_what_was_allowed_and_remove_takes_one_back() {
    use omakai_proto::SiteInfo;
    let fake = Fake::start(|r| match r.call {
        Call::SitesList => vec![ok(
            r.id,
            Reply::Sites {
                sites: vec![SiteInfo { site: "shop.example".into(), allowed_at: 0 }, SiteInfo { site: "http://old.example:8080".into(), allowed_at: 0 }],
            },
        )],
        Call::SiteRemove { ref site } if site == "shop.example" => vec![ok(r.id, Reply::Sites { sites: vec![] })],
        Call::SiteRemove { .. } => vec![Frame::Error {
            id: r.id,
            error: ErrorBody { code: "not_found".into(), message: "`nope.example` is not an allowed site. See the allowed ones with: omakai site list".into() },
        }],
        _ => turn(r.id),
    });
    let list = fake.run(&["site", "list"]);
    let rows: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(rows.len(), 2, "{}", list.stdout);
    assert!(rows[0].starts_with("shop.example ") && rows[0].contains("allowed "), "{}", rows[0]);
    assert!(rows[1].starts_with("http://old.example:8080 "), "{}", rows[1]);
    assert_eq!(fake.run(&["site"]).stdout, list.stdout, "without a word it lists");
    let json = fake.run(&["site", "list", "--json"]);
    assert_eq!(json.stdout.lines().next(), Some(r#"{"site":"shop.example","allowed_at":0}"#));

    let removed = fake.run(&["site", "remove", "shop.example"]);
    assert_eq!(removed.stdout.trim(), "Removed shop.example. Omakai asks again before each step there.");
    let missing = fake.run(&["site", "remove", "nope.example"]);
    assert_eq!(missing.code, 1);
    assert_eq!(missing.stderr.trim(), "`nope.example` is not an allowed site. See the allowed ones with: omakai site list");

    let none = Fake::start(|r| match r.call {
        Call::SitesList => vec![ok(r.id, Reply::Sites { sites: vec![] })],
        _ => turn(r.id),
    });
    assert_eq!(none.run(&["site", "list"]).stdout.trim(), "No site is allowed. Answering \"always\" to a question about a web site adds it here.");
}

#[test]
fn sessions_lists_the_desktops_and_all_adds_the_others_with_their_origin() {
    let fake = daemon_with_every_origin();
    let own = fake.run(&["sessions"]);
    assert_eq!(own.stdout.lines().count(), 1, "{}", own.stdout);
    assert!(own.stdout.contains("d1") && own.stdout.contains("Dark theme") && !own.stdout.contains("desktop"), "{}", own.stdout);

    let all = fake.run(&["sessions", "--all"]);
    let rows: Vec<&str> = all.stdout.lines().collect();
    assert_eq!(rows.len(), 3, "{}", all.stdout);
    assert!(rows[0].starts_with("t3") && rows[0].contains("  trigger  ") && rows[0].ends_with("Tidy downloads"), "{}", rows[0]);
    assert!(rows[1].starts_with("c2") && rows[1].contains("  channel:telegram  ") && rows[1].ends_with("Lights off"), "{}", rows[1]);
    assert!(rows[2].starts_with("d1") && rows[2].contains("  desktop  ") && rows[2].ends_with("Dark theme"), "{}", rows[2]);

    let origins = |args: &[&str]| lines::<serde_json::Value>(&fake.run(args).stdout).iter().map(|s| s["origin"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(origins(&["sessions", "--json"]), ["desktop"]);
    assert_eq!(origins(&["sessions", "--all", "--json"]), ["trigger", "channel:telegram", "desktop"]);
    assert_eq!(fake.calls()[..2], [Call::SessionsList { limit: 20, all: false }, Call::SessionsList { limit: 20, all: true }]);
}

#[test]
fn continue_skips_newer_channel_and_trigger_sessions_and_an_id_opens_any() {
    let fake = daemon_with_every_origin();
    let session_of = |args: &[&str]| {
        let run = fake.run(args);
        assert_eq!(run.code, 0, "{}", run.stderr);
        let calls = fake.calls();
        let Some(Call::Prompt(p)) = calls.iter().rev().find(|c| matches!(c, Call::Prompt(_))) else { panic!("{calls:?}") };
        p.session.clone()
    };
    assert_eq!(session_of(&["-c", "and now?"]).as_deref(), Some("d1"), "the newest desktop session, not the trigger's");
    assert_eq!(session_of(&["ask", "--continue", "and now?"]).as_deref(), Some("d1"));
    // By its id, a session of any origin is continued.
    assert_eq!(session_of(&["--resume", "c2", "what did I ask?"]).as_deref(), Some("c2"));
    assert_eq!(session_of(&["ask", "--session", "t3", "what did you do?"]).as_deref(), Some("t3"));
}

#[test]
fn skill_show_enable_disable_remove_and_install_send_their_calls() {
    let detail = SkillDetail {
        info: SkillInfo {
            name: "demo".into(),
            description: "Demo skill".into(),
            path: "/cfg/skills/demo/SKILL.md".into(),
            enabled: true,
            source: "user".into(),
        },
        files: vec!["scripts/run.sh".into()],
        body: "# Demo\n\nRun it.\n".into(),
    };
    let d = detail.clone();
    let fake = Fake::start(move |r| match &r.call {
        Call::SkillShow { .. } | Call::SkillInstall(_) => vec![ok(r.id, Reply::Skill { skill: d.clone() })],
        Call::SkillSetEnabled { .. } | Call::SkillRemove { .. } => vec![ok(r.id, Reply::Skills { skills: vec![], disabled: vec![] })],
        _ => vec![ok(r.id, Reply::Ok)],
    });

    let show = fake.run(&["skill", "show", "demo"]);
    assert_eq!(show.code, 0, "{}", show.stderr);
    assert!(show.stdout.contains("demo (enabled, user)"), "{}", show.stdout);
    assert!(show.stdout.contains("scripts/run.sh"), "{}", show.stdout);
    assert!(show.stdout.contains("# Demo"), "{}", show.stdout);

    let show_json = fake.run(&["skill", "show", "demo", "--json"]);
    assert_eq!(show_json.code, 0, "{}", show_json.stderr);
    assert_eq!(lines::<SkillDetail>(&show_json.stdout), [detail]);

    let disable = fake.run(&["skill", "disable", "demo"]);
    assert_eq!(disable.code, 0, "{}", disable.stderr);
    assert!(disable.stdout.contains("demo is disabled"), "{}", disable.stdout);

    let enable = fake.run(&["skill", "enable", "demo"]);
    assert_eq!(enable.code, 0, "{}", enable.stderr);
    assert!(enable.stdout.contains("demo is enabled"), "{}", enable.stdout);

    let remove = fake.run(&["skill", "remove", "demo"]);
    assert_eq!(remove.code, 0, "{}", remove.stderr);
    assert_eq!(remove.stdout.trim(), "Removed demo.");

    let install_url = fake.run(&["skill", "install", "https://example.invalid/SKILL.md", "--name", "demo", "--force"]);
    assert_eq!(install_url.code, 0, "{}", install_url.stderr);
    assert!(install_url.stdout.contains("Installed demo"), "{}", install_url.stdout);

    let install_rel = fake.run(&["skill", "install", "local/SKILL.md"]);
    assert_eq!(install_rel.code, 0, "{}", install_rel.stderr);

    let calls = fake.calls();
    assert_eq!(calls[0], Call::SkillShow { name: "demo".into() });
    assert_eq!(calls[1], Call::SkillShow { name: "demo".into() });
    assert_eq!(calls[2], Call::SkillSetEnabled { name: "demo".into(), enabled: false });
    assert_eq!(calls[3], Call::SkillSetEnabled { name: "demo".into(), enabled: true });
    assert_eq!(calls[4], Call::SkillRemove { name: "demo".into() });
    assert_eq!(
        calls[5],
        Call::SkillInstall(SkillInstallParams {
            source: "https://example.invalid/SKILL.md".into(),
            name: Some("demo".into()),
            force: true,
        })
    );
    let Call::SkillInstall(rel_params) = &calls[6] else { panic!("{:?}", calls[6]) };
    assert!(Path::new(&rel_params.source).is_absolute(), "relative path must be resolved: {}", rel_params.source);
    assert!(rel_params.source.ends_with("local/SKILL.md"), "{}", rel_params.source);
    assert_eq!(rel_params.name, None);
    assert!(!rel_params.force);
}

#[test]
fn skill_new_writes_a_template_and_reloads() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Ok)]);
    let run = fake.run(&["skill", "new", "my-notes"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let path = fake.config().join("skills/my-notes/SKILL.md");
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(body.starts_with("---\nname: my-notes\ndescription: "), "{body}");
    assert!(run.stdout.contains(path.to_str().unwrap()), "{}", run.stdout);
    assert_eq!(fake.calls(), [Call::Reload]);

    // Never overwrite.
    std::fs::write(&path, "mine").unwrap();
    let run = fake.run(&["skill", "new", "my-notes"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("already exists"), "{}", run.stderr);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
}

#[test]
fn skill_new_rejects_bad_names_and_works_without_the_daemon() {
    let fake = Fake::down();
    assert_eq!(fake.run(&["skill", "new", "../evil"]).code, 2);
    assert_eq!(fake.run(&["skill", "new", "Has Space"]).code, 2);
    assert!(!Path::new(&fake.config().join("skills")).exists());
    let run = fake.run(&["skill", "new", "offline"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(fake.config().join("skills/offline/SKILL.md").exists());
}

// ---- approve ----

#[test]
fn approve_sends_the_decision() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Ok)]);
    assert_eq!(fake.run(&["approve", "a1"]).code, 0);
    assert_eq!(fake.run(&["approve", "a1", "--deny"]).code, 0);
    assert_eq!(fake.run(&["approve", "a1", "--session"]).code, 0);
    assert_eq!(fake.run(&["approve", "a1", "--always"]).code, 0);
    let decisions: Vec<Decision> = fake
        .calls()
        .into_iter()
        .map(|c| match c {
            Call::Approve { approval_id, decision } if approval_id == "a1" => decision,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(decisions, [Decision::Allow, Decision::Deny, Decision::AllowSession, Decision::AllowSession]);
}

// ---- one-shot ----

fn turn(id: u64) -> Vec<Frame> {
    vec![
        ev(id, Event::Session { session: "s1".into() }),
        ev(id, Event::ReasoningDelta { text: "hmm".into() }),
        ev(id, Event::ToolStarted { call_id: "c1".into(), tool: "omarchy".into(), summary: "omarchy theme current".into(), agent: None }),
        ev(id, Event::ToolFinished { call_id: "c1".into(), ok: true, preview: "nord".into(), agent: None }),
        ev(id, Event::Metrics { metrics: TurnMetrics { prompt_tokens: 3200, cached_tokens: 3100, ..Default::default() } }),
        ev(id, Event::TextDelta { text: "The theme ".into() }),
        ev(id, Event::TextDelta { text: "is nord.".into() }),
        ok(id, Reply::Turn { session: "s1".into(), text: "The theme is nord.".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 }),
    ]
}

#[test]
fn one_shot_streams_text_to_stdout_and_tools_to_stderr() {
    let fake = Fake::start(|r| turn(r.id));
    let run = fake.run(&["what", "theme?"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, "The theme is nord.\n");
    assert!(run.stderr.contains("omarchy theme current"), "{}", run.stderr);
    assert!(!run.stderr.contains("hmm"));
    // The question, then word that the next one will be a new session.
    let [Call::Prompt(p), Call::Prime { session: None }] = &fake.calls()[..] else { panic!("{:?}", fake.calls()) };
    assert_eq!(p.text, "what theme?");
    assert_eq!(p.session, None);
    // cwd is the client's directory (compare canonical paths: macOS tempdirs are symlinked).
    let cwd = std::fs::canonicalize(p.cwd.as_deref().unwrap()).unwrap();
    assert_eq!(cwd, std::fs::canonicalize(fake.dir.path()).unwrap());
}

#[test]
fn one_shot_whose_reader_left_ends_quietly() {
    // `omakai "..." | head -1`: the answer goes to a pipe nobody reads any more.
    let fake = Fake::start(|r| turn(r.id));
    let mut child = Command::new(env!("CARGO_BIN_EXE_omakai"))
        .args(["what", "theme?"])
        .env("OMAKAI_RUNTIME_DIR", fake.dir.path().join("run"))
        .env("OMAKAI_CONFIG_DIR", fake.config())
        .current_dir(fake.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn a_prompt_may_contain_command_names() {
    let fake = Fake::start(|r| turn(r.id));
    assert_eq!(fake.run(&["what", "is", "the", "status", "of", "my", "model"]).code, 0);
    let [Call::Prompt(p), _] = &fake.calls()[..] else { panic!("{:?}", fake.calls()) };
    assert_eq!(p.text, "what is the status of my model");
}

#[test]
fn one_shot_continue_uses_the_last_session() {
    let fake = Fake::start(|r| match r.call {
        Call::SessionsList { limit: 1, all: false } => {
            vec![ok(r.id, Reply::Sessions { sessions: vec![SessionInfo { id: "s9".into(), title: "t".into(), updated_at: 1, turns: 1, origin: "desktop".into(), space: None }] })]
        }
        _ => turn(r.id),
    });
    let run = fake.run(&["-c", "and now?"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let Call::Prompt(p) = &fake.calls()[1] else { panic!() };
    assert_eq!(p.session.as_deref(), Some("s9"));
}

#[test]
fn one_shot_turn_error_is_exit_1() {
    let fake = Fake::start(|r| {
        vec![
            ev(r.id, Event::TextDelta { text: "partial".into() }),
            Frame::Error { id: r.id, error: ErrorBody { code: "model_down".into(), message: "No model is running. Choose one with: omakai model".into() } },
        ]
    });
    let run = fake.run(&["hi"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("No model is running. Choose one with: omakai model"), "{}", run.stderr);
}

#[test]
fn one_shot_step_limit_is_exit_1_and_says_how_to_continue() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::StepLimit, refused_calls: 0, failed_calls: 0 })]);
    let run = fake.run(&["hi"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("omakai -c"), "{}", run.stderr);
}

#[test]
fn one_shot_failed_tool_shows_its_first_line() {
    let fake = Fake::start(|r| {
        vec![
            ev(r.id, Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "ls /nope".into(), agent: None }),
            ev(r.id, Event::ToolFinished { call_id: "c1".into(), ok: false, preview: "ls: /nope: No such file\nexit 1".into(), agent: None }),
            ok(r.id, Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 }),
        ]
    });
    let run = fake.run(&["hi"]);
    assert_eq!(run.code, 0);
    assert!(run.stderr.contains("ls: /nope: No such file"), "{}", run.stderr);
    assert!(!run.stderr.contains("exit 1"), "{}", run.stderr);
}

/// A daemon that asks for approval during the prompt and finishes once it is answered.
fn approval_daemon() -> Fake {
    // (connection, request id) of the prompt; the approval may come from another client.
    let mut prompt = (0, 0);
    Fake::start_routed(move |conn, r| match &r.call {
        Call::Prompt(_) => {
            prompt = (conn, r.id);
            vec![
                (conn, ev(r.id, Event::Session { session: "s1".into() })),
                (conn, ev(r.id, Event::ApprovalRequested { approval: approval() })),
            ]
        }
        Call::Approve { approval_id, decision } => vec![
            (conn, ok(r.id, Reply::Ok)),
            (prompt.0, ev(prompt.1, Event::ApprovalResolved { approval_id: approval_id.clone(), decision: *decision })),
            (prompt.0, ev(prompt.1, Event::TextDelta { text: "Done.".into() })),
            (prompt.0, ok(prompt.1, Reply::Turn { session: "s1".into(), text: "Done.".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 })),
        ],
        _ => vec![(conn, ok(r.id, Reply::Ok))],
    })
}

#[test]
fn one_shot_without_a_terminal_denies_approvals_and_says_so() {
    let fake = approval_daemon();
    let run = fake.run(&["set the theme"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, "Done.\n");
    assert!(run.stderr.contains("Denied"), "{}", run.stderr);
    assert!(run.stderr.contains("omarchy theme set nord"), "{}", run.stderr);
    assert_eq!(fake.calls()[1], Call::Approve { approval_id: "a1".into(), decision: Decision::Deny });
}

// ---- ask --json ----

#[test]
fn ask_json_emits_every_event_then_the_reply() {
    let fake = Fake::start(|r| turn(r.id));
    let run = fake.run(&["ask", "--json", "what theme?"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let expected: String = turn(0)
        .iter()
        .map(|f| match f {
            Frame::Event { event, .. } => encode(event),
            Frame::Result { result, .. } => encode(result),
            Frame::Error { .. } => unreachable!(),
        })
        .collect();
    assert_eq!(run.stdout, expected);
    assert_eq!(run.stderr, "");
}

#[test]
fn ask_json_leaves_approvals_to_the_widget() {
    // Nobody answers, so the daemon in this test resolves it when a second client approves.
    let fake = approval_daemon();
    let dir = fake.dir.path().to_path_buf();
    let requests = fake.requests.clone();
    let approver = std::thread::spawn(move || {
        // Wait until the daemon has the prompt (a fixed sleep loses the race on a busy machine),
        // then answer the way the widget would.
        while !requests.lock().unwrap().iter().any(|r| matches!(r.call, Call::Prompt(_))) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Command::new(env!("CARGO_BIN_EXE_omakai"))
            .args(["approve", "a1"])
            .env("HOME", &dir)
            .env("OMAKAI_STATE_DIR", dir.join("state"))
            .env("OMAKAI_RUNTIME_DIR", dir.join("run"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    });
    let run = fake.run(&["ask", "--json", "--session", "s1", "set the theme"]);
    assert_eq!(approver.join().unwrap().status.code(), Some(0));
    assert_eq!(run.code, 0, "{}", run.stderr);
    let events: Vec<serde_json::Value> = lines(&run.stdout);
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["session", "approval_requested", "approval_resolved", "text_delta", "turn"]);
    assert_eq!(events[1]["approval"]["id"], "a1");
    assert_eq!(events[2]["decision"], "allow");
    let Call::Prompt(p) = &fake.calls()[0] else { panic!() };
    assert_eq!(p.session.as_deref(), Some("s1"));
}

#[test]
fn ask_json_reports_errors_as_a_json_line() {
    let run = Fake::down().run(&["ask", "--json", "hi"]);
    assert_eq!(run.code, 1);
    let events: Vec<serde_json::Value> = lines(&run.stdout);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "error");
    assert_eq!(events[0]["code"], "daemon_down");
    assert_eq!(events[0]["message"], NOT_RUNNING);

    let fake = Fake::start(|r| vec![Frame::Error { id: r.id, error: ErrorBody { code: "model_down".into(), message: "No model.".into() } }]);
    let run = fake.run(&["ask", "--json", "hi"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.stdout.trim(), r#"{"type":"error","code":"model_down","message":"No model."}"#);
}

// ---- daemon and doctor ----

#[test]
fn daemon_wraps_systemctl_user() {
    let fake = Fake::down();
    fake.stub("systemctl", "echo \"systemctl $@\" >> \"$STUB_LOG\"\n[ \"$2\" = stop ] && exit 5\nexit 0");
    assert_eq!(fake.run(&["daemon", "start"]).code, 0);
    assert_eq!(fake.run(&["daemon"]).code, 0);
    assert_eq!(fake.run(&["daemon", "restart"]).code, 0);
    assert_eq!(fake.run(&["daemon", "stop"]).code, 1);
    assert_eq!(
        fake.log().lines().collect::<Vec<_>>(),
        [
            "systemctl --user start omakai.service",
            "systemctl --user status omakai.service",
            "systemctl --user restart omakai.service",
            "systemctl --user stop omakai.service",
        ]
    );
}

#[test]
fn daemon_without_systemctl_says_what_to_do() {
    let run = Fake::down().run(&["daemon", "start"]);
    // /usr/bin may hold a real systemctl on Linux; only check the message when it is absent.
    if !Path::new("/usr/bin/systemctl").exists() && !Path::new("/bin/systemctl").exists() {
        assert_eq!(run.code, 1);
        assert!(run.stderr.contains("systemctl"), "{}", run.stderr);
    }
}

#[test]
fn doctor_reports_each_check() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]);
    fake.stub("keystone", "exit 0");
    let run = fake.run(&["doctor"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let rows: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(rows.len(), 4, "{}", run.stdout);
    assert!(rows[0].starts_with("ok") && rows[0].contains("daemon"), "{}", rows[0]);
    assert!(rows[1].starts_with("ok") && rows[1].contains("fast"), "{}", rows[1]);
    assert!(rows[2].starts_with("ok") && rows[2].contains("keystone"), "{}", rows[2]);
    // "--" where Omarchy is not installed, "ok" on an Omarchy machine.
    assert!((rows[3].starts_with("--") || rows[3].starts_with("ok")) && rows[3].contains("omarchy"), "{}", rows[3]);
}

#[test]
fn doctor_says_what_to_run_when_keystone_is_not_installed() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]);
    let run = fake.run(&["doctor"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let row = run.stdout.lines().find(|l| l.contains("keystone")).unwrap_or_default();
    assert_eq!(
        row,
        "--  keystone  Keystone was not found. Omakai's own models need it: run omakai model setup. An endpoint or one of Omarchy's models works without it"
    );
}

#[test]
fn doctor_says_when_keystone_is_installed_and_its_server_is_not_running() {
    // With the daemon up and with it down: the doctor asks Keystone itself.
    for fake in [Fake::start(|r| vec![ok(r.id, Reply::Status { status: status(State::Idle) })]), Fake::down()] {
        fake.stub("keystone", "echo \"$@\" >> \"$STUB_LOG\"\necho '{\"error\":{\"code\":\"management_unavailable\"}}' >&2\nexit 3");
        let run = fake.run(&["doctor"]);
        let row = run.stdout.lines().find(|l| l.contains("keystone")).unwrap_or_default();
        assert!(row.starts_with("--  keystone  ") && row.contains("bin/keystone is installed, but its server is not running"), "{}", run.stdout);
        assert!(row.contains("Start it with: omakai model setup") && row.contains("systemctl --user enable --now keystone-standalone"), "{row}");
        assert_eq!(fake.log().trim(), "list deployments --json", "it only looked");
    }

    // A Keystone that fails some other way, or hangs, is not said to be down.
    let fake = Fake::down();
    fake.stub("keystone", "echo 'error: something else' >&2\nexit 1");
    assert!(fake.run(&["doctor"]).stdout.lines().any(|l| l.starts_with("ok  keystone")));
    fake.stub("keystone", "exec sleep 30");
    let started = std::time::Instant::now();
    assert!(fake.run(&["doctor"]).stdout.lines().any(|l| l.starts_with("ok  keystone")));
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "the doctor waited {:?} for Keystone", started.elapsed());
}

#[test]
fn doctor_says_when_no_model_can_be_used_yet() {
    let answer = |models: Vec<RecipeInfo>| {
        Fake::start(move |r| match r.call {
            Call::ModelList => vec![ok(r.id, Reply::Models { models: models.clone() })],
            _ => vec![ok(r.id, Reply::Status { status: Status { model: None, ..status(State::ModelDown) } })],
        })
    };
    // Only models that wait for Keystone or do not fit: nothing to choose yet.
    let fake = answer(new_machine().into_iter().filter(|r| r.name != "inkling-mini").collect());
    let run = fake.run(&["doctor"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout.lines().nth(1), Some("--  model     none can be used yet. Set one up with: omakai model setup"), "{}", run.stdout);
    assert_eq!(fake.calls(), [Call::Status, Call::ModelList]);

    // One is ready and simply not running: choosing it is the next step.
    let run = answer(new_machine()).run(&["doctor"]);
    assert_eq!(run.stdout.lines().nth(1), Some("--  model     none running. Choose one with: omakai model"), "{}", run.stdout);
}

#[test]
fn doctor_says_how_much_of_the_context_is_left_for_a_conversation() {
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: Status { fixed_prompt_tokens: Some(4100), ..status(State::Idle) } })]);
    fake.stub("keystone", "exit 0");
    let run = fake.run(&["doctor"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let row = run.stdout.lines().nth(2).unwrap_or_default().to_string();
    assert!(row.starts_with("ok") && row.contains("context"), "{}", run.stdout);
    assert!(row.contains("32k in all; instructions and tools take about 4k, 29k left for a conversation"), "{row}");

    // A window the instructions fill by more than half is said to be too small, with what to do.
    let small = ActiveModel { recipe: "tiny".into(), model: "tiny".into(), context_tokens: 6000, location: "local".into() };
    let fake = Fake::start(move |r| vec![ok(r.id, Reply::Status { status: Status { fixed_prompt_tokens: Some(4100), model: Some(small.clone()), ..status(State::Idle) } })]);
    let run = fake.run(&["doctor"]);
    let row = run.stdout.lines().nth(2).unwrap_or_default().to_string();
    assert!(row.starts_with("--") && row.contains("omakai model"), "{}", run.stdout);
}

#[test]
fn sudo_says_root_is_off_and_how_to_turn_it_on() {
    let fake = Fake::down();
    // No sudo on the PATH that lets the helper run: it reads as not set up.
    fake.stub("sudo", "exit 1");
    let run = fake.run(&["sudo"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Root is off") && run.stdout.contains("omakai sudo setup"), "{}", run.stdout);
    std::fs::create_dir_all(fake.config()).unwrap();
    std::fs::write(fake.config().join("config.toml"), "[sudo]\nenabled = true\n").unwrap();
    let run = fake.run(&["sudo", "status"]);
    assert!(run.stdout.contains("Root is on in config.toml, but") && run.stdout.contains("omakai sudo setup"), "{}", run.stdout);
}

#[test]
fn sudo_status_checks_that_all_of_root_needs_no_password_before_saying_so() {
    let fake = Fake::down();
    std::fs::create_dir_all(fake.config()).unwrap();
    std::fs::write(fake.config().join("config.toml"), "[sudo]\nenabled = true\nall = true\n").unwrap();
    // The helper's rule is there, the rule for everything is not: what a plain `setup` leaves.
    fake.stub("sudo", "[ \"$4\" = check ] && { echo ok; exit 0; }\nexit 1");
    let run = fake.run(&["sudo"]);
    assert!(run.stdout.contains("asks for a password") && run.stdout.contains("omakai sudo setup --all"), "{}", run.stdout);
    assert!(!run.stdout.contains("Root is on, all of it:"), "{}", run.stdout);
    fake.stub("sudo", "[ \"$4\" = check ] && echo ok\nexit 0");
    let run = fake.run(&["sudo"]);
    assert!(run.stdout.contains("Root is on, all of it:"), "{}", run.stdout);
}

#[test]
fn doctor_without_the_daemon_is_exit_1() {
    let run = Fake::down().run(&["doctor"]);
    assert_eq!(run.code, 1);
    assert!(run.stdout.contains("omakai daemon start"), "{}", run.stdout);
    let fake = Fake::start(|r| vec![ok(r.id, Reply::Status { status: Status { state: State::ModelDown, model: None, ..status(State::Idle) } })]);
    let run = fake.run(&["doctor"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.lines().nth(1).unwrap().contains("omakai model"), "{}", run.stdout);
}

/// The chat and the bar widget run commands with no input. Asking for a Space's instructions
/// that way prints them; only text given as words or piped in replaces them.
#[test]
fn space_instructions_are_printed_not_erased_when_nothing_is_piped_in() {
    let fake = Fake::down();
    let data_dir = fake.dir.path().join("data");
    let space = |args: &[&str], stdin: Stdio| {
        let out = Command::new(env!("CARGO_BIN_EXE_omakai"))
            .arg("space")
            .args(args)
            .env("HOME", fake.dir.path())
            .env("OMAKAI_STATE_DIR", fake.dir.path().join("state"))
            .env("OMAKAI_RUNTIME_DIR", fake.dir.path().join("run"))
            .env("OMAKAI_CONFIG_DIR", fake.config())
            .env("OMAKAI_DATA_DIR", &data_dir)
            .current_dir(fake.dir.path())
            .stdin(stdin)
            .output()
            .unwrap();
        Run::from(out)
    };
    let made = space(&["new", "trip", "--instructions", "Keep prices in JPY."], Stdio::null());
    assert_eq!(made.code, 0, "{}", made.stderr);
    for _ in 0..2 {
        let shown = space(&["instructions", "trip"], Stdio::null());
        assert_eq!((shown.code, shown.stdout.trim()), (0, "Keep prices in JPY."), "{}", shown.stderr);
    }
    let set = space(&["instructions", "trip", "Use", "USD."], Stdio::null());
    assert!(set.stdout.contains("Updated instructions"), "{}", set.stdout);
    assert_eq!(space(&["instructions", "trip"], Stdio::null()).stdout.trim(), "Use USD.");
}

#[test]
fn artifact_open_launches_single_use_ticket_without_exposing_token_in_argv_or_stdout() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let spaces_root = data_dir.join("spaces");
    let store = omakai_spaces::Spaces::new(spaces_root.clone());
    store
        .write_artifact("demo", "report", "html", Some("Report"), "<h1>Report</h1>", None)
        .unwrap();

    let server = rt.block_on(omakai_spaces::ArtifactServer::start_spaces(spaces_root, 0)).unwrap();
    let base_url = server.base_url();
    let token = server.token().to_string();
    let addr = server.addr();

    let fake_base = base_url.clone();
    let fake = Fake::start(move |r| {
        let mut s = status(State::Idle);
        s.artifacts_url = Some(fake_base.clone());
        vec![ok(r.id, Reply::Status { status: s })]
    });
    fake.stub("chromium", "printf '%s\\n' \"$@\" > \"$STUB_LOG\"");

    let out = Command::new(env!("CARGO_BIN_EXE_omakai"))
        .args(["artifact", "open", "demo", "report"])
        .env("OMAKAI_RUNTIME_DIR", fake.dir.path().join("run"))
        .env("OMAKAI_CONFIG_DIR", fake.config())
        .env("OMAKAI_DATA_DIR", &data_dir)
        .env("PATH", fake.dir.path().join("bin"))
        .env("STUB_LOG", fake.dir.path().join("log"))
        .current_dir(fake.dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let run = Run::from(out);
    assert_eq!(run.code, 0, "stderr={}", run.stderr);
    assert!(!run.stdout.contains(&token), "stdout leaked master token: {}", run.stdout);
    assert!(!run.stdout.contains("/t/"), "stdout leaked /t/ path: {}", run.stdout);

    // The browser is detached, so `omakai` returns before the stub has run. On a loaded machine
    // the stub can take seconds to start; wait for a whole line, not just a created file.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let argv = loop {
        let log = fake.log();
        if log.ends_with('\n') || std::time::Instant::now() >= deadline {
            break log;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    let launched = argv.trim();
    assert!(
        launched.starts_with(&format!("--app=http://{addr}/open/")),
        "expected ticket URL in browser argv, got: {launched}"
    );
    assert!(!launched.contains(&token), "browser argv leaked master token: {launched}");
    assert!(!launched.contains("/t/"), "browser argv leaked /t/ path: {launched}");

    // Redeem the launched ticket URL once -> 302 to bound viewer; second attempt -> 403.
    let ticket_path = launched.strip_prefix(&format!("--app=http://{addr}")).unwrap().to_string();
    let (first, second) = rt.block_on(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let get = |path: String| async move {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };
        let r1 = get(ticket_path.clone()).await;
        let r2 = get(ticket_path).await;
        (r1, r2)
    });
    assert!(first.starts_with("HTTP/1.1 302 Found"), "{first}");
    assert!(first.contains(&format!("Location: /t/{token}/view/demo/report.html\r\n")), "{first}");
    assert!(first.contains("Cache-Control: no-store"), "{first}");
    assert!(second.starts_with("HTTP/1.1 403 Forbidden"), "{second}");
}

// ---- scheduled tasks, reminders, file watches, and pre-execution conditions ----

fn run_trigger(fake: &Fake, args: &[&str]) -> Run {
    let state_dir = fake.dir.path().join("state");
    let _ = std::fs::create_dir_all(&state_dir);
    let out = Command::new(env!("CARGO_BIN_EXE_omakai"))
        .arg("trigger")
        .args(args)
        .env("OMAKAI_RUNTIME_DIR", fake.dir.path().join("run"))
        .env("OMAKAI_CONFIG_DIR", fake.config())
        .env("OMAKAI_STATE_DIR", &state_dir)
        .env("OMAKAI_NO_TIMER", "1")
        .env("PATH", format!("{}:/usr/bin:/bin", fake.dir.path().join("bin").display()))
        .env("STUB_LOG", fake.dir.path().join("log"))
        .current_dir(fake.dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run::from(out)
}

#[test]
fn trigger_wall_clock_and_one_shot_reminder_fire_and_auto_disable() {
    let fake = Fake::down();
    fake.stub("notify-send", "printf 'NOTIFY %s\\n' \"$*\" >> \"$STUB_LOG\"");

    let add_briefing = run_trigger(
        &fake,
        &["add", "school-briefing", "--at", "17:00", "--days", "weekdays", "--prompt", "Summarise school activities", "--yes"],
    );
    assert_eq!(add_briefing.code, 0, "{}", add_briefing.stderr);
    assert!(add_briefing.stdout.contains("weekdays at 17:00"), "{}", add_briefing.stdout);

    let add_rem = run_trigger(&fake, &["add", "take-vitamins", "--at", "07:00", "--once", "--remind", "Take your vitamins", "--yes"]);
    assert_eq!(add_rem.code, 0, "{}", add_rem.stderr);
    assert!(add_rem.stdout.contains("once at 07:00"), "{}", add_rem.stdout);

    // Running the one-shot reminder notifies and disables itself automatically.
    let run = run_trigger(&fake, &["run", "take-vitamins"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Take your vitamins"), "{}", run.stdout);
    assert!(fake.log().contains("Omakai reminder: take-vitamins"), "{}", fake.log());

    let list = run_trigger(&fake, &["list", "--json"]);
    assert_eq!(list.code, 0, "{}", list.stderr);
    let rows: Vec<serde_json::Value> = lines(&list.stdout);
    let rem = rows.iter().find(|r| r["name"] == "take-vitamins").unwrap();
    assert_eq!(rem["enabled"], false);
    assert_eq!(rem["once"], true);
    assert_eq!(rem["runs"], 1);

    // `omakai schedule` is a visible CLI alias for `omakai trigger`.
    let state_dir = fake.dir.path().join("state");
    let alias_out = Command::new(env!("CARGO_BIN_EXE_omakai"))
        .args(["schedule", "list", "--json"])
        .env("OMAKAI_RUNTIME_DIR", fake.dir.path().join("run"))
        .env("OMAKAI_CONFIG_DIR", fake.config())
        .env("OMAKAI_STATE_DIR", &state_dir)
        .env("OMAKAI_NO_TIMER", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let alias_run = Run::from(alias_out);
    assert_eq!(alias_run.code, 0, "{}", alias_run.stderr);
    assert_eq!(alias_run.stdout, list.stdout);
}

#[test]
fn trigger_watch_fires_only_when_file_changes_and_provides_prev_snapshot() {
    // The second run finds the file changed again while the model was still answering.
    let edit_during_run: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let edit = edit_during_run.clone();
    let fake = Fake::start(move |r| match &r.call {
        Call::Prompt(_) => {
            if let Some(path) = edit.lock().unwrap().take() {
                std::fs::write(path, "item,amount\ncoffee,5\nlunch,14\ndinner,30\ntaxi,9\n").unwrap();
            }
            vec![ok(r.id, Reply::Turn { session: "s1".into(), text: "Added row: lunch, 14".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 })]
        }
        _ => vec![ok(r.id, Reply::Ok)],
    });
    fake.stub("notify-send", "printf 'NOTIFY %s\\n' \"$*\" >> \"$STUB_LOG\"");

    let csv = fake.dir.path().join("expenses.csv");
    std::fs::write(&csv, "item,amount\ncoffee,5\n").unwrap();
    let prev = fake.dir.path().join("state/triggers/watch-expenses.prev");

    // Nothing there to watch: say so, and save nothing.
    let missing = run_trigger(&fake, &["add", "watch-nothing", "--watch", "no-such-file.csv", "--remind", "changed", "--yes"]);
    assert_eq!(missing.code, 2, "{}", missing.stderr);
    assert!(missing.stderr.contains("There is nothing to watch at") && missing.stderr.contains("Create the file or folder first"), "{}", missing.stderr);

    // A path given from the current directory is saved in full: the timer runs somewhere else.
    let add = run_trigger(&fake, &["add", "watch-expenses", "--watch", "expenses.csv", "--prompt", "Tell me newly added rows", "--yes"]);
    assert_eq!(add.code, 0, "{}", add.stderr);
    let show = run_trigger(&fake, &["show", "watch-expenses"]);
    let saved = show.stdout.lines().find_map(|l| l.trim().strip_prefix("watch: ")).unwrap_or_else(|| panic!("{}", show.stdout));
    assert!(std::path::Path::new(saved).is_absolute() && saved.ends_with("/expenses.csv"), "{saved}");
    // The first copy is there from the start, and only its owner can read it.
    assert_eq!(std::fs::read_to_string(&prev).unwrap(), "item,amount\ncoffee,5\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // Tick while unchanged -> does NOT wake the model or notify.
    let tick1 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick1.code, 0, "{}", tick1.stderr);
    assert!(fake.calls().is_empty(), "unchanged file must not wake model: {:?}", fake.calls());
    assert!(fake.log().is_empty(), "unchanged file must not notify: {}", fake.log());

    // Append a row -> tick wakes the model with the `.prev` snapshot path and notifies.
    std::fs::write(&csv, "item,amount\ncoffee,5\nlunch,14\n").unwrap();
    let tick2 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick2.code, 0, "{}", tick2.stderr);
    let [Call::Prompt(p)] = &fake.calls()[..] else { panic!("expected 1 prompt call, got {:?}", fake.calls()) };
    assert!(p.text.contains("expenses.csv"), "{}", p.text);
    assert!(p.text.contains("watch-expenses.prev"), "prompt should reference .prev snapshot: {}", p.text);
    assert!(fake.log().contains("Added row: lunch, 14"), "{}", fake.log());

    // The copy now holds what the run saw, for the next comparison.
    assert_eq!(std::fs::read_to_string(&prev).unwrap(), "item,amount\ncoffee,5\nlunch,14\n");

    // Next tick with no further changes -> silent again.
    let tick3 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick3.code, 0, "{}", tick3.stderr);
    assert_eq!(fake.calls().len(), 1);

    // A change made while a run is under way is not lost: the copy is from when that run
    // started, and the next tick fires for what came after.
    std::fs::write(&csv, "item,amount\ncoffee,5\nlunch,14\ndinner,30\n").unwrap();
    *edit_during_run.lock().unwrap() = Some(csv.clone());
    let tick4 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick4.code, 0, "{}", tick4.stderr);
    assert_eq!(fake.calls().len(), 2);
    assert_eq!(std::fs::read_to_string(&prev).unwrap(), "item,amount\ncoffee,5\nlunch,14\ndinner,30\n");
    let tick5 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick5.code, 0, "{}", tick5.stderr);
    assert_eq!(fake.calls().len(), 3, "the row added during the run must fire the trigger again");
    assert!(std::fs::read_to_string(&prev).unwrap().ends_with("taxi,9\n"));

    // A file that has grown past the copy limit is still watched, but no stale copy is handed out.
    std::fs::write(&csv, vec![b'x'; 4 * 1024 * 1024 + 1]).unwrap();
    let tick6 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick6.code, 0, "{}", tick6.stderr);
    assert_eq!(fake.calls().len(), 4);
    assert!(!prev.exists(), "a copy of an older version must not stay behind");
    let tick7 = run_trigger(&fake, &["tick"]);
    assert_eq!(tick7.code, 0, "{}", tick7.stderr);
    assert_eq!(fake.calls().len(), 4);

    // Removing the trigger removes its copy and its state.
    std::fs::write(&csv, "item,amount\n").unwrap();
    assert_eq!(run_trigger(&fake, &["tick"]).code, 0);
    assert!(prev.exists());
    assert_eq!(run_trigger(&fake, &["remove", "watch-expenses"]).code, 0);
    assert!(!prev.exists());
}

#[test]
fn trigger_pre_conditions_skip_silently_when_unmet_and_notify_when_met() {
    let reply_text = Arc::new(Mutex::new("NONE".to_string()));
    let reply_ref = reply_text.clone();
    let fake = Fake::start(move |r| match &r.call {
        Call::Prompt(_) => {
            let text = reply_ref.lock().unwrap().clone();
            vec![ok(r.id, Reply::Turn { session: "s1".into(), text, stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 })]
        }
        _ => vec![ok(r.id, Reply::Ok)],
    });
    fake.stub("notify-send", "printf 'NOTIFY %s\\n' \"$*\" >> \"$STUB_LOG\"");

    // 1. `--when` shell pre-check failing skips execution without running command or notifying.
    let marker = fake.dir.path().join("ran.txt");
    let add_when = run_trigger(
        &fake,
        &[
            "add",
            "guarded-cmd",
            "--every",
            "1h",
            "--when",
            "false",
            "--command",
            &format!("echo ran > {}; echo executed", marker.display()),
            "--yes",
        ],
    );
    assert_eq!(add_when.code, 0, "{}", add_when.stderr);
    let skipped = run_trigger(&fake, &["run", "guarded-cmd"]);
    assert_eq!(skipped.code, 0, "{}", skipped.stderr);
    assert!(!marker.exists(), "--when failure must prevent command execution");
    assert!(skipped.stderr.contains("skipped: condition not met"), "{}", skipped.stderr);
    assert!(fake.log().is_empty(), "skipped run must not call notify-send: {}", fake.log());

    // A check that keeps saying no is written to the log once, not once a minute for ever.
    let again = run_trigger(&fake, &["run", "guarded-cmd"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    let log = std::fs::read_to_string(fake.dir.path().join("state/triggers/guarded-cmd.log")).unwrap();
    assert_eq!(log.matches(" skipped\n").count(), 1, "{log}");

    // `--force` bypasses `--when` and runs the command.
    let forced = run_trigger(&fake, &["run", "guarded-cmd", "--force"]);
    assert_eq!(forced.code, 0, "{}", forced.stderr);
    assert!(marker.exists(), "--force must execute command");
    assert!(fake.log().contains("executed"), "{}", fake.log());

    // 2. `--if` semantic condition on `--prompt`: `NONE` skips notification cleanly, non-NONE notifies.
    let add_if = run_trigger(
        &fake,
        &[
            "add",
            "my-tasks-9am",
            "--at",
            "09:00",
            "--if",
            "there is a task with my name",
            "--prompt",
            "List my tasks",
            "--yes",
        ],
    );
    assert_eq!(add_if.code, 0, "{}", add_if.stderr);
    let log_before = fake.log();
    let run_none = run_trigger(&fake, &["run", "my-tasks-9am"]);
    assert_eq!(run_none.code, 0, "{}", run_none.stderr);
    assert!(run_none.stderr.contains("skipped: condition not met"), "{}", run_none.stderr);
    assert_eq!(fake.log(), log_before, "NONE reply must not raise notify-send");

    // Verify the prompt sent to the daemon instructs `NONE` on unmet condition.
    let Call::Prompt(p) = &fake.calls()[0] else { panic!("{:?}", fake.calls()) };
    assert!(p.text.contains("there is a task with my name") && p.text.contains("NONE"), "{}", p.text);

    // Now the condition IS met -> notifies with the task summary.
    *reply_text.lock().unwrap() = "1 open task: Review Q4 roadmap".into();
    let run_hit = run_trigger(&fake, &["run", "my-tasks-9am"]);
    assert_eq!(run_hit.code, 0, "{}", run_hit.stderr);
    assert!(fake.log().contains("Review Q4 roadmap"), "{}", fake.log());
}

#[test]
fn trigger_with_space_and_channel_delivers_answer_and_respects_notify_on() {
    use std::sync::{Arc, Mutex};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = seen.clone();
    let (base, _srv) = rt.block_on(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                seen_srv.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = r#"{"ok":true,"result":{"message_id":1}}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    });

    let fake = Fake::start(|r| match &r.call {
        Call::Prompt(p) => {
            assert_eq!(p.space.as_deref(), Some("briefing"), "trigger must bind prompt to its Space");
            assert!(p.unattended.is_some());
            vec![
                ev(r.id, Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "df -h".into(), agent: None }),
                ok(r.id, Reply::Turn { session: "s1".into(), text: "Disk 42% used.".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 }),
            ]
        }
        _ => vec![ok(r.id, Reply::Ok)],
    });
    let data_dir = fake.dir.path().join("data");
    let state_dir = fake.dir.path().join("state");
    let spaces = omakai_spaces::Spaces::new(data_dir.join("spaces"));
    spaces.create_space("briefing", "Daily briefing", None, Some("Keep it short.")).unwrap();
    let ch_dir = fake.config().join("channels");
    let ch_file = omakai_channels::store::ChannelFile {
        kind: "telegram".into(),
        enabled: true,
        chat_id: Some(777),
        base_url: base,
        ..omakai_channels::store::ChannelFile::default()
    };
    omakai_channels::store::save(&ch_dir, "telegram", &ch_file).unwrap();
    omakai_channels::store::save_key(&ch_dir, "telegram", "123:tok").unwrap();

    fake.stub("notify-send", "printf 'NOTIFY %s\\n' \"$*\" >> \"$STUB_LOG\"");
    let run_cli = |args: &[&str]| {
        Run::from(
            fake.command(args)
                .env("OMAKAI_STATE_DIR", &state_dir)
                .env("OMAKAI_NO_TIMER", "1")
                .stdin(Stdio::null())
                .output()
                .unwrap(),
        )
    };

    // Missing space or channel is refused before saving.
    let bad_space = run_cli(&["trigger", "add", "t1", "--every", "1d", "--prompt", "hi", "--space", "nope", "--yes"]);
    assert_ne!(bad_space.code, 0);
    assert!(bad_space.stderr.contains("no Space named `nope`"), "{}", bad_space.stderr);
    let bad_chan = run_cli(&["trigger", "add", "t1", "--every", "1d", "--prompt", "hi", "--channel", "nope", "--yes"]);
    assert_ne!(bad_chan.code, 0);
    assert!(bad_chan.stderr.contains("no channel named `nope`"), "{}", bad_chan.stderr);

    // Add trigger with --space and --channel, verify show & list --json.
    let add = run_cli(&[
        "trigger", "add", "daily-brief", "--every", "1d",
        "--prompt", "Summarize disk usage", "--space", "briefing", "--channel", "telegram", "--yes",
    ]);
    assert_eq!(add.code, 0, "stderr={}", add.stderr);
    assert!(add.stdout.contains("space: briefing"), "{}", add.stdout);
    assert!(add.stdout.contains("delivers to channel: telegram (always)"), "{}", add.stdout);

    let show = run_cli(&["trigger", "show", "daily-brief"]);
    assert_eq!(show.code, 0, "stderr={}", show.stderr);
    assert!(show.stdout.contains("space: briefing") && show.stdout.contains("channel: telegram (always)"), "{}", show.stdout);

    let list_json = run_cli(&["trigger", "list", "--json"]);
    assert_eq!(list_json.code, 0, "stderr={}", list_json.stderr);
    let row: serde_json::Value = serde_json::from_str(list_json.stdout.trim()).unwrap();
    assert_eq!(row["space"], "briefing");
    assert_eq!(row["channel"], "telegram");
    assert_eq!(row["notify_on"], "always");

    // Running delivers clean reply (not tool trace) to Telegram.
    let run = run_cli(&["trigger", "run", "daily-brief"]);
    assert_eq!(run.code, 0, "stderr={}", run.stderr);
    {
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 1, "expected 1 Telegram delivery: {sent:?}");
        assert!(sent[0].contains("<b>daily-brief</b>") && sent[0].contains("Disk 42% used."), "{}", sent[0]);
        assert!(!sent[0].contains("df -h"), "tool trace should stay in the log, not the chat message: {}", sent[0]);
    }

    // With --notify-on failure, a succeeding run sends nothing.
    let add_fail_only = run_cli(&[
        "trigger", "add", "quiet-check", "--every", "1h",
        "--command", "echo ok", "--channel", "telegram", "--notify-on", "failure", "--yes",
    ]);
    assert_eq!(add_fail_only.code, 0, "stderr={}", add_fail_only.stderr);
    let quiet_run = run_cli(&["trigger", "run", "quiet-check"]);
    assert_eq!(quiet_run.code, 0, "stderr={}", quiet_run.stderr);
    assert_eq!(seen.lock().unwrap().len(), 1, "notify-on failure must stay silent when ok");

    // `omakai channel send` delivers a message or image+caption directly to an enabled channel.
    let chart = fake.dir.path().join("memory-breakdown.png");
    std::fs::write(&chart, b"\x89PNG\r\n\x1a\nfake-chart-bytes").unwrap();
    let img_run = run_cli(&["channel", "send", "telegram", "--image", chart.to_str().unwrap(), "Memory at 82%"]);
    assert_eq!(img_run.code, 0, "stderr={}", img_run.stderr);
    assert!(img_run.stdout.contains("Sent image to `telegram`"), "{}", img_run.stdout);
    {
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 2, "expected 2 Telegram calls: {sent:?}");
        assert!(sent[1].contains("Memory at 82%"), "{}", sent[1]);
    }

    // `--file` sends any file as a document, and cannot be given with `--image`.
    let notes = fake.dir.path().join("notes.pdf");
    std::fs::write(&notes, b"%PDF-1.7 fake-notes").unwrap();
    let file_run = run_cli(&["channel", "send", "telegram", "--file", notes.to_str().unwrap(), "The notes"]);
    assert_eq!(file_run.code, 0, "stderr={}", file_run.stderr);
    assert!(file_run.stdout.contains("Sent file to `telegram`"), "{}", file_run.stdout);
    {
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 3, "expected 3 Telegram calls: {sent:?}");
        assert!(sent[2].contains("notes.pdf") && sent[2].contains("The notes"), "{}", sent[2]);
    }
    let both = run_cli(&["channel", "send", "telegram", "--file", notes.to_str().unwrap(), "--image", chart.to_str().unwrap()]);
    assert_eq!(both.code, 2, "stderr={}", both.stderr);

    // No message, --image or --file is a usage error (exit 2).
    let empty_send = run_cli(&["channel", "send", "telegram"]);
    assert_eq!(empty_send.code, 2, "stderr={}", empty_send.stderr);

    // `--button-label` + `--button-url` validates pairs and HTTPS and delivers inline buttons.
    let mismatch_btn = run_cli(&["channel", "send", "telegram", "Review", "--button-label", "Open"]);
    assert_eq!(mismatch_btn.code, 2, "stderr={}", mismatch_btn.stderr);
    let btn_run = run_cli(&[
        "channel",
        "send",
        "telegram",
        "Review request",
        "--button-label",
        "Open review",
        "--button-url",
        "https://review.example.com/r/42",
    ]);
    assert_eq!(btn_run.code, 0, "stderr={}", btn_run.stderr);
    assert!(
        seen.lock().unwrap().last().unwrap().contains("Open review (review.example.com)"),
        "{:?}",
        seen.lock().unwrap().last()
    );

    // A reminder with --channel sends its text, and a one-shot is done after it.
    let sent_before = seen.lock().unwrap().len();
    let tea = run_cli(&["trigger", "add", "tea-time", "--in", "5m", "--remind", "Tea is ready", "--channel", "telegram", "--yes"]);
    assert_eq!(tea.code, 0, "stderr={}", tea.stderr);
    assert!(tea.stdout.contains("delivers to channel: telegram (always)"), "{}", tea.stdout);
    assert_eq!(run_cli(&["trigger", "run", "tea-time"]).code, 0);
    {
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), sent_before + 1, "{sent:?}");
        assert!(sent[sent_before].contains("<b>tea-time</b>") && sent[sent_before].contains("Tea is ready"), "{}", sent[sent_before]);
    }
    let rows: Vec<serde_json::Value> = lines(&run_cli(&["trigger", "list", "--json"]).stdout);
    let tea_row = rows.iter().find(|r| r["name"] == "tea-time").unwrap();
    assert_eq!((&tea_row["enabled"], &tea_row["channel"], &tea_row["schedule"].as_str().map(|s| s.starts_with("once at"))), (&false.into(), &"telegram".into(), &Some(true)));

    // A wall-clock prompt trigger in a Space, watching nothing: the Space and the answer both arrive.
    let at = run_cli(&["trigger", "add", "evening-brief", "--at", "17:00", "--prompt", "Summarize", "--space", "briefing", "--channel", "telegram", "--yes"]);
    assert_eq!(at.code, 0, "stderr={}", at.stderr);
    assert_eq!(run_cli(&["trigger", "run", "evening-brief"]).code, 0);
    assert!(seen.lock().unwrap().last().unwrap().contains("<b>evening-brief</b>"));

    // A run skipped by --when sends nothing, whatever --notify-on says, and is not a failure.
    let sent_before = seen.lock().unwrap().len();
    for (name, notify_on) in [("skip-always", "always"), ("skip-failure", "failure")] {
        let add = run_cli(&["trigger", "add", name, "--every", "1h", "--when", "false", "--command", "echo ran", "--channel", "telegram", "--notify-on", notify_on, "--yes"]);
        assert_eq!(add.code, 0, "stderr={}", add.stderr);
        let skipped = run_cli(&["trigger", "run", name]);
        assert_eq!(skipped.code, 0, "stderr={}", skipped.stderr);
        assert!(skipped.stderr.contains("skipped: condition not met"), "{}", skipped.stderr);
    }
    assert_eq!(seen.lock().unwrap().len(), sent_before, "a skipped run must not reach the channel");

    // A one-shot is done even when the chat cannot be reached, and the run keeps its result.
    let down = omakai_channels::store::ChannelFile {
        kind: "telegram".into(),
        enabled: true,
        chat_id: Some(777),
        base_url: "http://127.0.0.1:1".into(),
        ..omakai_channels::store::ChannelFile::default()
    };
    omakai_channels::store::save(&ch_dir, "down", &down).unwrap();
    omakai_channels::store::save_key(&ch_dir, "down", "123:tok").unwrap();
    assert_eq!(run_cli(&["trigger", "add", "lost-note", "--in", "5m", "--remind", "Nobody hears this", "--channel", "down", "--yes"]).code, 0);
    let lost = run_cli(&["trigger", "run", "lost-note"]);
    assert_eq!(lost.code, 0, "stderr={}", lost.stderr);
    assert!(lost.stderr.contains("delivery to channel `down` failed"), "{}", lost.stderr);
    let rows: Vec<serde_json::Value> = lines(&run_cli(&["trigger", "list", "--json"]).stdout);
    let lost_row = rows.iter().find(|r| r["name"] == "lost-note").unwrap();
    assert_eq!((&lost_row["enabled"], &lost_row["last_ok"]), (&false.into(), &true.into()));

    // A reminder does not run Omakai, so it cannot be bound to a Space.
    let no_space = run_cli(&["trigger", "add", "spaced-note", "--in", "5m", "--remind", "x", "--space", "briefing", "--yes"]);
    assert_eq!(no_space.code, 2, "stderr={}", no_space.stderr);
    assert!(no_space.stderr.contains("--space only goes with --prompt"), "{}", no_space.stderr);

    // A Space removed after the trigger was added fails the run with what to do, and the
    // failure still reaches the channel.
    let sent_before = seen.lock().unwrap().len();
    std::fs::remove_dir_all(data_dir.join("spaces").join("briefing")).unwrap();
    let gone = run_cli(&["trigger", "run", "daily-brief"]);
    assert_eq!(gone.code, 1, "stderr={}", gone.stderr);
    assert!(gone.stderr.contains("Space `briefing` no longer exists") && gone.stderr.contains("omakai space new briefing"), "{}", gone.stderr);
    let sent = seen.lock().unwrap();
    assert_eq!(sent.len(), sent_before + 1, "expected the failure to be delivered: {sent:?}");
    assert!(sent[sent_before].contains("<b>daily-brief failed</b>"), "{}", sent[sent_before]);
}

#[test]
fn stop_and_resume_control_desktop_emergency_stop_and_status_reports_it() {
    let emergency = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let emergency_for_fake = emergency.clone();
    let fake = Fake::start(move |r| {
        let mut s = status(State::Idle);
        match r.call {
            Call::EmergencyStop => {
                emergency_for_fake.store(true, std::sync::atomic::Ordering::SeqCst);
                s.desktop_paused = true;
                s.desktop_emergency_stopped = true;
                vec![ok(r.id, Reply::Status { status: s })]
            }
            Call::DesktopResume => {
                emergency_for_fake.store(false, std::sync::atomic::Ordering::SeqCst);
                s.desktop_paused = false;
                s.desktop_emergency_stopped = false;
                vec![ok(r.id, Reply::Status { status: s })]
            }
            Call::Status => {
                let stopped = emergency_for_fake.load(std::sync::atomic::Ordering::SeqCst);
                s.desktop_paused = stopped;
                s.desktop_emergency_stopped = stopped;
                vec![ok(r.id, Reply::Status { status: s })]
            }
            Call::Subscribe => {
                let stopped = Status { desktop_paused: true, desktop_emergency_stopped: true, ..status(State::Idle) };
                let paused = Status { desktop_paused: true, desktop_emergency_stopped: false, ..status(State::Idle) };
                vec![
                    ev(r.id, Event::Status { status: stopped }),
                    ev(r.id, Event::Status { status: paused }),
                    ok(r.id, Reply::Ok),
                ]
            }
            _ => vec![ok(r.id, Reply::Ok)],
        }
    });

    // `omakai stop` sends Call::EmergencyStop and prints the resume instruction.
    let stop = fake.run(&["stop"]);
    assert_eq!(stop.code, 0, "stderr={}", stop.stderr);
    assert_eq!(stop.stdout.trim(), "Stopped. Desktop control is paused. Resume with: omakai resume");

    // `omakai status` reports emergency stop clearly and names `omakai resume`.
    let st_stopped = fake.run(&["status"]);
    assert_eq!(st_stopped.code, 0, "stderr={}", st_stopped.stderr);
    assert!(
        st_stopped.stdout.contains("desktop  paused (emergency stop). Resume with: omakai resume"),
        "{}",
        st_stopped.stdout
    );

    // `omakai watch` shows both emergency-stop and viewer-pause states briefly.
    let watch = fake.run(&["watch"]);
    assert_eq!(watch.code, 0, "stderr={}", watch.stderr);
    let watch_lines: Vec<&str> = watch.stdout.lines().collect();
    assert_eq!(watch_lines, ["idle · fast · desktop paused (emergency stop)", "idle · fast · desktop paused"]);

    // `omakai resume` sends Call::DesktopResume and prints confirmation.
    let resume = fake.run(&["resume"]);
    assert_eq!(resume.code, 0, "stderr={}", resume.stderr);
    assert_eq!(resume.stdout.trim(), "Desktop control resumed.");

    // After resume, `omakai status` no longer shows the paused desktop line.
    let st_resumed = fake.run(&["status"]);
    assert_eq!(st_resumed.code, 0, "stderr={}", st_resumed.stderr);
    assert!(!st_resumed.stdout.contains("desktop  paused"), "{}", st_resumed.stdout);

    assert_eq!(
        fake.calls(),
        [Call::EmergencyStop, Call::Status, Call::Subscribe, Call::DesktopResume, Call::Status]
    );
}

#[test]
fn voice_json_plain_async_override_and_empty_speech() {
    let fake = Fake::down();
    let wav_perm_log = fake.dir.path().join("wav-mode");

    // Stub `pw-record`: verify exact flags, check 0600 permissions, write dummy WAV bytes.
    fake.stub(
        "pw-record",
        &format!(
            r#"printf '%s\n' "$*" >> "$STUB_LOG"
wav=""
for arg in "$@"; do wav="$arg"; done
if [ -f "$wav" ]; then
  ls -l "$wav" > "{}"
fi
printf 'RIFF\0\0\0\0WAVEfmt ' > "$wav"
"#,
            wav_perm_log.display()
        ),
    );

    // Stub `superwhisper` returning direct JSON with surrounding whitespace.
    fake.stub(
        "superwhisper",
        r#"if [ "$1" = "transcribe" ] && [ -s "$2" ]; then
  printf '{"text":"  open the browser  "}\n'
else
  exit 1
fi"#,
    );

    // Works with no daemon running: `omakai voice` never contacts the daemon.
    let as_json = fake.run(&["voice", "--json"]);
    assert_eq!(as_json.code, 0, "stderr={}", as_json.stderr);
    let parsed: serde_json::Value = serde_json::from_str(as_json.stdout.trim()).unwrap();
    assert_eq!(parsed, serde_json::json!({ "transcript": "open the browser" }));

    let plain = fake.run(&["voice"]);
    assert_eq!(plain.code, 0, "stderr={}", plain.stderr);
    assert_eq!(plain.stdout.trim(), "open the browser");

    // Verify recorder received exact expected flags and private 0600 temp file.
    let log = fake.log();
    assert!(log.contains("--format=s16 --rate=16000 --channels=1"), "log={log}");
    let mode_line = std::fs::read_to_string(&wav_perm_log).unwrap();
    assert!(mode_line.starts_with("-rw-------"), "expected 0600 WAV file, got: {mode_line}");

    // Verify temp WAV file was cleaned up on exit.
    let tmp_dir = fake.dir.path().join("run/tmp");
    let remaining: Vec<_> = std::fs::read_dir(&tmp_dir).unwrap().collect();
    assert!(remaining.is_empty(), "expected temp WAV cleanup, found: {remaining:?}");

    // Verify async `superwhisper transcribe` -> `superwhisper read` polling flow.
    fake.stub(
        "superwhisper",
        r#"if [ "$1" = "transcribe" ] && [ -s "$2" ]; then
  printf '{"ok":true,"session_id":7}\n'
elif [ "$1" = "read" ]; then
  printf '{"session_id":7,"text":"check my calendar"}\n'
else
  exit 1
fi"#,
    );
    let async_run = fake.run(&["voice", "--json"]);
    assert_eq!(async_run.code, 0, "stderr={}", async_run.stderr);
    assert_eq!(async_run.stdout.trim(), r#"{"transcript":"check my calendar"}"#);

    // Verify `OMAKAI_VOICE_STT` override works with a custom local transcriber.
    let custom_stt = fake.dir.path().join("custom-stt");
    omakai_testkit::write_executable(
        &custom_stt,
        "#!/bin/sh\nif [ \"$1\" = \"transcribe\" ] && [ -s \"$2\" ]; then printf '  custom stt reply  \\n'; else exit 1; fi\n",
    );
    let mut cmd = fake.command(&["voice", "--json"]);
    cmd.env("OMAKAI_VOICE_STT", &custom_stt);
    let override_run = Run::from(cmd.stdin(Stdio::null()).output().unwrap());
    assert_eq!(override_run.code, 0, "stderr={}", override_run.stderr);
    assert_eq!(override_run.stdout.trim(), r#"{"transcript":"custom stt reply"}"#);

    // Verify empty / whitespace-only transcript exits non-zero with "No speech detected." and cleans up WAV.
    fake.stub("superwhisper", r#"printf '{"text":"   \\n\\t  "}\n'"#);
    let empty = fake.run(&["voice", "--json"]);
    assert_eq!(empty.code, 1, "stdout={}", empty.stdout);
    assert_eq!(empty.stderr.trim(), "No speech detected.");
    assert!(empty.stdout.is_empty(), "stdout={}", empty.stdout);
    let remaining: Vec<_> = std::fs::read_dir(&tmp_dir).unwrap().collect();
    assert!(remaining.is_empty(), "expected temp WAV cleanup on error, found: {remaining:?}");
}

#[test]
fn voice_missing_recorder_returns_plain_error() {
    let fake = Fake::down();
    let mut cmd = fake.command(&["voice", "--json"]);
    // Empty bin-only PATH ensures no real pw-record/parecord/arecord is visible.
    cmd.env("PATH", fake.dir.path().join("bin"));
    let run = Run::from(cmd.stdin(Stdio::null()).output().unwrap());
    assert_eq!(run.code, 1, "stdout={}", run.stdout);
    assert!(run.stdout.is_empty(), "stdout={}", run.stdout);
    assert!(
        run.stderr.contains("pw-record") && run.stderr.contains("parecord") && run.stderr.contains("arecord"),
        "stderr={}",
        run.stderr
    );
}

#[test]
fn voice_sigterm_stops_recorder_with_sigint_and_transcribes() {
    let fake = Fake::down();
    let ready = fake.dir.path().join("recorder-ready");

    // Stub `pw-record`: write a ready marker, wait until SIGINT arrives, then flush WAV and exit.
    fake.stub(
        "pw-record",
        &format!(
            r#"wav=""
for arg in "$@"; do wav="$arg"; done
trap 'printf "RIFFflushed" > "$wav"; printf "got-sigint\n" >> "$STUB_LOG"; exit 0' INT
printf 'ready\n' > "{}"
while true; do
  sleep 1 &
  wait $!
done
"#,
            ready.display()
        ),
    );
    fake.stub(
        "superwhisper",
        r#"if [ "$1" = "transcribe" ] && [ "$(cat "$2")" = "RIFFflushed" ]; then
  printf '{"transcript":"stopped cleanly by signal"}\n'
else
  exit 1
fi"#,
    );

    let child = fake
        .command(&["voice", "--max-secs", "30", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait for the stubbed recorder to be live and trapping SIGINT.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !ready.exists() {
        assert!(std::time::Instant::now() < deadline, "stub pw-record never became ready");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Send SIGTERM to `omakai voice` (the same signal the floating capsule Stop click sends).
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "failed to send SIGTERM to omakai voice");

    let run = Run::from(child.wait_with_output().unwrap());
    assert_eq!(run.code, 0, "stderr={}", run.stderr);
    assert_eq!(run.stdout.trim(), r#"{"transcript":"stopped cleanly by signal"}"#);
    assert!(fake.log().contains("got-sigint"), "expected recorder to receive SIGINT, log={}", fake.log());

    // Confirm the temporary WAV file was cleaned up.
    let tmp_dir = fake.dir.path().join("run/tmp");
    let remaining: Vec<_> = std::fs::read_dir(&tmp_dir).unwrap().collect();
    assert!(remaining.is_empty(), "expected temp WAV cleanup after SIGTERM, found: {remaining:?}");
}

#[test]
fn voice_async_poll_waits_past_in_progress_json_until_text_arrives() {
    let fake = Fake::down();
    let count_file = fake.dir.path().join("read-count");

    fake.stub(
        "pw-record",
        r#"wav=""
for arg in "$@"; do wav="$arg"; done
printf 'RIFF\0\0\0\0WAVEfmt ' > "$wav"
"#,
    );
    fake.stub(
        "superwhisper",
        &format!(
            r#"if [ "$1" = "transcribe" ] && [ -s "$2" ]; then
  printf '{{"ok":true,"session_id":9}}\n'
elif [ "$1" = "read" ]; then
  n=0
  [ -f "{0}" ] && n=$(cat "{0}")
  n=$((n + 1))
  printf '%s' "$n" > "{0}"
  if [ "$n" -eq 1 ]; then
    printf '{{"session_id":9,"status":"processing","text":null}}\n'
  elif [ "$n" -eq 2 ]; then
    printf '{{"session_id":9}}\n'
  else
    printf '{{"session_id":9,"text":"  ready after polling  "}}\n'
  fi
else
  exit 1
fi"#,
            count_file.display()
        ),
    );

    let run = fake.run(&["voice", "--json"]);
    assert_eq!(run.code, 0, "stderr={}", run.stderr);
    assert_eq!(run.stdout.trim(), r#"{"transcript":"ready after polling"}"#);
    assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "3");
}

#[test]
fn voice_sigterm_during_stt_cancels_immediately_kills_child_and_cleans_wav() {
    let fake = Fake::down();
    let stt_ready = fake.dir.path().join("stt-ready");
    let stt_pid_file = fake.dir.path().join("stt-pid");

    fake.stub(
        "pw-record",
        r#"wav=""
for arg in "$@"; do wav="$arg"; done
printf 'RIFF\0\0\0\0WAVEfmt ' > "$wav"
"#,
    );
    // Stub `superwhisper` that sleeps for 30s so a swallowed SIGTERM would hang for 30s.
    fake.stub(
        "superwhisper",
        &format!(
            r#"printf '%s\n' "$$" > "{0}"
printf 'ready\n' > "{1}"
exec sleep 30
"#,
            stt_pid_file.display(),
            stt_ready.display()
        ),
    );

    let child = fake
        .command(&["voice", "--max-secs", "30", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait until `superwhisper` is running.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !stt_ready.exists() {
        assert!(std::time::Instant::now() < deadline, "stub superwhisper never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let sent_at = std::time::Instant::now();
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "failed to send SIGTERM during STT");

    let run = Run::from(child.wait_with_output().unwrap());
    let elapsed = sent_at.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "SIGTERM during STT must cancel immediately, took {elapsed:?}"
    );
    assert_ne!(run.code, 0, "expected non-zero exit when cancelled during STT");
    assert!(run.stderr.contains("cancelled"), "stderr={}", run.stderr);

    // Spawned `superwhisper` child must be dead (not left running for 30s).
    let stt_pid = std::fs::read_to_string(&stt_pid_file).unwrap().trim().to_string();
    let alive = Command::new("kill").args(["-0", &stt_pid]).status().unwrap().success();
    assert!(!alive, "expected superwhisper child pid {stt_pid} to be killed on cancel");

    // Temp 0600 WAV file must be removed on unwind.
    let tmp_dir = fake.dir.path().join("run/tmp");
    let remaining: Vec<_> = std::fs::read_dir(&tmp_dir).unwrap().collect();
    assert!(remaining.is_empty(), "expected temp WAV cleanup after STT cancel, found: {remaining:?}");
}

#[test]
fn unattended_ask_exits_3_when_calls_are_refused_and_0_on_pretend_or_interactive() {
    // 1. Unattended run with refused_calls > 0 exits 3 (both plain and --json).
    let fake = Fake::start(|r| {
        vec![
            ev(r.id, Event::Session { session: "s1".into() }),
            ev(r.id, Event::TextDelta { text: "Could not run.".into() }),
            ok(
                r.id,
                Reply::Turn {
                    session: "s1".into(),
                    text: "Could not run.".into(),
                    stopped: StopReason::Done,
                    refused_calls: 2,
                    failed_calls: 0,
                },
            ),
        ]
    });
    let plain = fake.run(&["ask", "--unattended", "tidy downloads"]);
    assert_eq!(plain.code, 3, "stderr={}", plain.stderr);
    assert!(plain.stderr.contains("2 tool calls were refused"), "stderr={}", plain.stderr);
    assert!(plain.stderr.contains("omakai audit"), "stderr={}", plain.stderr);

    let json = fake.run(&["ask", "--unattended", "--json", "tidy downloads"]);
    assert_eq!(json.code, 3, "stderr={}", json.stderr);
    assert!(json.stderr.contains("2 tool calls were refused"), "stderr={}", json.stderr);
    let last_line = json.stdout.lines().last().unwrap();
    let v: serde_json::Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(v["type"], "turn");
    assert_eq!(v["refused_calls"], 2);

    // 2. Unattended --pretend (benchmark mode) does NOT fail with exit 3.
    let pretend = fake.run(&["ask", "--unattended", "--pretend", "tidy downloads"]);
    assert_eq!(pretend.code, 0, "stderr={}", pretend.stderr);

    // 3. Interactive ask with refused_calls > 0 still exits 0 when Done.
    let interactive = fake.run(&["ask", "tidy downloads"]);
    assert_eq!(interactive.code, 0, "stderr={}", interactive.stderr);
}

#[test]
fn trigger_run_treats_refused_calls_count_as_failure_for_notify_on_failure() {
    let fake = Fake::start(|r| match &r.call {
        Call::Prompt(_) => vec![ok(
            r.id,
            Reply::Turn {
                session: "s1".into(),
                text: "I could not delete that.".into(),
                stopped: StopReason::Done,
                refused_calls: 1,
                failed_calls: 0,
            },
        )],
        _ => vec![ok(r.id, Reply::Ok)],
    });
    fake.stub("notify-send", "printf 'NOTIFY %s\\n' \"$*\" >> \"$STUB_LOG\"");

    let add = run_trigger(&fake, &["add", "strict-job", "--every", "1h", "--prompt", "delete things", "--yes"]);
    assert_eq!(add.code, 0, "{}", add.stderr);
    let run = run_trigger(&fake, &["run", "strict-job"]);
    assert_eq!(run.code, 1, "refused trigger run must fail: stdout={} stderr={}", run.stdout, run.stderr);
    assert!(run.stderr.contains("not approved"), "stderr={}", run.stderr);
}

#[test]
fn audit_command_renders_table_and_json_lines() {
    use omakai_proto::AuditEntry;

    let entry = AuditEntry {
        id: 1,
        session_id: "s42".into(),
        seq: 3,
        call_id: "c1".into(),
        tool: "shell".into(),
        args_sha256: "0123456789abcdef".repeat(4),
        risk: "ask".into(),
        decided_by: "auto_judge_allow".into(),
        judge_prob: Some(0.95),
        tainted: false,
        outcome: "ok".into(),
        duration_ms: 18,
        created_at: 1_700_000_000,
    };
    let returned = entry.clone();
    let fake = Fake::start(move |r| match &r.call {
        Call::Audit { session, limit } => {
            assert_eq!(limit, &Some(10));
            let entries = match session.as_deref() {
                Some("missing") => vec![],
                _ => vec![returned.clone()],
            };
            vec![ok(r.id, Reply::Audit { entries })]
        }
        _ => vec![ok(r.id, Reply::Ok)],
    });

    let plain = fake.run(&["audit", "s42", "--limit", "10"]);
    assert_eq!(plain.code, 0, "stderr={}", plain.stderr);
    assert!(plain.stdout.contains("TIME") && plain.stdout.contains("DECIDED"), "{}", plain.stdout);
    assert!(plain.stdout.contains("s42") && plain.stdout.contains("auto_judge_allow (0.95)") && plain.stdout.contains("0123456789ab"), "{}", plain.stdout);

    let json = fake.run(&["audit", "s42", "--limit", "10", "--json"]);
    assert_eq!(json.code, 0, "stderr={}", json.stderr);
    let parsed: AuditEntry = serde_json::from_str(json.stdout.trim()).unwrap();
    assert_eq!(parsed, entry);

    let empty = fake.run(&["audit", "missing", "--limit", "10"]);
    assert_eq!(empty.code, 0, "stderr={}", empty.stderr);
    assert!(empty.stdout.contains("No audit entries for session missing."), "{}", empty.stdout);
}
