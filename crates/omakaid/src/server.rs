use crate::hub::Hub;
use anyhow::{Context, Result};
use omakai_agent::{Agent, Origin, Steer};
use omakai_core::{CancellationToken, Config, ModelManager, SkillSource, SwitchProgress};
use omakai_mcp::McpHost;
use omakai_proto::{Call, ErrorBody, Event, Frame, Reply, Request};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc};

/// How long one frame may wait to be written to a client that is not reading (a chat
/// suspended with ctrl-z, `omakai ask` piped to a pager nobody scrolls). After that the
/// client counts as gone: its turns are cancelled as for a closed connection, so a turn
/// cannot sit on the model while channels and triggers wait behind it.
const CLIENT_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Write frames to a client until the channel closes or the client is gone. A client
/// that takes longer than `stall` to accept one frame is treated as disconnected:
/// `gone` is cancelled and the receiver is dropped, so every later send to this client
/// fails at once and nothing waits on it again. No frame is dropped for a client that
/// reads, however slowly: approvals, tool events and the final reply all arrive.
async fn write_frames<W: tokio::io::AsyncWrite + Unpin>(
    mut frames: mpsc::Receiver<Frame>,
    mut write: W,
    stall: std::time::Duration,
    gone: CancellationToken,
) {
    while let Some(frame) = frames.recv().await {
        match tokio::time::timeout(stall, write.write_all(omakai_proto::encode(&frame).as_bytes())).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break,
            Err(_) => {
                tracing::warn!("a client did not read for {} s; treating it as disconnected", stall.as_secs());
                break;
            }
        }
    }
    gone.cancel();
}

pub struct Parts {
    pub config: Config,
    pub hub: Arc<Hub>,
    pub agent: Arc<Agent>,
    pub models: Arc<dyn ModelManager>,
    pub mcp: Arc<McpHost>,
    pub browser: Arc<omakai_browser::BrowserHost>,
    pub computer: Arc<omakai_computer::ComputerHost>,
    pub spaces: Arc<omakai_spaces::Spaces>,
    pub skills: Arc<omakai_skills::Skills>,
    /// The vault the tools use: it holds the secrets given for one session only.
    pub vault: Arc<omakai_vault::Vault>,
    pub keeper: Arc<crate::keeper::Keeper>,
    /// The model switch a turn asked for, run once it has ended.
    pub(crate) switches: Arc<crate::switch::Switches>,
}

pub struct Daemon {
    parts: Parts,
    /// Cancel tokens of running turns, by session.
    turns: Mutex<HashMap<String, CancellationToken>>,
    /// Cancel tokens of every in-flight `prompt` call (even before session assignment or while waking a model).
    active_turns: Mutex<HashMap<u64, CancellationToken>>,
    next_turn_id: std::sync::atomic::AtomicU64,
    shutdown: Notify,
    shutdown_token: CancellationToken,
    /// Set once, right after the daemon exists: the channels call back into it.
    channels: std::sync::OnceLock<Arc<omakai_channels::Manager>>,
    /// Cached TTS HTTP client (built lazily with async key-file read and tilde expansion).
    tts: tokio::sync::OnceCell<Option<omakai_model::TtsClient>>,
}

/// The daemon as a channel sees it: a message is a turn like any other client's.
/// Holds a `Weak` reference so `Daemon -> Manager -> ChannelHost` does not form a leak cycle.
struct ChannelHost(Weak<Daemon>);

