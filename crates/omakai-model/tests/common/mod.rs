//! Test helpers: a scripted HTTP server and a stub `keystone`.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub enum Step {
    Send(String),
    Bytes(Vec<u8>),
    Sleep(u64),
    /// Keep the connection open and send nothing more.
    Hang,
}

pub struct Resp {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub steps: Vec<Step>,
    /// Close the connection after reading the request without sending any HTTP status line.
    pub drop_before_headers: bool,
}

impl Resp {
    /// A 200 SSE response, one write per chunk.
    pub fn sse(chunks: &[&str]) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: chunks.iter().map(|c| Step::Send(c.to_string())).collect(),
            drop_before_headers: false,
        }
    }
    pub fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: vec![],
            steps: vec![Step::Send(body.to_string())],
            drop_before_headers: false,
        }
    }
    /// Close the socket immediately after reading the request, before writing HTTP headers.
    pub fn drop_connection() -> Self {
        Self { status: 0, content_type: "", headers: vec![], steps: vec![], drop_before_headers: true }
    }
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

pub struct Fake {
    /// `http://127.0.0.1:<port>/v1`
    pub url: String,
    /// Bodies of the requests received, in order.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// Header blocks of the requests received, lower-cased.
    pub headers: Arc<Mutex<Vec<String>>>,
}

/// Serve scripted responses: connection N gets response N; the last one repeats.
pub async fn serve(resps: Vec<Resp>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let headers = Arc::new(Mutex::new(Vec::new()));
    let (reqs, heads) = (requests.clone(), headers.clone());
    let resps = Arc::new(resps);
    tokio::spawn(async move {
        let mut n = 0usize;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let idx = n.min(resps.len() - 1);
            n += 1;
            let (reqs, heads, resps) = (reqs.clone(), heads.clone(), resps.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let (head_end, len) = loop {
                    let Ok(k) = sock.read(&mut tmp).await else { return };
                    if k == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..k]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let Ok(k) = sock.read(&mut tmp).await else { return };
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..k]);
                }
                heads.lock().unwrap().push(String::from_utf8_lossy(&buf[..head_end]).to_lowercase());
                reqs.lock().unwrap().push(String::from_utf8_lossy(&buf[head_end..]).to_string());
                let r = &resps[idx];
                if r.drop_before_headers {
                    let _ = sock.shutdown().await;
                    return;
                }
                let mut head = format!("HTTP/1.1 {} X\r\nContent-Type: {}\r\nConnection: close\r\n", r.status, r.content_type);
                for (name, value) in &r.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                if sock.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for step in &r.steps {
                    match step {
                        Step::Send(s) => {
                            if sock.write_all(s.as_bytes()).await.is_err() {
                                return;
                            }
                            let _ = sock.flush().await;
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        Step::Bytes(b) => {
                            if sock.write_all(b).await.is_err() {
                                return;
                            }
                            let _ = sock.flush().await;
                            tokio::time::sleep(Duration::from_millis(30)).await;
                        }
                        Step::Sleep(ms) => tokio::time::sleep(Duration::from_millis(*ms)).await,
                        Step::Hang => tokio::time::sleep(Duration::from_secs(3600)).await,
                    }
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    Fake { url, requests, headers }
}

/// One SSE `data:` line for a content delta.
pub fn text_chunk(text: &str) -> String {
    format!("data: {}\n\n", serde_json::json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}))
}

/// A complete SSE stream in which the model calls `name` with `args`.
pub fn tool_call_stream(name: &str, args: &str) -> Vec<String> {
    vec![
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args}}]},"finish_reason":null}]})
        ),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ]
}

pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// A stub `keystone` in its own directory. It appends its arguments to `log` and is
/// steered by files next to it:
/// - `list.json`: printed by `list deployments`. A deployment that was stopped is shown
///   as `stopped` from then on (for lists written by `set_deployments`), until it is
///   started again or the list is replaced.
/// - `stop-polls-<name>`: after `stop deployment <name>`, that many more `list
///   deployments` still show it as it was: Keystone accepts a stop before the model is gone
/// - `unavailable`: every command fails with `management_unavailable`
/// - `retained-once-<name>`: the next `start deployment <name>` fails with `runtime_retained`
/// - `start-exit-<name>`: `start deployment <name>` exits with the code in the file
/// - `engine-exists`: `engine add` fails saying the engine already exists
/// - `start-sleeps-<name>`: `start deployment <name>` first sleeps the seconds in the file
/// - `start-says-<name>`: `start deployment <name>` fails saying what is in the file
/// - `deploy-says`: `deploy model` fails saying what is in the file
/// - `engines.json`: printed by `list engines`; without it that command fails, as on a
///   Keystone that cannot list its engines
pub struct Stub {
    pub dir: tempfile::TempDir,
}

