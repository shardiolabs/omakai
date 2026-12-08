use crate::hub::Hub;
use anyhow::{Context, Result};
use omakai_agent::Agent;
use omakai_core::{CancellationToken, Config, ModelManager, SkillSource, SwitchProgress};
use omakai_mcp::McpHost;
use omakai_proto::{Call, ErrorBody, Event, Frame, Reply, Request, SkillInfo};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore, mpsc};

/// Maximum JSON request line length accepted over the unix socket (4 MiB).
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum concurrent in-flight requests per client connection.
const MAX_INFLIGHT_PER_CONN: usize = 32;

pub struct Parts {
    pub config: Config,
    pub hub: Arc<Hub>,
    pub agent: Arc<Agent>,
    pub models: Arc<dyn ModelManager>,
    pub mcp: Arc<McpHost>,
    pub skills: Arc<dyn SkillSource>,
    pub keeper: Arc<crate::keeper::Keeper>,
}

pub struct Daemon {
    parts: Parts,
    /// Cancel tokens of running turns, by session.
    turns: Mutex<HashMap<String, CancellationToken>>,
    shutdown: Notify,
    shutdown_token: CancellationToken,
    /// Set once, right after the daemon exists: the channels call back into it.
    channels: std::sync::OnceLock<Arc<omakai_channels::Manager>>,
}

/// The daemon as a channel sees it: a message is a turn like any other client's.
/// Holds a `Weak` reference so `Daemon -> Manager -> ChannelHost` does not form a leak cycle.
struct ChannelHost(Weak<Daemon>);

#[async_trait::async_trait]
impl omakai_channels::Host for ChannelHost {
    async fn prompt(&self, params: omakai_proto::PromptParams, events: mpsc::Sender<Event>, cancel: CancellationToken) -> Result<Reply, String> {
        let Some(daemon) = self.0.upgrade() else {
            return Err("Omakai is shutting down.".into());
        };
        let (out, mut frames) = mpsc::channel::<Frame>(256);
        let forward = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                if let Frame::Event { event, .. } = frame {
                    let _ = events.send(event).await;
                }
            }
        });
        let result = daemon.prompt(0, params, &out, cancel).await;
        drop(out);
        let _ = forward.await;
        result.map_err(|f| f.message)
    }

    fn answer(&self, approval_id: &str, decision: omakai_proto::Decision) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.hub.resolve(approval_id, decision))
    }
}

/// An error the client can act on: a stable code and a sentence.
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Self::new("internal", format!("{e:#}"))
    }
}

impl Daemon {
    pub fn new(parts: Parts) -> Arc<Self> {
        let daemon = Arc::new(Self {
            parts,
            turns: Mutex::new(HashMap::new()),
            shutdown: Notify::new(),
            shutdown_token: CancellationToken::new(),
            channels: std::sync::OnceLock::new(),
        });
        let _ = daemon.channels.set(omakai_channels::Manager::new(Arc::new(ChannelHost(Arc::downgrade(&daemon)))));
        daemon
    }

    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// Start the channels in `~/.config/omakai/channels`. Needs the tokio runtime.
    pub fn start_channels(&self) {
        if let Some(channels) = self.channels.get() {
            channels.reload();
        }
    }