#[async_trait::async_trait]
impl omakai_channels::Host for ChannelHost {
    async fn prompt(&self, channel: &str, params: omakai_proto::PromptParams, events: mpsc::Sender<Event>, cancel: CancellationToken) -> Result<Reply, String> {
        let Some(daemon) = self.0.upgrade() else {
            return Err("Omakai is shutting down. Check `omakai daemon status` or restart with `omakai daemon restart`.".into());
        };
        let (out, mut frames) = mpsc::channel::<Frame>(256);
        let forward = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                if let Frame::Event { event, .. } = frame
                    && events.send(event).await.is_err()
                {
                    break;
                }
            }
        });
        // Only this call, made inside the daemon by a channel's own loop, names a channel.
        let result = daemon.prompt(0, Origin::Channel(channel.to_string()), params, &out, cancel, false).await;
        drop(out);
        let _ = forward.await;
        result.map_err(|f| f.message)
    }

    fn answer(&self, approval_id: &str, decision: omakai_proto::Decision) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.hub.resolve(approval_id, decision))
    }

    async fn after_turn(&self, _channel: &str, session: &str) -> Option<omakai_channels::AfterTurn> {
        // The daemon is not held while the switch runs: it may be stopping meanwhile.
        let mut outcome = self.0.upgrade()?.parts.switches.take_for_channel(session)?;
        let outcome = loop {
            if let Some(done) = outcome.borrow().clone() {
                break done;
            }
            outcome.changed().await.ok()?;
        };
        Some(match outcome.follow_up_note() {
            Some(note) => {
                self.0.upgrade()?.parts.switches.expect_follow_up(session);
                omakai_channels::AfterTurn::Continue(note)
            }
            None => omakai_channels::AfterTurn::Tell(outcome.told()),
        })
    }

    fn approval_mode(&self) -> omakai_proto::ApprovalMode {
        self.0.upgrade().map_or(omakai_proto::ApprovalMode::Ask, |d| d.parts.hub.approval_mode())
    }

    fn steer(&self, channel: &str, session: &str, text: &str) -> bool {
        // Only a turn this channel started takes its messages: one the desktop runs in the
        // same session has the desktop's approval settings.
        let origin = Origin::Channel(channel.to_string());
        self.0.upgrade().is_some_and(|d| d.parts.agent.steer(session, &origin, text.to_string()) == Steer::Taken)
    }

    fn unsteer(&self, channel: &str, session: &str) -> Vec<String> {
        let origin = Origin::Channel(channel.to_string());
        self.0.upgrade().map(|d| d.parts.agent.unsteer(session, &origin)).unwrap_or_default()
    }

    async fn browser_preview(&self, channel: &str) -> Option<omakai_channels::Preview> {
        let daemon = self.0.upgrade()?;
        let shot = daemon.parts.browser.browser_preview(Some(channel), &daemon.shutdown_token).await?;
        Some(omakai_channels::Preview {
            title: shot.title,
            host: shot.host,
            jpeg: shot.jpeg,
            // The runner asks for the link of its own turn.
            live_url: None,
        })
    }

    fn set_browser_activity(&self, status: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.set_live_activity(status);
        }
    }

    fn browser_turn_started(&self, channel: &str, cancel: CancellationToken, may_control: bool) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.live_turn_started(channel, cancel, may_control);
        }
    }

    fn browser_turn_ended(&self, channel: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.live_turn_ended(channel);
        }
    }

    fn browser_session_ended(&self, channel: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.live_session_ended(channel);
        }
    }

    fn browser_live_url(&self, channel: &str) -> Option<String> {
        self.0.upgrade()?.parts.browser.live_url(channel)
    }

    async fn ensure_browser_live_url(&self, channel: &str, may_control: bool) -> Option<String> {
        let daemon = self.0.upgrade()?;
        daemon.parts.browser.ensure_live_url(channel, may_control).await
    }

    fn browser_live_busy(&self, channel: &str) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.browser.is_live_busy_for(channel))
    }

    fn browser_live_watch_only(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|d| d.parts.browser.share_mode() == omakai_core::config::BrowserShareMode::View)
    }

    fn global_telegram_mini_app_origins(&self) -> Vec<String> {
        omakai_core::Config::load()
            .ok()
            .map(|c| c.channels.telegram.mini_app_origins)
            .or_else(|| self.0.upgrade().map(|d| d.parts.config.channels.telegram.mini_app_origins.clone()))
            .unwrap_or_default()
    }

    fn browser_live_enabled(&self) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.browser.live_browser_share_enabled())
    }

    fn live_public_origin(&self) -> Option<String> {
        self.0.upgrade()?.parts.browser.live_public_origin()
    }

    fn browser_has_live_viewer(&self, channel: &str) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.browser.has_live_viewer(channel))
    }

    fn secret_entry_url(&self, channel: &str, request: &omakai_proto::SecretRequest) -> Option<String> {
        self.0.upgrade()?.parts.browser.secret_entry_url(channel, request)
    }

    fn revoke_secret_url(&self, request_id: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.revoke_secret_url(request_id);
        }
    }

    fn list_spaces(&self) -> Vec<omakai_channels::SpaceSummary> {
        let Some(daemon) = self.0.upgrade() else { return Vec::new() };
        daemon
            .parts
            .spaces
            .list_spaces()
            .unwrap_or_default()
            .into_iter()
            .map(|sp| omakai_channels::SpaceSummary {
                name: sp.name,
                description: sp.description,
                artifacts: sp.artifacts as usize,
            })
            .collect()
    }

    fn list_space_artifacts(&self, space: &str) -> Option<Vec<omakai_channels::ArtifactSummary>> {
        let daemon = self.0.upgrade()?;
        if omakai_spaces::check_slug(space).is_err() {
            return None;
        }
        let detail = daemon.parts.spaces.get_space(space).ok()??;
        Some(
            detail
                .artifacts
                .into_iter()
                .map(|a| omakai_channels::ArtifactSummary {
                    space: a.space,
                    name: a.name,
                    format: a.format,
                    version: a.version,
                })
                .collect(),
        )
    }

    fn artifact_view_url(&self, channel: &str, space: &str, file: Option<&str>) -> Option<String> {
        let daemon = self.0.upgrade()?;
        if omakai_spaces::check_slug(space).is_err() {
            return None;
        }
        daemon.parts.browser.artifact_view_url(channel, space, file)
    }

    fn revoke_artifact_links(&self, channel: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.revoke_artifact_links(channel);
        }
    }

    fn desktop_view_url(&self, channel: &str, may_control: bool) -> Option<String> {
        self.0.upgrade()?.parts.browser.desktop_view_url(channel, may_control)
    }

    fn revoke_desktop_links(&self, channel: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.browser.revoke_desktop_links(channel);
        }
    }

    fn session_ended(&self, session: &str) {
        if let Some(daemon) = self.0.upgrade() {
            daemon.parts.vault.end_session(session);
        }
    }

    fn native_audio(&self) -> bool {
        self.0.upgrade().is_some_and(|d| d.parts.config.voice.native_audio)
    }

    async fn synthesize_voice(&self, text: &str) -> Option<Vec<u8>> {
        let daemon = self.0.upgrade()?;
        let client = daemon.tts_client().await?;
        match client.synthesize_ogg_opus(text).await {
            Ok(ogg) => Some(ogg),
            Err(e) => {
                tracing::warn!("could not synthesize voice reply: {e:#}");
                None
            }
        }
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
            active_turns: Mutex::new(HashMap::new()),
            next_turn_id: std::sync::atomic::AtomicU64::new(1),
            shutdown: Notify::new(),
            shutdown_token: CancellationToken::new(),
            channels: std::sync::OnceLock::new(),
            tts: tokio::sync::OnceCell::new(),
        });
        let _ = daemon.channels.set(omakai_channels::Manager::new(Arc::new(ChannelHost(Arc::downgrade(&daemon)))));
        daemon
    }

    pub(crate) fn voice_tts_config(&self) -> &omakai_core::config::TtsConfig {
        &self.parts.config.voice.tts
    }

    async fn tts_client(&self) -> Option<omakai_model::TtsClient> {
        let cfg = &self.parts.config.voice.tts;
        if !cfg.enabled || !cfg.reply_on_voice {
            return None;
        }
        self.tts
            .get_or_init(|| async {
                match omakai_model::TtsClient::from_config_async(cfg).await {
                    Ok(client) => client,
                    Err(e) => {
                        tracing::warn!("could not configure TTS client: {e:#}");
                        None
                    }
                }
            })
            .await
            .clone()
    }

    /// Immediately halt desktop automation: enter emergency stop, pause `ComputerHost`,
    /// and cancel all active turns across desktop, channels, and triggers.
    pub fn emergency_stop(&self) {
        self.parts.hub.enter_emergency_stop();
        self.parts.computer.pause();
        let session_tokens: Vec<CancellationToken> = self
            .turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for token in session_tokens {
            token.cancel();
        }
        let active_tokens: Vec<CancellationToken> = self
            .active_turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for token in active_tokens {
            token.cancel();
        }
        tracing::info!("desktop emergency stop activated");
    }

    /// Clear desktop emergency stop / viewer takeover pause and resume `ComputerHost`.
    pub fn desktop_resume(&self) {
        self.parts.hub.resume_desktop();
        self.parts.computer.resume();
        tracing::info!("desktop control resumed");
    }

    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    pub fn channels(&self) -> Option<Arc<omakai_channels::Manager>> {
        self.channels.get().cloned()
    }

    /// Start the channels in `~/.config/omakai/channels`. Needs the tokio runtime.
    pub fn start_channels(&self) {
        let global_origins = omakai_core::Config::load()
            .ok()
            .map(|c| c.channels.telegram.mini_app_origins)
            .unwrap_or_else(|| self.parts.config.channels.telegram.mini_app_origins.clone());
        self.parts
            .browser
            .set_extra_blocked_origins(omakai_channels::store::collect_all_mini_app_origins_with(
                &omakai_channels::store::dir(),
                &global_origins,
            ));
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
        let (read, write) = stream.into_split();
        let (out, frames) = mpsc::channel::<Frame>(256);
        // Cancelled when nothing more can be written to this client.
        let gone = CancellationToken::new();
        let writer = tokio::spawn(write_frames(frames, write, CLIENT_STALL_TIMEOUT, gone.clone()));

        // Turns started on this connection stop when it closes or the daemon shuts down.
        let closed = self.shutdown_token.child_token();
        let mut lines = BufReader::new(read).lines();
        loop {
            let line = tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => line,
                    _ => break,
                },
                // A client that stopped reading is not listened to either.
                _ = gone.cancelled() => break,
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(&line) {
                Ok(request) => {
                    let daemon = self.clone();
                    let out = out.clone();
                    let closed = closed.clone();
                    tokio::spawn(async move {
                        let id = request.id;
                        let frame = match daemon.handle(request, &out, closed).await {
                            Ok(result) => Frame::Result { id, result },
                            Err(f) => Frame::Error { id, error: ErrorBody { code: f.code.into(), message: f.message } },
                        };
                        let _ = out.send(frame).await;
                    });
                }
                Err(e) => {
                    let id = serde_json::from_str::<serde_json::Value>(&line).ok().and_then(|v| v["id"].as_u64()).unwrap_or(0);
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
            Call::Status => {
                let mut status = p.hub.status(p.models.as_ref()).await;
                // Not in the status events: it would be worked out again on every change.
                status.fixed_prompt_tokens = Some(p.agent.fixed_prompt_tokens());
                Ok(Reply::Status { status })
            }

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

            Call::Prompt(params) => {
                // A turn from the socket is the desktop's, or a trigger's when it says nobody
                // is there to approve. That flag only restricts the client that sets it, and
                // nothing a client sends can make its session a channel's.
                let origin = if params.unattended.is_some() { Origin::Trigger } else { Origin::Desktop };
                let allow_path_autodetect = matches!(origin, Origin::Desktop);
                self.prompt(id, origin, params, out, closed, allow_path_autodetect).await
            }

            Call::Approve { approval_id, decision } => {
                if p.hub.resolve(&approval_id, decision) {
                    Ok(Reply::Ok)
                } else {
                    Err(Failure::new("not_found", format!("No pending approval {approval_id}. It may have timed out or been answered already.")))
                }
            }

            Call::SecretRespond { request_id, submitted, saved, entry_name, username, ephemeral_secret } => {
                let outcome = if submitted {
                    omakai_core::SecretOutcome::Submitted {
                        entry_name: entry_name.unwrap_or_default(),
                        saved,
                        username,
                        ephemeral_secret,
                    }
                } else {
                    omakai_core::SecretOutcome::Cancelled
                };
                if p.hub.resolve_secret(&request_id, outcome) {
                    p.browser.revoke_secret_url(&request_id);
                    Ok(Reply::Ok)
                } else {
                    Err(Failure::new(
                        "not_found",
                        format!("No pending secret request {request_id}. It may have timed out or been answered already."),
                    ))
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
            Call::EmergencyStop => {
                self.emergency_stop();
                Ok(Reply::Status { status: p.hub.status(p.models.as_ref()).await })
            }
            Call::DesktopResume => {
                self.desktop_resume();
                Ok(Reply::Status { status: p.hub.status(p.models.as_ref()).await })
            }

            // A message from the socket is the desktop's, so it only reaches a turn the
            // desktop started: never a channel's or a trigger's, which run under other rules.
            Call::Steer { session, text } => {
                let text = resolve_voice_text(None, text, None).await?;
                match p.agent.steer(&session, &Origin::Desktop, text) {
                    Steer::Taken => Ok(Reply::Ok),
                    Steer::NoTurn => Err(Failure::new(
                        "not_found",
                        format!("Session {session} has no running turn to add this to. Send it as a new message."),
                    )),
                    Steer::Full => Err(Failure::new(
                        "busy",
                        format!("Session {session} has too many messages waiting for its running turn. Send it again when the turn finishes."),
                    )),
                }
            }

            Call::SessionsList { limit, all } => Ok(Reply::Sessions { sessions: p.agent.sessions(limit, all)? }),
            Call::SessionGet { session } => Ok(p.agent.transcript(&session)?),
            Call::Audit { session, limit } => {
                let limit = limit.unwrap_or(omakai_agent::DEFAULT_AUDIT_LIMIT).min(omakai_agent::MAX_AUDIT_LIMIT);
                Ok(Reply::Audit { entries: p.agent.audit_entries(session.as_deref(), limit)? })
            }

            Call::ModelList => Ok(Reply::Models { models: p.models.list().await? }),
            Call::ModelUse { name, download_ok, engine_ok } => {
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
                let agreed = omakai_core::Agreement { download: download_ok, engine: engine_ok };
                let result = p.keeper.use_recipe(&name, &agreed, tx).await;
                let _ = forward.await;
                p.hub.touch();
                if result.is_ok() {
                    // In the background: a question asked meanwhile waits behind it and then finds the prompt read.
                    tokio::spawn(crate::prime(p.agent.clone(), p.hub.clone(), None, std::time::Duration::ZERO));
                }
                Ok(Reply::Model { model: result.map_err(|e| Failure::new("model_switch_failed", format!("{e:#}")))? })
            }
            Call::Mode { mode } => {
                p.hub.set_mode(mode).map_err(|e| Failure::new("internal", format!("cannot remember the approval mode: {e}")))?;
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
                    ..Default::default()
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
            Call::McpSecretSet { server, key, value } => {
                p.mcp.secret_set(&server, &key, &value).await?;
                Ok(Reply::Ok)
            }
            Call::McpSecretList { server } => {
                let keys = p.mcp.secret_list(&server).await?;
                Ok(Reply::McpSecrets { keys })
            }
            Call::McpSecretClear { server, key } => {
                let removed = p.mcp.secret_clear(&server, &key).await?;
                Ok(Reply::McpSecretCleared { removed })
            }

            Call::SkillsList => Ok(skills_reply(&p.config, p.skills.list_all())),
            Call::SkillShow { name } => {
                refuse_hidden_skill(&p.config, &name)?;
                let skill = p.skills.show(&name).map_err(|e| Failure::new("not_found", format!("{e:#}")))?;
                Ok(Reply::Skill { skill })
            }
            Call::SkillSetEnabled { name, enabled } => {
                refuse_hidden_skill(&p.config, &name)?;
                let skills = p.skills.set_enabled(&name, enabled).map_err(|e| Failure::new("bad_request", format!("{e:#}")))?;
                Ok(skills_reply(&p.config, skills))
            }
            Call::SkillRemove { name } => {
                refuse_hidden_skill(&p.config, &name)?;
                let skills = p.skills.remove(&name).map_err(|e| Failure::new("bad_request", format!("{e:#}")))?;
                Ok(skills_reply(&p.config, skills))
            }
            Call::SkillInstall(params) => {
                let skill = p.skills.install(params).await.map_err(|e| Failure::new("bad_request", format!("{e:#}")))?;
                Ok(Reply::Skill { skill })
            }

            Call::SitesList => Ok(Reply::Sites { sites: p.agent.allowed_sites()? }),
            Call::SiteRemove { site } => {
                if !p.agent.forget_site(site.trim())? {
                    return Err(Failure::new(
                        "not_found",
                        format!("`{}` is not an allowed site. See the allowed ones with: omakai site list", site.trim()),
                    ));
                }
                Ok(Reply::Sites { sites: p.agent.allowed_sites()? })
            }

            Call::ChannelsList => Ok(Reply::Channels { channels: self.channels.get().map(|c| c.list()).unwrap_or_default() }),

            Call::Transcribe(params) => {
                let text = transcribe_params(params).await?;
                Ok(Reply::Transcribed { text })
            }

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

    /// Handle `/mode [ask|auto|bypass]` from web views (`/d/<token>` and `/t/<token>`) without an
    /// LLM round-trip and without editing `config.toml`.
    fn handle_web_mode_command(&self, channel: Option<&str>, may_control: bool, wanted: Option<&str>) -> String {
        if !may_control {
            let ch = channel.unwrap_or("channel");
            return format!(
                "Mode: read-only (every change is refused). Change it on the computer with: omakai channel approvals {ch} ask|auto|bypass|read-only"
            );
        }
        let describe = |m: omakai_proto::ApprovalMode| match m {
            omakai_proto::ApprovalMode::Ask => "ask (asks before changes)",
            omakai_proto::ApprovalMode::Auto => "auto (a decision model decides when to ask)",
            omakai_proto::ApprovalMode::Bypass => "bypass (skips ordinary prompts)",
        };
        let Some(raw) = wanted else {
            let current = match channel {
                Some(ch) => {
                    let s = self.web_approval_mode(ch, true);
                    if s == "read-only" {
                        return format!(
                            "Mode: read-only (every change is refused). Change it on the computer with: omakai channel approvals {ch} ask|auto|bypass|read-only"
                        );
                    }
                    omakai_proto::ApprovalMode::parse(&s).unwrap_or(omakai_proto::ApprovalMode::Ask)
                }
                None => self.parts.hub.approval_mode(),
            };
            return format!("Mode: {}. Send /mode ask, /mode auto, or /mode bypass to change it.", describe(current));
        };
        match self.set_web_approval_mode(channel, may_control, raw) {
            Ok(next) => format!("Mode set to {}.", describe(next)),
            Err(e) => e,
        }
    }

    /// Run a desktop turn initiated from the loopback Artifact Preview Panel (`POST /t/<token>/api/ask`).
    ///
    /// Approvals fail fast if no interactive watcher or desktop notification can answer them,
    /// and dropping the returned future (e.g. on HTTP client disconnect) immediately cancels
    /// the running turn via [`ActiveTurnGuard`] and [`TurnCleanup`].
    pub async fn prompt_from_web(
        self: &Arc<Self>,
        space: Option<String>,
        session: Option<String>,
        text: String,
        images: Vec<omakai_proto::ImageInput>,
    ) -> Result<(String, String), String> {
        if images.iter().any(|img| img.path.is_some()) {
            return Err("image uploads must use inline base64 data".into());
        }
        if images.is_empty() {
            let mut parts = text.split_whitespace();
            if let Some(cmd) = parts.next()
                && cmd.eq_ignore_ascii_case("/mode")
            {
                return Ok((String::new(), self.handle_web_mode_command(None, true, parts.next())));
            }
        }
        let params = omakai_proto::PromptParams {
            session,
            text,
            images,
            audio: Vec::new(),
            cwd: Some(omakai_proto::paths::home_dir().display().to_string()),
            space,
            audio_path: None,
            unattended: None,
            asking: None,
        };
        let (tx, mut rx) = mpsc::channel::<Frame>(256);
        let hub = self.parts.hub.clone();
        let drain = tokio::spawn(async move {
            const WEB_APPROVAL_FALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
            while let Some(frame) = rx.recv().await {
                if let Frame::Event { event: Event::ApprovalRequested { approval }, .. } = frame {
                    if !hub.can_answer_web_approval(&approval) {
                        tracing::info!(
                            approval = %approval.id,
                            tool = %approval.tool,
                            "denying web-initiated approval immediately: no interactive desktop client or notification can answer it"
                        );
                        hub.resolve(&approval.id, omakai_proto::Decision::Deny);
                    } else if hub.approval_timeout().is_none() {
                        // Even when `[approvals] timeout_secs = 0`, bound web-originated approvals so
                        // `POST /t/<token>/api/ask` can never hang indefinitely.
                        let hub_t = hub.clone();
                        let id = approval.id.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(WEB_APPROVAL_FALLBACK_TIMEOUT).await;
                            if hub_t.resolve(&id, omakai_proto::Decision::Deny) {
                                tracing::info!(approval = %id, "web-initiated approval timed out; denying");
                            }
                        });
                    }
                }
            }
        });
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _drain_guard = AbortOnDrop(drain);
        let cancel = self.shutdown_token.child_token();
        let reply = self.prompt(0, Origin::Desktop, params, &tx, cancel, false).await;
        drop(tx);
        match reply {
            Ok(Reply::Turn { session, text, .. }) => Ok((session, text)),
            Ok(_) => Err("unexpected daemon reply".into()),
            Err(f) => Err(f.message),
        }
    }

    /// Current effective approval mode string for `/s/<token>` or `/d/<token>`.
    /// For a channel, reports that channel's own disk/live mode (returning `"read-only"` if
    /// locked down) without conflating it with the global desktop `Hub` mode.
    pub fn web_approval_mode(&self, channel: &str, may_control: bool) -> String {
        if !may_control {
            return "read-only".into();
        }
        if let Some(mgr) = self.channels.get()
            && let Some(mode) = mgr.channel_approvals(channel)
        {
            return mode;
        }
        let ch_path = omakai_channels::store::dir().join(format!("{channel}.toml"));
        if let Ok(file) = omakai_channels::store::load(&ch_path) {
            if file.read_only() {
                return "read-only".into();
            }
            return file.approvals;
        }
        self.parts.hub.approval_mode().as_str().into()
    }

    /// Switch approval mode (`ask`, `auto`, or `bypass`) from `/s/<token>` or `/d/<token>` without
    /// editing `config.toml`.
    /// - When `channel` is `Some(ch)`: validates `channels/<ch>.toml` first (rejecting if
    ///   `read_only`), updates ONLY that channel's file and live runner in-place (never
    ///   mutating the global desktop `Hub` mode, never restarting the channel runner, never
    ///   aborting active turns or killing `/s/<token>` or `/d/<token>`).
    /// - When `channel` is `None` (desktop): updates global `Hub` approval mode.
    pub fn set_web_approval_mode(
        &self,
        channel: Option<&str>,
        may_control: bool,
        raw: &str,
    ) -> Result<omakai_proto::ApprovalMode, String> {
        if !may_control {
            let ch = channel.unwrap_or("channel");
            return Err(format!(
                "This channel is read-only. Change it on the computer with: omakai channel approvals {ch} ask|auto|bypass|read-only"
            ));
        }
        let Some(next) = omakai_proto::ApprovalMode::parse(raw) else {
            return Err(format!("Unknown mode `{raw}`. Use ask, auto, or bypass."));
        };
        match channel {
            Some(ch) => {
                if let Some(mgr) = self.channels.get() {
                    mgr.set_channel_approvals(ch, next)
                } else {
                    let ch_dir = omakai_channels::store::dir();
                    let ch_path = ch_dir.join(format!("{ch}.toml"));
                    let mut file = omakai_channels::store::load(&ch_path)
                        .map_err(|e| format!("Could not load channel `{ch}`: {e:#}"))?;
                    if file.read_only() {
                        return Err(format!(
                            "This channel is read-only. Change it on the computer with: omakai channel approvals {ch} ask|auto|bypass|read-only"
                        ));
                    }
                    file.approvals = next.as_str().into();
                    omakai_channels::store::save(&ch_dir, ch, &file)
                        .map_err(|e| format!("Could not save channel `{ch}`: {e:#}"))?;
                    Ok(next)
                }
            }
            None => {
                self.parts
                    .hub
                    .set_mode(next)
                    .map_err(|e| format!("Could not save approval mode: {e}"))?;
                Ok(next)
            }
        }
    }

    /// Run (or steer) a channel turn initiated from the authenticated `/d/<token>` live
    /// desktop + voice page. Read-only channels (`may_control == false`) remain read-only.
    pub async fn prompt_from_desktop_view(
        self: &Arc<Self>,
        channel: &str,
        may_control: bool,
        text: String,
        cancel: CancellationToken,
    ) -> Result<(String, bool), String> {
        let origin = Origin::Channel(channel.to_string());
        let channels = self.channels.get().ok_or("Channels are unavailable.")?;

        // Handle `/mode [ask|auto|bypass]` and `/clear` / `/new` directly in the live desktop web
        // view just like Telegram and WhatsApp (no model round-trip, never touches config.toml).
        let mut parts = text.split_whitespace();
        if let Some(cmd) = parts.next() {
            if cmd.eq_ignore_ascii_case("/mode") {
                return Ok((self.handle_web_mode_command(Some(channel), may_control, parts.next()), true));
            }
            if (cmd.eq_ignore_ascii_case("/clear") || cmd.eq_ignore_ascii_case("/new")) && parts.next().is_none() {
                if self.parts.hub.has_active_turn_for_channel(channel) {
                    return Err("Cannot clear the conversation while a turn is running. Wait for it to finish or stop it first.".into());
                }
                channels.forget_session(channel).map_err(|e| format!("Could not clear the conversation: {e}"))?;
                self.parts.browser.live_session_ended(channel);
                return Ok(("Started a new conversation.".into(), true));
            }
        }

        let conversation = channels.web_session(channel).map_err(|e| format!("Could not open the conversation: {e}"))?;
        let existing = conversation.id.clone();

        if let Some(ref sid) = existing {
            match self.parts.agent.steer(sid, &origin, text.clone()) {
                Steer::Taken => return Ok(("Sent to the active turn.".into(), true)),
                Steer::Full => return Err("Too many messages are queued for the active turn; wait a moment.".into()),
                Steer::NoTurn => {}
            }
        }

        let asking = Some(if may_control { conversation.asking } else { omakai_proto::Asking::ReadOnly });

        let turn_cancel = self.shutdown_token.child_token();
        if cancel.is_cancelled() {
            turn_cancel.cancel();
        } else {
            let dst = turn_cancel.clone();
            let src = cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = src.cancelled() => dst.cancel(),
                    _ = dst.cancelled() => {}
                }
            });
        }
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _cancel_bridge_cleanup = CancelOnDrop(turn_cancel.clone());

        let mut attempts = 0u8;
        loop {
            if turn_cancel.is_cancelled() {
                return Err("The turn was cancelled.".into());
            }
            let params = omakai_proto::PromptParams {
                session: existing.clone(),
                text: text.clone(),
                images: Vec::new(),
                audio: Vec::new(),
                cwd: Some(omakai_proto::paths::home_dir().display().to_string()),
                space: None,
                audio_path: None,
                unattended: None,
                asking,
            };
            let (tx, mut rx) = mpsc::channel::<Frame>(256);
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let reply = self.prompt(0, origin.clone(), params, &tx, turn_cancel.clone(), false).await;
            drop(tx);
            let _ = drain.await;
            match reply {
                Ok(Reply::Turn { session, text, .. }) => {
                    conversation.remember(&session).map_err(|e| format!("Could not save the conversation: {e}"))?;
                    return Ok((text, false));
                }
                Ok(_) => return Err("unexpected daemon reply".into()),
                Err(f) if f.code == "busy" && attempts < 15 => {
                    attempts += 1;
                    if let Some(ref sid) = existing {
                        match self.parts.agent.steer(sid, &origin, text.clone()) {
                            Steer::Taken => return Ok(("Sent to the active turn.".into(), true)),
                            Steer::Full => {
                                return Err("Too many messages are queued for the active turn; wait a moment.".into());
                            }
                            Steer::NoTurn => {}
                        }
                    }
                    tokio::select! {
                        _ = turn_cancel.cancelled() => return Err("The turn was cancelled.".into()),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
                    }
                }
                Err(f) => return Err(f.message),
            }
        }
    }

    /// Run a turn. `origin` is where it came from, as the caller inside the daemon knows
    /// it: a session the turn starts keeps it for good.
    async fn prompt(
        self: &Arc<Self>,
        id: u64,
        origin: Origin,
        mut params: omakai_proto::PromptParams,
        out: &mpsc::Sender<Frame>,
        closed: CancellationToken,
        allow_path_autodetect: bool,
    ) -> Result<Reply, Failure> {
        // Only direct Unix-socket desktop `Call::Prompt` turns may auto-attach a dropped
        // standalone local image or audio path (e.g. `/tmp/shot.png`, `./memo.ogg`, or `file:///...`)
        // or pass host file paths in `images`/`audio`/`audio_path`. Remote channels, unattended
        // triggers, Web Preview (`api/ask`), and desktop-view web requests must never read or
        // exfiltrate arbitrary host files.
        let audio_path = params.audio_path.take();
        let is_local_desktop =
            allow_path_autodetect && matches!(origin, Origin::Desktop) && params.unattended.is_none();
        if !is_local_desktop {
            if audio_path.is_some() || params.audio.iter().any(|a| a.path.is_some()) {
                return Err(Failure::new(
                    "bad_request",
                    "Audio file paths are only accepted from local desktop clients.",
                ));
            }
            if params.images.iter().any(|i| i.path.is_some()) {
                return Err(Failure::new(
                    "bad_request",
                    "Image file paths are only accepted from local desktop clients.",
                ));
            }
        }
        if is_local_desktop {
            let base_dir = params.cwd.as_deref().filter(|c| !c.is_empty()).map(std::path::PathBuf::from);
            if params.images.is_empty() && params.audio.is_empty() && audio_path.is_none() {
                let candidate = params.text.clone();
                let base = base_dir.clone();
                if let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
                    omakai_core::image::detect_image_path_in(&candidate, base.as_deref())
                })
                .await
                {
                    params.images.push(omakai_proto::ImageInput {
                        path: Some(path.display().to_string()),
                        data_base64: None,
                        mime: None,
                    });
                    params.text.clear();
                }
            }
            if audio_path.is_some() {
                params.text = resolve_voice_text(audio_path.as_deref(), params.text, base_dir.as_deref()).await?;
            } else if params.images.is_empty() && params.audio.is_empty() {
                let candidate = params.text.clone();
                let base = base_dir.clone();
                if self.parts.config.voice.native_audio {
                    if let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
                        omakai_core::audio::detect_audio_path_in(&candidate, base.as_deref())
                    })
                    .await
                    {
                        params.audio.push(omakai_proto::AudioInput {
                            path: Some(path.display().to_string()),
                            data_base64: None,
                            format: None,
                        });
                        params.text.clear();
                    }
                } else if let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
                    omakai_core::voice::detect_audio_path_in(&candidate, base.as_deref())
                })
                .await
                {
                    let transcript = omakai_core::voice::transcribe_file(None, &path)
                        .await
                        .map_err(|msg| Failure::new("transcribe_failed", msg))?;
                    params.text = omakai_core::voice::format_voice_inbound(&transcript, None);
                }
            }
        }
        let p = &self.parts;
        let _work = p.hub.track_work();
        let active_id = self.next_turn_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let turn_cancel = closed.child_token();
        self.active_turns.lock().unwrap_or_else(|p| p.into_inner()).insert(active_id, turn_cancel.clone());
        let _active_guard = ActiveTurnGuard {
            active_turns: &self.active_turns,
            id: active_id,
            cancel: turn_cancel.clone(),
        };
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
        if turn_cancel.is_cancelled() {
            return Err(Failure::new("cancelled", "The turn was cancelled before it started."));
        }
        p.keeper.touch();
        let browser_owner = match &origin {
            Origin::Channel(ch) => Some(ch.clone()),
            Origin::Desktop | Origin::Trigger | Origin::Subagent(_) => None,
        };
        if let Some(session) = &params.session
            && !p.hub.begin_origin(session, browser_owner.as_deref())
        {
            return Err(Failure::new("busy", format!("Session {session} is already running a turn.")));
        }
        // A model switch this session asked for failed after its turn ended, with nobody
        // there to read it: the next message carries the news.
        if let Some(session) = &params.session
            && let Some(note) = p.switches.begin_turn(session)
        {
            params.text = format!("{note}\n\n{}", params.text);
        }
        // What a turn that continues after a switch is started with: the same origin and
        // the same asking as this one.
        let follow = Follow { origin: origin.clone(), cwd: params.cwd.clone(), space: params.space.clone(), asking: params.asking };

        let cancel = turn_cancel.child_token();
        let mut cleanup = TurnCleanup {
            daemon: self,
            cancel: cancel.clone(),
            session: params.session.clone(),
        };
        let (tx, mut events) = mpsc::channel::<Event>(256);
        // New sessions get their id from the agent: learn it from the first event.
        if let Some(session) = &cleanup.session {
            self.turns.lock().unwrap_or_else(|p| p.into_inner()).insert(session.clone(), cancel.clone());
        }

        let turn_owner_key = match &origin {
            Origin::Channel(ch) => ch.clone(),
            Origin::Trigger => omakai_browser::TRIGGER_BROWSER_OWNER.to_string(),
            Origin::Desktop | Origin::Subagent(_) => omakai_browser::DESKTOP_BROWSER_OWNER.to_string(),
        };
        let browser_turn_guard = p.browser.register_turn(&turn_owner_key, cancel.clone());
        let turn = {
            let agent = p.agent.clone();
            let browser = p.browser.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let _browser_turn_guard = browser_turn_guard;
                browser
                    .with_turn_owner(turn_owner_key, agent.run_turn_from(origin, params, tx, cancel))
                    .await
            })
        };

        while let Some(event) = events.recv().await {
            if let (Event::Session { session }, None) = (&event, &cleanup.session) {
                p.hub.begin_origin(session, browser_owner.as_deref());
                self.turns.lock().unwrap_or_else(|p| p.into_inner()).insert(session.clone(), cancel.clone());
                cleanup.session = Some(session.clone());
            }
            // A closed client is handled by `closed`. A client that stopped reading holds
            // this send for at most `CLIENT_STALL_TIMEOUT`: its writer then gives up, every
            // send fails at once and `closed` cancels the turn. Meanwhile the agent keeps
            // streamed text in its own buffer and does not hold the model for a reader.
            let _ = out.send(Frame::Event { id, event }).await;
        }

        let result = turn.await;
        if let Some(session) = cleanup.session.take() {
            self.turns.lock().unwrap_or_else(|p| p.into_inner()).remove(&session);
            p.hub.end(&session);
            p.switches.end_turn(&session);
            p.keeper.touch();
            let ended = matches!(&result, Ok(Ok(Reply::Turn { stopped, .. })) if *stopped != omakai_proto::StopReason::Cancelled);
            let switch = p.switches.take_for(&session);
            if let Some(pending) = switch.clone() {
                if ended {
                    self.after_turn_switch(pending, follow);
                } else {
                    // A stop ends everything the turn set going.
                    tracing::info!(model = %pending.recipe, "the turn that asked for a switch was stopped or failed; no switch");
                }
            }
            // A follow-up is the likeliest next question: read ahead only after a clean
            // turn, and not for a model about to be replaced.
            if switch.is_none() && matches!(&result, Ok(Ok(Reply::Turn { stopped: omakai_proto::StopReason::Done, .. }))) {
                tokio::spawn(crate::prime(
                    p.agent.clone(),
                    p.hub.clone(),
                    Some(session),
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

/// Removes a turn from `active_turns` and cancels its token if `prompt()` is dropped early
/// (for example when an HTTP `/t/<token>/api/ask` caller disconnects mid-turn).
struct ActiveTurnGuard<'a> {
    active_turns: &'a Mutex<HashMap<u64, CancellationToken>>,
    id: u64,
    cancel: CancellationToken,
}

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.active_turns.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

/// Ensures hub busy state, pending model switches, turns registry, and the spawned `run_turn`
/// cancellation token are always cleaned up if `prompt()`'s future is dropped mid-turn.
struct TurnCleanup<'a> {
    daemon: &'a Daemon,
    cancel: CancellationToken,
    session: Option<String>,
}

impl Drop for TurnCleanup<'_> {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(session) = self.session.take() {
            self.daemon.turns.lock().unwrap_or_else(|p| p.into_inner()).remove(&session);
            self.daemon.parts.hub.end(&session);
            self.daemon.parts.switches.end_turn(&session);
            self.daemon.parts.keeper.touch();
        }
    }
}