const STUB: &str = r#"#!/bin/bash
dir="$(cd "$(dirname "$0")" && pwd)"
echo "$*" >> "$dir/log"
if [ -f "$dir/unavailable" ]; then
  echo '{"error":{"code":"management_unavailable","message":"no server role is running"}}' >&2
  exit 3
fi
case "$1 $2" in
  "list deployments")
    out="$(cat "$dir/list.json")"
    for f in "$dir"/lingers-*; do
      [ -e "$f" ] || continue
      left="$(cat "$f")"
      if [ "$left" -le 0 ]; then rm "$f"; touch "$dir/stopped-${f##*/lingers-}"; else echo $((left - 1)) > "$f"; fi
    done
    for f in "$dir"/stopped-*; do
      [ -e "$f" ] || continue
      n="${f##*/stopped-}"
      out="$(printf '%s' "$out" | sed -E "s/\"name\":\"$n\",\"observed_state\":\"[a-z]*\",\"ready_instances\":[0-9]+/\"name\":\"$n\",\"observed_state\":\"stopped\",\"ready_instances\":0/")"
    done
    printf '%s\n' "$out"
    ;;
  "list engines")
    if [ -f "$dir/engines.json" ]; then cat "$dir/engines.json"; else echo 'error: unknown resource' >&2; exit 2; fi
    ;;
  "stop deployment")
    if [ -f "$dir/stop-polls-$3" ]; then cp "$dir/stop-polls-$3" "$dir/lingers-$3"; else touch "$dir/stopped-$3"; fi
    ;;
  "start deployment")
    if [ -f "$dir/retained-once-$3" ]; then
      rm "$dir/retained-once-$3"
      echo 'error: runtime_retained: the previous runtime is still held' >&2
      exit 1
    fi
    if [ -f "$dir/start-sleeps-$3" ]; then sleep "$(cat "$dir/start-sleeps-$3")"; fi
    if [ -f "$dir/start-says-$3" ]; then
      cat "$dir/start-says-$3" >&2
      exit 1
    fi
    if [ -f "$dir/start-exit-$3" ]; then
      echo "start failed" >&2
      exit "$(cat "$dir/start-exit-$3")"
    fi
    rm -f "$dir/stopped-$3"
    ;;
  "deploy model")
    if [ -f "$dir/deploy-says" ]; then
      cat "$dir/deploy-says" >&2
      exit 24
    fi
    ;;
  "engine add")
    if [ -f "$dir/engine-exists" ]; then
      echo 'error: engine already exists' >&2
      exit 1
    fi
    ;;
esac
exit 0
"#;

impl Stub {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keystone");
        omakai_testkit::write_executable(&path, STUB);
        let stub = Self { dir };
        stub.set_list(&std::fs::read_to_string(format!("{FIXTURES}/keystone-list-deployments.json")).unwrap());
        stub
    }
    pub fn binary(&self) -> String {
        self.dir.path().join("keystone").to_string_lossy().to_string()
    }
    pub fn set_list(&self, json: &str) {
        for entry in std::fs::read_dir(self.dir.path()).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("stopped-") || name.starts_with("lingers-") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        std::fs::write(self.dir.path().join("list.json"), json).unwrap();
    }
    /// `list.json` with the given `(name, observed_state, ready_instances, context)` rows.
    pub fn set_deployments(&self, rows: &[(&str, &str, u32, u32)]) {
        let v: Vec<_> = rows
            .iter()
            .map(|(n, s, r, c)| serde_json::json!({"name": n, "observed_state": s, "ready_instances": r, "context": {"tokens": c}}))
            .collect();
        self.set_list(&serde_json::to_string(&v).unwrap());
    }
    pub fn flag(&self, name: &str, content: &str) {
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }
    pub fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default().lines().map(str::to_string).collect()
    }
    /// The log without the `list` calls: what Keystone was told to do.
    pub fn acts(&self) -> Vec<String> {
        self.log().into_iter().filter(|l| !l.starts_with("list ")).collect()
    }
    /// The engine profiles `list engines` reports.
    pub fn set_engines(&self, profiles: &[&str]) {
        let rows: Vec<_> = profiles.iter().map(|p| serde_json::json!({"profile": p, "host": "this-machine", "custom": false})).collect();
        self.flag("engines.json", &serde_json::json!({"engines": rows}).to_string());
    }
}