    /// Listen on `socket` until `Shutdown` is called or SIGTERM/SIGINT arrives.
    pub async fn serve(self: &Arc<Self>, socket: &Path) -> Result<()> {
        let (listener, _lock) = bind(socket).await?;
        tracing::info!(socket = %socket.display(), "omakaid listening");
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.context("accept failed")?;
                    let daemon = self.clone();
                    tokio::spawn(async move { daemon.connection(stream).await });
                }
                _ = self.shutdown.notified() => break,
                _ = term.recv() => break,
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        self.shutdown_token.cancel();
        for token in self.turns.lock().unwrap_or_else(|p| p.into_inner()).values() {
            token.cancel();
        }
        if let Some(channels) = self.channels.get() {
            channels.stop();
        }
        // Brief grace so a `Call::Shutdown` reply flushes to its client before exit.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = std::fs::remove_file(socket);
        tracing::info!("omakaid stopped");
        Ok(())
    }

    async fn connection(self: Arc<Self>, stream: UnixStream) {
        let (read, mut write) = stream.into_split();
        let (out, mut frames) = mpsc::channel::<Frame>(256);
        let writer = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                if write.write_all(omakai_proto::encode(&frame).as_bytes()).await.is_err() {
                    break;
                }
            }
        });

        // Turns started on this connection stop when it closes or the daemon shuts down.
        let closed = self.shutdown_token.child_token();
        let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_PER_CONN));
        let mut reader = BufReader::new(read);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match read_bounded_line(&mut reader, &mut raw, MAX_LINE_BYTES).await {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => {
                    let error = ErrorBody {
                        code: "bad_request".into(),
                        message: format!("request exceeds the {MAX_LINE_BYTES}-byte limit"),
                    };
                    let _ = out.send(Frame::Error { id: 0, error }).await;
                    break;
                }
                Ok(LineRead::Line) => {}
                Err(_) => break,
            }
            let Ok(line) = std::str::from_utf8(&raw) else {
                let error = ErrorBody { code: "bad_request".into(), message: "request is not valid UTF-8".into() };
                let _ = out.send(Frame::Error { id: 0, error }).await;
                continue;
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(line) {
                Ok(request) => {
                    let Ok(permit) = inflight.clone().acquire_owned().await else { break };
                    let daemon = self.clone();
                    let out = out.clone();
                    let closed = closed.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let id = request.id;
                        let frame = match daemon.handle(request, &out, closed).await {
                            Ok(result) => Frame::Result { id, result },
                            Err(f) => Frame::Error { id, error: ErrorBody { code: f.code.into(), message: f.message } },
                        };
                        let _ = out.send(frame).await;
                    });
                }
                Err(e) => {
                    let id = serde_json::from_str::<serde_json::Value>(line).ok().and_then(|v| v["id"].as_u64()).unwrap_or(0);
                    let error = ErrorBody { code: "bad_request".into(), message: format!("cannot parse request: {e}") };
                    let _ = out.send(Frame::Error { id, error }).await;
                }
            }
        }
        closed.cancel();
        drop(out);
        let _ = writer.await;
    }

    async fn handle(self: &Arc<Self>, request: Request, out: &mpsc::Sender<Frame>, closed: CancellationToken) -> Result<Reply, Failure> {
        let id = request.id;
        let p = &self.parts;
        match request.call {
            Call::Status => Ok(Reply::Status { status: p.hub.status(p.models.as_ref()).await }),

            Call::Subscribe => {
                let mut changes = p.hub.subscribe();
                let mut last = None;
                loop {
                    let status = p.hub.status(p.models.as_ref()).await;
                    if last.as_ref() != Some(&status) {
                        if out.send(Frame::Event { id, event: Event::Status { status: status.clone() } }).await.is_err() {
                            break;
                        }
                        last = Some(status);
                    }
                    tokio::select! {
                        changed = changes.changed() => if changed.is_err() { break },
                        // The model can stop or start outside the daemon; poll it slowly.
                        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                        _ = closed.cancelled() => break,
                    }
                }
                Ok(Reply::Ok)
            }

            Call::Prompt(mut params) => {
                // `tool:<name>` wildcards are only honored when the daemon explicitly opted
                // in (the benchmark sandbox), so arbitrary socket clients cannot bypass approvals.
                if let Some(unattended) = &mut params.unattended
                    && !allow_tool_wildcard()
                {
                    unattended.allow.retain(|p| !p.trim().starts_with("tool:"));
                }
                self.prompt(id, params, out, closed).await
            }

            Call::Approve { approval_id, decision } => {
                if p.hub.resolve(&approval_id, decision) {
                    Ok(Reply::Ok)
                } else {
                    Err(Failure::new("not_found", format!("No pending approval {approval_id}. It may have timed out or been answered already.")))
                }
            }

            Call::Prime { session } => {
                // A question is coming: load a sleeping model now, then read ahead.
                let (keeper, hub, agent) = (p.keeper.clone(), p.hub.clone(), p.agent.clone());
                tokio::spawn(async move {
                    match keeper.ensure_awake(false, None).await {
                        Ok(true) => crate::prime(agent, hub, session, std::time::Duration::ZERO).await,
                        Ok(false) => {}
                        Err(e) => tracing::warn!("could not load the model ahead of a question: {e:#}"),
                    }
                });
                Ok(Reply::Ok)
            }
            Call::Cancel { session } => {
                let token = self.turns.lock().unwrap_or_else(|p| p.into_inner()).get(&session).cloned();
                match token {
                    Some(token) => {
                        token.cancel();
                        Ok(Reply::Ok)
                    }
                    None => Err(Failure::new("not_found", format!("Session {session} has no running turn."))),
                }
            }

            Call::SessionsList { limit } => Ok(Reply::Sessions { sessions: p.agent.sessions(limit)? }),
            Call::SessionGet { session } => Ok(p.agent.transcript(&session)?),

            Call::ModelList => Ok(Reply::Models { models: p.models.list().await? }),
            Call::ModelUse { name } => {
                let (tx, mut progress) = mpsc::channel::<SwitchProgress>(16);
                let forward = {
                    let out = out.clone();
                    tokio::spawn(async move {
                        while let Some(step) = progress.recv().await {
                            let event = Event::Progress { stage: step.stage, message: step.message };
                            let _ = out.send(Frame::Event { id, event }).await;
                        }
                    })
                };
                let result = p.keeper.use_recipe(&name, tx).await;
                let _ = forward.await;
                p.hub.touch();
                if result.is_ok() {
                    // In the background: a question asked meanwhile waits behind it and then finds the prompt read.
                    tokio::spawn(crate::prime(p.agent.clone(), p.hub.clone(), None, std::time::Duration::ZERO));
                }
                Ok(Reply::Model { model: result.map_err(|e| Failure::new("model_switch_failed", format!("{e:#}")))? })
            }
            Call::Yolo { on } => {
                p.hub.set_yolo(on).map_err(|e| Failure::new("internal", format!("cannot remember the yolo setting: {e}")))?;
                Ok(Reply::Status { status: p.hub.status(p.models.as_ref()).await })
            }
            Call::ModelKeep { mode } => {
                p.keeper.set_mode(mode).await?;
                Ok(Reply::Status { status: p.hub.status(p.models.as_ref()).await })
            }
            Call::ModelStop => {
                p.keeper.stop().await?;
                p.hub.touch();
                Ok(Reply::Ok)
            }
            Call::ModelAdd { source } => {
                p.models.add(&source).await?;
                Ok(Reply::Models { models: p.models.list().await? })
            }
            Call::ModelEndpointAdd(params) => {
                let endpoint = omakai_core::config::EndpointEntry {
                    name: params.name,
                    base_url: params.base_url,
                    model: params.model,
                    api_key_env: params.api_key_env.unwrap_or_default(),
                    api_key_file: params.api_key_file.map(Into::into),
                    context_tokens: params.context_tokens.unwrap_or(omakai_core::config::EndpointEntry::default().context_tokens),
                };
                p.models.add_endpoint(endpoint).await.map_err(|e| Failure::new("bad_request", format!("{e:#}")))?;
                Ok(Reply::Models { models: p.models.list().await? })
            }
            Call::ModelEndpointRemove { name } => {
                p.models.remove_endpoint(&name).await.map_err(|e| Failure::new("not_found", format!("{e:#}")))?;
                p.hub.touch();
                Ok(Reply::Models { models: p.models.list().await? })
            }

            Call::McpList => Ok(Reply::McpServers { servers: p.mcp.list().await }),
            Call::McpAdd(params) => {
                p.mcp.add(params).await?;
                Ok(Reply::McpServers { servers: p.mcp.list().await })
            }
            Call::McpRemove { name } => {
                p.mcp.remove(&name).await?;
                Ok(Reply::McpServers { servers: p.mcp.list().await })
            }
            Call::McpSetEnabled { name, enabled } => {
                p.mcp.set_enabled(&name, enabled).await?;
                Ok(Reply::McpServers { servers: p.mcp.list().await })
            }
            Call::McpLogin { name } => {
                let (tx, mut urls) = mpsc::channel::<String>(1);
                let forward = {
                    let out = out.clone();
                    tokio::spawn(async move {
                        while let Some(url) = urls.recv().await {
                            let _ = out.send(Frame::Event { id, event: Event::AuthUrl { url } }).await;
                        }
                    })
                };
                let result = p.mcp.login(&name, tx).await;
                let _ = forward.await;
                result?;
                Ok(Reply::McpServers { servers: p.mcp.list().await })
            }

            Call::SkillsList => Ok(Reply::Skills {
                skills: p
                    .skills
                    .index()
                    .into_iter()
                    .map(|s| SkillInfo { name: s.name, description: s.description, path: s.path.display().to_string() })
                    .collect(),
            }),

            Call::ChannelsList => Ok(Reply::Channels { channels: self.channels.get().map(|c| c.list()).unwrap_or_default() }),

            Call::Reload => {
                p.skills.reload()?;
                p.mcp.reload().await?;
                self.start_channels();
                p.hub.touch();
                Ok(Reply::Ok)
            }

            Call::Shutdown => {
                self.shutdown.notify_one();
                Ok(Reply::Ok)
            }
        }
    }

    async fn prompt(
        self: &Arc<Self>,
        id: u64,
        params: omakai_proto::PromptParams,
        out: &mpsc::Sender<Frame>,
        closed: CancellationToken,
    ) -> Result<Reply, Failure> {
        let p = &self.parts;
        let _work = p.hub.track_work();
        {
            // Asleep, or stopped: a question is reason enough to load it, and the client sees
            // the steps. Always asked, also with a model running: one that is being put to
            // sleep this moment is waited for and loaded again.
            let (tx, mut progress) = mpsc::channel::<SwitchProgress>(16);
            let forward = {
                let out = out.clone();
                tokio::spawn(async move {
                    while let Some(step) = progress.recv().await {
                        let _ = out.send(Frame::Event { id, event: Event::Progress { stage: step.stage, message: step.message } }).await;
                    }
                })
            };
            let awake = p.keeper.ensure_awake(true, Some(tx)).await;
            let _ = forward.await;
            match awake {
                Ok(true) => {}
                Ok(false) => return Err(Failure::new("model_down", "No model is running. Start one with: omakai model")),
                Err(e) => return Err(Failure::new("model_down", format!("The model could not be loaded: {e:#}"))),
            }
        }
        if closed.is_cancelled() {
            return Err(Failure::new("cancelled", "The client disconnected before the turn started."));
        }
        p.keeper.touch();
        if let Some(session) = &params.session
            && !p.hub.begin(session)
        {
            return Err(Failure::new("busy", format!("Session {session} is already running a turn.")));
        }

        let cancel = closed.child_token();
        let (tx, mut events) = mpsc::channel::<Event>(256);
        // New sessions get their id from the agent: learn it from the first event.
        let mut known = params.session.clone();
        if let Some(session) = &known {
            self.turns.lock().unwrap_or_else(|p| p.into_inner()).insert(session.clone(), cancel.clone());
        }

        let turn = {
            let agent = p.agent.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { agent.run_turn(params, tx, cancel).await })
        };

        while let Some(event) = events.recv().await {
            if let (Event::Session { session }, None) = (&event, &known) {
                p.hub.begin(session);
                self.turns.lock().unwrap_or_else(|p| p.into_inner()).insert(session.clone(), cancel.clone());
                known = Some(session.clone());
            }
            let frame = Frame::Event { id, event };
            // Streaming deltas drop if the client falls behind; control/approval events wait briefly.
            let is_delta = matches!(
                frame,
                Frame::Event { event: Event::TextDelta { .. } | Event::ReasoningDelta { .. }, .. }
            );
            if is_delta {
                let _ = out.try_send(frame);
            } else {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), out.send(frame)).await;
            }
        }

        let result = turn.await;
        if let Some(session) = &known {
            self.turns.lock().unwrap_or_else(|p| p.into_inner()).remove(session);
            p.hub.end(session);
            p.keeper.touch();
            // A follow-up is the likeliest next question: read ahead only after a clean turn.
            if matches!(&result, Ok(Ok(Reply::Turn { stopped: omakai_proto::StopReason::Done, .. }))) {
                tokio::spawn(crate::prime(
                    p.agent.clone(),
                    p.hub.clone(),
                    Some(session.clone()),
                    std::time::Duration::from_millis(400),
                ));
            }
        }
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(Failure::new("turn_failed", format!("{e:#}"))),
            Err(e) => Err(Failure::new("internal", format!("the turn crashed: {e}"))),
        }
    }
}