/// Where a turn came from and how it asked, kept for the turn that continues after a
/// model switch it asked for.
struct Follow {
    origin: Origin,
    cwd: Option<String>,
    space: Option<String>,
    asking: Option<omakai_proto::Asking>,
}

impl Daemon {
    /// Run the switch `pending` once no turn holds the model, and see that the
    /// conversation learns how it went (see `crate::switch`).
    fn after_turn_switch(self: &Arc<Self>, pending: crate::switch::Pending, follow: Follow) {
        match follow.origin {
            Origin::Trigger => tracing::warn!(model = %pending.recipe, "an unattended run asked for a switch; dropped"),
            // The agent loop refuses `model__use` in a sub-agent; one that got here anyway
            // must not switch the model under the conversation that started it.
            Origin::Subagent(_) => tracing::warn!(model = %pending.recipe, "a sub-agent asked for a switch; dropped"),
            Origin::Channel(_) => {
                // The channel's loop waits for this and starts the follow-up itself, as
                // one of its own turns with the channel's own mode.
                let (tx, rx) = tokio::sync::watch::channel(None);
                self.parts.switches.wait_in_channel(&pending.session, rx);
                let daemon = self.clone();
                tokio::spawn(async move {
                    let outcome = daemon.run_switch(&pending).await;
                    let _ = tx.send(Some(outcome));
                });
            }
            Origin::Desktop => {
                tokio::spawn(self.clone().continue_at_desktop(pending, follow));
            }
        }
    }