/// A stub `omarchy-models` in its own directory. It appends its arguments to `log`.
/// `status --json` prints the models given to [`OmarchyStub::set_models`]; `start` and
/// `stop` change a model's unit, unless a flag file says otherwise:
/// - `start-fails-<recipe>`: `start <recipe>` exits 1
/// - `stop-lingers-<recipe>`: `stop <recipe>` is accepted but the model stays active
/// - `use <recipe>` sets the model up, serving at the URL in `use-endpoint`, unless
///   `use-fails-<recipe>` exists
/// - `list.json`: printed by `list --json` (default `[]`)
pub struct OmarchyStub {
    pub dir: tempfile::TempDir,
}

const OMARCHY_STUB: &str = r#"#!/bin/bash
dir="$(cd "$(dirname "$0")" && pwd)"
echo "$*" >> "$dir/log"
case "$1" in
  status)
    printf '{"models":{'
    sep=""
    while IFS='|' read -r recipe kind endpoint ctx unit sub; do
      [ -f "$dir/unit-$recipe" ] && IFS='|' read -r unit sub < "$dir/unit-$recipe"
      printf '%s"%s":{"recipe":"%s","name":"Nice %s","vendor":"acme","kind":"%s","unit":"%s","sub_state":"%s","endpoint":"%s","ctx":%s,"fits":true}' \
        "$sep" "$recipe" "$recipe" "$recipe" "$kind" "$unit" "$sub" "$endpoint" "$ctx"
      sep=","
    done < "$dir/models"
    printf '},"last":"","best":"","ram_total_gib":64.0}\n'
    ;;
  list) if [ -f "$dir/list.json" ]; then cat "$dir/list.json"; else echo '[]'; fi ;;
  start)
    if [ -f "$dir/start-fails-$2" ]; then echo "Error: $2 could not load" >&2; exit 1; fi
    echo 'active|running' > "$dir/unit-$2"
    ;;
  use)
    echo "Pulling the runtime image"
    echo "Downloading weights 2/2"
    if [ -f "$dir/use-fails-$2" ]; then echo "Error: Couldn't install podman crun" >&2; exit 1; fi
    echo "$2|text|$(cat "$dir/use-endpoint")|4096|active|running" >> "$dir/models"
    ;;
  stop)
    [ -f "$dir/stop-lingers-$2" ] || echo 'inactive|dead' > "$dir/unit-$2"
    ;;
esac
exit 0
"#;

impl OmarchyStub {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omarchy-models");
        omakai_testkit::write_executable(&path, OMARCHY_STUB);
        let stub = Self { dir };
        stub.set_models(&[]);
        stub
    }
    pub fn binary(&self) -> String {
        self.dir.path().join("omarchy-models").to_string_lossy().to_string()
    }
    /// `(recipe, kind, endpoint, ctx, unit, sub_state)` rows.
    pub fn set_models(&self, rows: &[(&str, &str, &str, u32, &str, &str)]) {
        let text: String = rows.iter().map(|(r, k, e, c, u, s)| format!("{r}|{k}|{e}|{c}|{u}|{s}\n")).collect();
        std::fs::write(self.dir.path().join("models"), text).unwrap();
    }
    pub fn flag(&self, name: &str, content: &str) {
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }
    pub fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default().lines().map(str::to_string).collect()
    }
    /// The log without the `status` and `list` calls.
    pub fn acts(&self) -> Vec<String> {
        self.log().into_iter().filter(|l| !l.starts_with("status") && !l.starts_with("list")).collect()
    }
}

/// Copy a fixture recipe directory into `root/<dirname>`.
pub fn install_recipe(fixture: &str, root: &Path) -> PathBuf {
    let dest = root.join(fixture);
    std::fs::create_dir_all(&dest).unwrap();
    for entry in std::fs::read_dir(format!("{FIXTURES}/{fixture}")).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dest.join(entry.file_name())).unwrap();
    }
    dest
}