fn allow_tool_wildcard() -> bool {
    std::env::var_os("OMAKAI_ALLOW_TOOL_WILDCARD").is_some_and(|v| v == "1")
}

enum LineRead {
    Eof,
    Line,
    TooLong,
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead> {
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() { LineRead::Eof } else { LineRead::Line });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + pos > max_bytes {
                reader.consume(pos + 1);
                return Ok(LineRead::TooLong);
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(LineRead::Line);
        }
        if out.len() + buf.len() > max_bytes {
            let n = buf.len();
            reader.consume(n);
            return Ok(LineRead::TooLong);
        }
        out.extend_from_slice(buf);
        let n = buf.len();
        reader.consume(n);
    }
}

/// Bind the socket under an exclusive lockfile: private directory, private socket, and
/// take over a stale file left by a crash without racing another daemon.
async fn bind(socket: &Path) -> Result<(UnixListener, std::fs::File)> {
    let dir = socket.parent().context("socket path has no parent directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let lock_path = dir.join("omakaid.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("cannot open {}", lock_path.display()))?;
    if lock_file.try_lock().is_err() {
        anyhow::bail!("omakaid is already running on {}", socket.display());
    }
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            anyhow::bail!("omakaid is already running on {}", socket.display());
        }
        std::fs::remove_file(socket).with_context(|| format!("cannot remove stale socket {}", socket.display()))?;
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock_file))
}