    /// Wait until no turn or read-ahead holds the model, then switch as `omakai model use`
    /// does, agreeing to nothing (`model__use` refused what needs an agreement).
    async fn run_switch(&self, pending: &crate::switch::Pending) -> crate::switch::Outcome {
        use crate::switch::Outcome;
        let p = &self.parts;
        while p.hub.busy() {
            if self.shutdown_token.is_cancelled() {
                return Outcome::Failed { recipe: pending.recipe.clone(), why: "Omakai was stopping.".into(), running: None };
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        tracing::info!(model = %pending.recipe, "switching, as a turn asked");
        let (tx, mut progress) = mpsc::channel::<SwitchProgress>(16);
        let log = tokio::spawn(async move {
            while let Some(step) = progress.recv().await {
                tracing::info!(stage = %step.stage, "{}", step.message);
            }
        });
        let result = p.keeper.use_recipe(&pending.recipe, &omakai_core::Agreement::default(), tx).await;
        let _ = log.await;
        p.hub.touch();
        match result {
            Ok(model) => {
                tracing::info!(model = %model.recipe, "switched, as a turn asked");
                tokio::spawn(crate::prime(p.agent.clone(), p.hub.clone(), None, std::time::Duration::ZERO));
                Outcome::Switched { recipe: model.recipe }
            }
            Err(e) => {
                let running = p.models.active().await.map(|m| m.recipe);
                tracing::warn!(model = %pending.recipe, "the switch a turn asked for failed: {e:#}");
                let why = format!("{e:#}");
                Outcome::Failed { recipe: pending.recipe.clone(), why: if why.ends_with('.') { why } else { format!("{why}.") }, running }
            }
        }
    }

    /// At the desktop the client may be gone: the follow-up turn runs here and is stored
    /// in the session, where the chat shows it when the session is opened again.
    fn continue_at_desktop(self: Arc<Self>, pending: crate::switch::Pending, follow: Follow) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            let outcome = self.run_switch(&pending).await;
            let switches = &self.parts.switches;
            let Some(note) = outcome.follow_up_note() else {
                switches.leave_note(&pending.session, outcome.told());
                return;
            };
            switches.expect_follow_up(&pending.session);
            let params = omakai_proto::PromptParams {
                session: Some(pending.session.clone()),
                text: note,
                images: Vec::new(),
                audio: Vec::new(),
                cwd: follow.cwd,
                space: follow.space,
                audio_path: None,
                unattended: None,
                asking: follow.asking,
            };
            let (out, mut frames) = mpsc::channel::<Frame>(256);
            let drain = tokio::spawn(async move { while frames.recv().await.is_some() {} });
            let result = self.prompt(0, Origin::Desktop, params, &out, self.shutdown_token.child_token(), false).await;
            drop(out);
            let _ = drain.await;
            if let Err(failure) = result {
                // The person started a turn first, or the model went away: the news waits.
                switches.drop_follow_up(&pending.session);
                switches.leave_note(&pending.session, outcome.told());
                tracing::info!(code = failure.code, "the turn after a switch did not run");
            }
        })
    }
}

/// A skill that belongs to a feature turned off in the configuration is answered about in
/// the one wording the model's tools use (`Hidden::refusal`), so `omakai skill show` and
/// the chat cannot say something else about it than `skill__show` does.
fn refuse_hidden_skill(config: &Config, name: &str) -> Result<(), Failure> {
    match crate::hidden_skills(config).into_iter().find(|h| h.name == name.trim()) {
        Some(hidden) => Err(Failure::new("not_found", hidden.refusal())),
        None => Ok(()),
    }
}

/// The skills a client is shown: one that belongs to a feature turned off in the
/// configuration is left out, as it is left out of what the model sees.
/// The reply for a skill list. Disabled skills travel in their own field: a client older than
/// that field treats everything in `skills` as in use.
fn skills_reply(config: &Config, mut skills: Vec<omakai_proto::SkillInfo>) -> Reply {
    let hidden = crate::hidden_skills(config);
    skills.retain(|s| !hidden.iter().any(|h| h.name == s.name));
    let (skills, disabled) = skills.into_iter().partition(|s| s.enabled);
    Reply::Skills { skills, disabled }
}

/// Bind the socket under an exclusive lockfile: private directory, private socket, and
/// take over a stale file left by a crash without racing another daemon.
async fn transcribe_params(params: omakai_proto::TranscribeParams) -> Result<String, Failure> {
    if let Some(raw_path) = params.path {
        let path = omakai_core::voice::normalize_audio_path(&raw_path)
            .ok_or_else(|| Failure::new("bad_request", "Invalid audio file path."))?;
        return omakai_core::voice::transcribe_file(None, &path)
            .await
            .map_err(|msg| Failure::new("transcribe_failed", msg));
    }
    if let Some(b64) = params.audio_base64 {
        let bytes = omakai_core::voice::decode_base64_bounded(&b64, omakai_core::voice::MAX_AUDIO_BYTES)
            .map_err(|msg| Failure::new("bad_request", msg))?;
        let ext = omakai_core::voice::ext_from_mime_or_path(params.mime.as_deref(), params.filename.as_deref());
        return omakai_core::voice::transcribe_bytes(None, &bytes, ext)
            .await
            .map_err(|msg| Failure::new("transcribe_failed", msg));
    }
    Err(Failure::new("bad_request", "Provide either an audio file `path` or `audio_base64` bytes to transcribe."))
}

async fn resolve_voice_text(audio_path: Option<&str>, text: String, base_dir: Option<&Path>) -> Result<String, Failure> {
    if let Some(raw_path) = audio_path {
        let mut path = omakai_core::voice::normalize_audio_path(raw_path)
            .ok_or_else(|| Failure::new("bad_request", "Invalid audio file path."))?;
        if path.is_relative()
            && let Some(dir) = base_dir
        {
            path = dir.join(path);
        }
        let transcript = omakai_core::voice::transcribe_file(None, &path)
            .await
            .map_err(|msg| Failure::new("transcribe_failed", msg))?;
        return Ok(omakai_core::voice::format_voice_inbound(&transcript, Some(&text)));
    }
    let candidate = text.clone();
    let base = base_dir.map(Path::to_path_buf);
    if let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
        omakai_core::voice::detect_audio_path_in(&candidate, base.as_deref())
    })
    .await
    {
        let transcript = omakai_core::voice::transcribe_file(None, &path)
            .await
            .map_err(|msg| Failure::new("transcribe_failed", msg))?;
        return Ok(omakai_core::voice::format_voice_inbound(&transcript, None));
    }
    Ok(text)
}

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
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("omakaid is already running on {}. Run `omakai status` or `omakai daemon restart`.", socket.display());
        }
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("cannot lock {}", lock_path.display()));
        }
    }
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            anyhow::bail!("omakaid is already running on {}. Run `omakai status` or `omakai daemon restart`.", socket.display());
        }
        std::fs::remove_file(socket).with_context(|| format!("cannot remove stale socket {}", socket.display()))?;
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock_file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use omakai_proto::Event;
    use std::time::Duration;

    fn delta(id: u64) -> Frame {
        Frame::Event { id, event: Event::TextDelta { text: "x".repeat(4096) } }
    }

    /// A client that connected and never reads: a chat suspended in its terminal.
    #[tokio::test]
    async fn a_client_that_never_reads_is_treated_as_gone() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (_read, write) = ours.into_split();
        let (out, frames) = mpsc::channel::<Frame>(256);
        let gone = CancellationToken::new();
        let writer = tokio::spawn(write_frames(frames, write, Duration::from_millis(200), gone.clone()));

        // Far more than a socket holds. The sender here stands for a turn's events: it
        // must come back from every send, not wait on the reader for good.
        let sending = tokio::spawn(async move {
            let mut refused = 0;
            for id in 0..4096 {
                if out.send(delta(id)).await.is_err() {
                    refused += 1;
                }
            }
            refused
        });
        let refused = tokio::time::timeout(Duration::from_secs(20), sending)
            .await
            .expect("sends to a client that never reads must not wait for it")
            .unwrap();
        assert!(refused > 0, "once the client counts as gone, sends to it fail at once");
        // The same token ends the connection, which cancels its turns as a disconnect does.
        assert!(gone.is_cancelled());
        writer.await.unwrap();
        drop(theirs);
    }

    /// A client that reads, however slowly, loses nothing: every frame arrives in order.
    #[tokio::test]
    async fn a_slow_client_gets_every_frame() {
        use tokio::io::AsyncReadExt;
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let (_read, write) = ours.into_split();
        let (out, frames) = mpsc::channel::<Frame>(4);
        let gone = CancellationToken::new();
        let writer = tokio::spawn(write_frames(frames, write, Duration::from_secs(5), gone.clone()));
        let sending = tokio::spawn(async move {
            for id in 0..300 {
                out.send(delta(id)).await.unwrap();
            }
        });
        let mut received = Vec::new();
        let mut buf = vec![0u8; 8192];
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            match theirs.read(&mut buf).await.unwrap() {
                0 => break,
                n => received.extend_from_slice(&buf[..n]),
            }
        }
        sending.await.unwrap();
        writer.await.unwrap();
        let ids: Vec<u64> = String::from_utf8(received)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, (0..300).collect::<Vec<u64>>());
    }

    #[test]
    fn the_socket_answers_about_a_hidden_skill_in_the_one_wording() {
        // The vault and Spaces are off by default and say so; root reads as not there.
        let config = Config::default();
        for hidden in crate::hidden_skills(&config) {
            let failure = refuse_hidden_skill(&config, hidden.name).expect_err("a hidden skill is refused");
            assert_eq!(failure.code, "not_found");
            assert_eq!(failure.message, hidden.refusal());
        }
        let root = refuse_hidden_skill(&config, crate::ROOT_SKILL).expect_err("root is hidden by default");
        assert_eq!(
            root.message,
            format!("No skill named '{}'. Run `omakai skill list` to see the installed skills.", crate::ROOT_SKILL)
        );
        assert!(refuse_hidden_skill(&config, "omarchy-themes").is_ok());
    }

    #[test]
    fn active_turn_guard_drop_cancels_turn_token_and_removes_entry_without_cancelling_parent() {
        let closed = CancellationToken::new();
        let turn_cancel = closed.child_token();
        let spawned_cancel = turn_cancel.child_token();
        let active_turns = Mutex::new(HashMap::new());
        active_turns.lock().unwrap().insert(42, turn_cancel.clone());

        let guard = ActiveTurnGuard {
            active_turns: &active_turns,
            id: 42,
            cancel: turn_cancel.clone(),
        };
        assert!(!turn_cancel.is_cancelled());
        assert!(!spawned_cancel.is_cancelled());
        assert!(active_turns.lock().unwrap().contains_key(&42));

        drop(guard);

        assert!(turn_cancel.is_cancelled(), "dropping ActiveTurnGuard must cancel turn_cancel");
        assert!(
            spawned_cancel.is_cancelled(),
            "child token passed to spawned run_turn must be cancelled when guard drops"
        );
        assert!(
            !closed.is_cancelled(),
            "cancelling one turn must not cancel the parent connection token"
        );
        assert!(
            !active_turns.lock().unwrap().contains_key(&42),
            "dropping ActiveTurnGuard must remove the turn from active_turns"
        );
    }
}
