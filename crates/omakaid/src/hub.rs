//! Shared daemon state: what the status line shows, and approvals waiting for an answer.

use async_trait::async_trait;
use omakai_core::{Approver, CancellationToken, Config, ModelManager, SecretOutcome, SecretRequester};
use omakai_proto::{Approval, ApprovalMode, Decision, KeepMode, SecretRequest, State, Status};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

struct Pending {
    approval: Approval,
    answer: oneshot::Sender<Decision>,
}

struct PendingSecret {
    request: SecretRequest,
    answer: oneshot::Sender<SecretOutcome>,
}

#[derive(Default)]
struct Inner {
    pending: BTreeMap<String, Pending>,
    pending_secrets: BTreeMap<String, PendingSecret>,
    busy: Vec<String>,
    /// Active sessions whose running turn came from an async channel (`session_id -> channel_name`).
    channel_sessions: BTreeMap<String, String>,
    keep: KeepMode,
    asleep: Option<String>,
    /// Why the last try to load the model failed, until a model runs again.
    model_problem: Option<String>,
    loading: bool,
    artifacts_url: Option<String>,
    computer: Option<Arc<omakai_computer::ComputerHost>>,
}

fn sync_computer_approval_pending(inner: &Inner) {
    if let Some(computer) = &inner.computer {
        let pending = !inner.pending.is_empty() || !inner.pending_secrets.is_empty();
        computer.set_approval_pending(pending);
    }
}

pub struct Hub {
    inner: Mutex<Inner>,
    /// Bumped on every change; subscribers recompute the status when it moves.
    changed: watch::Sender<u64>,
    timeout: Option<Duration>,
    channel_timeout: Option<Duration>,
    notify: bool,
    /// Active approval mode (`ask`, `auto`, or `yolo`). Persisted in `mode_file` (and `yolo_file` for compatibility).
    approval_mode: Mutex<ApprovalMode>,
    mode_file: std::path::PathBuf,
    yolo_file: std::path::PathBuf,
    /// In-flight daemon work (turns before session assignment and read-ahead primes).
    active_work: std::sync::atomic::AtomicUsize,
}

/// Decrements `Hub::active_work` on drop.
pub struct WorkGuard<'a>(&'a Hub);

impl Drop for WorkGuard<'_> {
    fn drop(&mut self) {
        self.0.active_work.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Removes a pending approval even when `Hub::request` is dropped mid-select (turn cancel).
struct PendingGuard<'a> {
    hub: &'a Hub,
    id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut inner = self.hub.lock();
            let removed = inner.pending.remove(&self.id).is_some();
            if removed {
                sync_computer_approval_pending(&inner);
            }
            removed
        };
        if removed {
            self.hub.touch();
        }
    }
}

/// Removes a pending secret request even when `Hub::request_secret` is dropped mid-select.
struct PendingSecretGuard<'a> {
    hub: &'a Hub,
    id: String,
}

impl Drop for PendingSecretGuard<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut inner = self.hub.lock();
            let removed = inner.pending_secrets.remove(&self.id).is_some();
            if removed {
                sync_computer_approval_pending(&inner);
            }
            removed
        };
        if removed {
            self.hub.touch();
        }
    }
}

impl Hub {
    pub fn new(config: &Config) -> Arc<Self> {
        let state_dir = omakai_core::paths::state_dir();
        let mode_file = state_dir.join("approval_mode");
        let yolo_file = state_dir.join("yolo");
        let initial_mode = std::fs::read_to_string(&mode_file)
            .ok()
            .and_then(|s| ApprovalMode::parse(&s))
            .or_else(|| match std::fs::read_to_string(&yolo_file).as_deref().map(str::trim) {
                Ok("on") => Some(ApprovalMode::Yolo),
                Ok("off") => Some(ApprovalMode::Ask),
                _ => None,
            })
            .unwrap_or_else(|| config.approvals.effective_mode());
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            changed: watch::channel(0).0,
            timeout: (config.approvals.timeout_secs > 0).then(|| Duration::from_secs(config.approvals.timeout_secs)),
            channel_timeout: (config.approvals.channel_timeout_secs > 0).then(|| Duration::from_secs(config.approvals.channel_timeout_secs)),
            notify: config.approvals.notify,
            approval_mode: Mutex::new(initial_mode),
            mode_file,
            yolo_file,
            active_work: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn touch(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        *self.approval_mode.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn yolo(&self) -> bool {
        self.approval_mode() == ApprovalMode::Yolo
    }

    /// Set approval mode (`ask`, `auto`, or `yolo`). Remembered across restarts.
    pub fn set_mode(&self, mode: ApprovalMode) -> std::io::Result<()> {
        if let Some(dir) = self.mode_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.mode_file, format!("{}\n", mode.as_str()))?;
        let _ = std::fs::write(&self.yolo_file, if mode == ApprovalMode::Yolo { "on\n" } else { "off\n" });
        *self.approval_mode.lock().unwrap_or_else(|p| p.into_inner()) = mode;
        tracing::info!(mode = mode.as_str(), "approval mode changed");
        self.touch();
        Ok(())
    }

    /// Stop or resume asking. Remembered across restarts.
    pub fn set_yolo(&self, on: bool) -> std::io::Result<()> {
        self.set_mode(if on { ApprovalMode::Yolo } else { ApprovalMode::Ask })
    }

    /// The model could not be loaded, and why: shown until a model runs again. A model
    /// that failed to load is not "asleep", which promises it loads when asked.
    pub fn set_model_problem(&self, problem: Option<String>) {
        self.lock().model_problem = problem;
        self.touch();
    }

    /// What the keeper wants shown: its mode, the sleeping model and whether one is loading.
    pub fn set_keep(&self, keep: KeepMode, asleep: Option<String>, loading: bool) {
        {
            let mut inner = self.lock();
            inner.keep = keep;
            inner.asleep = asleep;
            inner.loading = loading;
        }
        self.touch();
    }

    /// Advertise the daemon's built-in loopback artifact server URL in [`Status`].
    pub fn set_artifacts_url(&self, url: Option<String>) {
        self.lock().artifacts_url = url;
        self.touch();
    }

    /// Attach the native desktop computer host so pending approval and secret prompts
    /// immediately lock out agent-initiated pointer and keyboard input.
    pub fn attach_computer(&self, computer: Arc<omakai_computer::ComputerHost>) {
        let mut inner = self.lock();
        inner.computer = Some(computer);
        sync_computer_approval_pending(&inner);
    }

    /// Whether any turn or read-ahead prime is running.
    pub fn busy(&self) -> bool {
        self.active_work.load(std::sync::atomic::Ordering::SeqCst) > 0 || !self.lock().busy.is_empty()
    }

    /// Track work (an unassigned turn or read-ahead prime) so the keeper does not sleep mid-flight.
    pub fn track_work(&self) -> WorkGuard<'_> {
        self.active_work.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WorkGuard(self)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Mark a session as running a turn. False when it already is.
    pub fn begin(&self, session: &str) -> bool {
        self.begin_origin(session, None)
    }

    /// Mark a session as running a turn from `channel`. False when it already is.
    pub fn begin_channel(&self, session: &str, channel: &str) -> bool {
        self.begin_origin(session, Some(channel))
    }

    /// Mark a session as running a turn, noting the channel name when it came from an async channel.
    pub fn begin_origin(&self, session: &str, channel: Option<&str>) -> bool {
        let mut inner = self.lock();
        if inner.busy.iter().any(|s| s == session) {
            return false;
        }
        inner.busy.push(session.to_string());
        if let Some(ch) = channel {
            inner.channel_sessions.insert(session.to_string(), ch.to_string());
        }
        drop(inner);
        self.touch();
        true
    }

    pub fn end(&self, session: &str) {
        let mut inner = self.lock();
        inner.busy.retain(|s| s != session);
        inner.channel_sessions.remove(session);
        drop(inner);
        self.touch();
    }

    /// Pending approvals belonging to active turns of `channel` only (fails closed for other
    /// channels and desktop turns).
    pub fn pending_approvals_for_channel(&self, channel: &str) -> Vec<Approval> {
        let inner = self.lock();
        inner
            .pending
            .values()
            .filter(|p| inner.channel_sessions.get(&p.approval.session).is_some_and(|ch| ch == channel))
            .map(|p| p.approval.clone())
            .collect()
    }

    /// Answer a pending approval only if it belongs to `channel`. Refuses `AllowSession` when
    /// the approval is once-only (`!approval.allows_always()`).
    pub fn resolve_for_channel(&self, channel: &str, approval_id: &str, decision: Decision) -> Result<(), String> {
        let pending = {
            let mut inner = self.lock();
            let Some(existing) = inner.pending.get(approval_id) else {
                return Err("approval not found or already answered".into());
            };
            let owner_matches = inner.channel_sessions.get(&existing.approval.session).is_some_and(|ch| ch == channel);
            if !owner_matches {
                return Err("approval does not belong to this channel".into());
            }
            if decision == Decision::AllowSession && !existing.approval.allows_always() {
                return Err("this action always asks and cannot be allowed always".into());
            }
            let p = inner.pending.remove(approval_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else {
            return Err("approval not found or already answered".into());
        };
        let _ = pending.answer.send(decision);
        self.touch();
        Ok(())
    }

    /// Answer a pending approval. False when the id is unknown (already answered or timed out).
    pub fn resolve(&self, approval_id: &str, decision: Decision) -> bool {
        let pending = {
            let mut inner = self.lock();
            let p = inner.pending.remove(approval_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else { return false };
        let _ = pending.answer.send(decision);
        self.touch();
        true
    }

    /// True when `request_id` is still waiting for a secret response.
    pub fn has_pending_secret(&self, request_id: &str) -> bool {
        self.lock().pending_secrets.contains_key(request_id)
    }

    /// Answer a pending secret request. False when the id is unknown (already answered or timed out).
    pub fn resolve_secret(&self, request_id: &str, outcome: SecretOutcome) -> bool {
        let pending = {
            let mut inner = self.lock();
            let p = inner.pending_secrets.remove(request_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else { return false };
        let _ = pending.answer.send(outcome);
        self.touch();
        true
    }

    pub async fn status(&self, models: &dyn ModelManager) -> Status {
        let model = models.active().await;
        let model_running = model.is_some();
        let mut inner = self.lock();
        if model_running {
            // Whatever went wrong before, a model runs now.
            inner.model_problem = None;
        }
        let state = if !inner.pending.is_empty() || !inner.pending_secrets.is_empty() {
            State::WaitingApproval
        } else if !inner.busy.is_empty() {
            State::Thinking
        } else if inner.loading {
            State::Loading
        } else if model.is_none() && inner.model_problem.is_some() {
            State::ModelDown
        } else if model.is_none() && inner.asleep.is_some() {
            State::Asleep
        } else if model.is_none() {
            State::ModelDown
        } else {
            State::Idle
        };
        Status {
            protocol: omakai_proto::PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").to_string(),
            state,
            model,
            pending_approvals: inner.pending.values().map(|p| p.approval.clone()).collect(),
            pending_secrets: inner.pending_secrets.values().map(|p| p.request.clone()).collect(),
            busy_sessions: inner.busy.clone(),
            yolo: self.yolo(),
            approval_mode: self.approval_mode(),
            keep: inner.keep,
            asleep: if model_running { None } else { inner.asleep.clone() },
            model_problem: inner.model_problem.clone(),
            artifacts_url: inner.artifacts_url.clone(),
            fixed_prompt_tokens: None,
        }
    }
}

#[async_trait]
impl Approver for Hub {
    fn allows_everything(&self) -> bool {
        self.yolo()
    }

    fn approval_mode(&self) -> ApprovalMode {
        Hub::approval_mode(self)
    }

    async fn request(&self, approval: Approval) -> Decision {
        if self.yolo() && !approval.always_ask {
            return Decision::Allow; // turned on while this one was on its way
        }
        let (answer, wait) = oneshot::channel();
        let id = approval.id.clone();
        let is_channel = {
            let mut inner = self.lock();
            let ch = inner.channel_sessions.contains_key(&approval.session);
            inner.pending.insert(id.clone(), Pending { approval: approval.clone(), answer });
            sync_computer_approval_pending(&inner);
            ch
        };
        let _cleanup = PendingGuard { hub: self, id: id.clone() };
        self.touch();

        // The desktop notification is a second way to answer; whichever comes first wins.
        let notification = async {
            if self.notify {
                match omakai_omarchy::notify_approval(&approval).await {
                    // The toast may have cut the command short, so for an approval that
                    // always asks it can only refuse. It offers no Allow; this holds even
                    // if one arrives.
                    Some(Decision::Allow | Decision::AllowSession) if approval.always_ask => std::future::pending().await,
                    Some(decision) => decision,
                    None => std::future::pending().await,
                }
            } else {
                std::future::pending().await
            }
        };

        let limit = if is_channel { self.channel_timeout } else { self.timeout };
        let timed_out = async {
            match limit {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };

        let decision = tokio::select! {
            answered = wait => answered.unwrap_or(Decision::Deny),
            decision = notification => decision,
            _ = timed_out => {
                tracing::info!(approval = %id, "approval timed out; denying");
                Decision::Deny
            }
        };
        drop(_cleanup);
        decision
    }
}

#[async_trait]
impl SecretRequester for Hub {
    async fn request_secret(&self, request: SecretRequest, cancel: CancellationToken) -> SecretOutcome {
        let (answer, wait) = oneshot::channel();
        let id = request.id.clone();
        {
            let mut inner = self.lock();
            inner.pending_secrets.insert(id.clone(), PendingSecret { request, answer });
            sync_computer_approval_pending(&inner);
        }
        let _cleanup = PendingSecretGuard { hub: self, id: id.clone() };
        self.touch();

        // Give the user enough time to look up a credential in a password manager (at least 10 minutes, or no limit when timeout_secs = 0).
        let timed_out = async {
            match self.timeout {
                Some(d) => tokio::time::sleep(d.max(Duration::from_secs(600))).await,
                None => std::future::pending().await,
            }
        };
        let outcome = tokio::select! {
            answered = wait => answered.unwrap_or(SecretOutcome::Cancelled),
            _ = cancel.cancelled() => SecretOutcome::Cancelled,
            _ = timed_out => {
                tracing::info!(secret_request = %id, "secret request timed out; cancelling");
                SecretOutcome::Cancelled
            }
        };
        drop(_cleanup);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn hub(timeout_secs: u64, channel_timeout_secs: u64) -> Arc<Hub> {
        let mut config = Config::default();
        config.approvals.timeout_secs = timeout_secs;
        config.approvals.channel_timeout_secs = channel_timeout_secs;
        config.approvals.notify = false;
        Hub::new(&config)
    }

    /// A model manager that only says whether a model runs.
    struct Models(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl ModelManager for Models {
        async fn active(&self) -> Option<omakai_proto::ActiveModel> {
            self.0.load(std::sync::atomic::Ordering::SeqCst).then(|| omakai_proto::ActiveModel {
                recipe: "fast".into(),
                model: "fast".into(),
                context_tokens: 32768,
                location: "local".into(),
            })
        }
        async fn client(&self) -> anyhow::Result<Arc<dyn omakai_core::ModelClient>> {
            anyhow::bail!("unused")
        }
        async fn list(&self) -> anyhow::Result<Vec<omakai_proto::RecipeInfo>> {
            Ok(vec![])
        }
        async fn use_recipe(&self, _: &str, _: tokio::sync::mpsc::Sender<omakai_core::SwitchProgress>) -> anyhow::Result<omakai_proto::ActiveModel> {
            anyhow::bail!("unused")
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn add(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_model_that_could_not_be_loaded_is_down_not_asleep() {
        let hub = hub(60, 0);
        let models = Models(std::sync::atomic::AtomicBool::new(false));
        // Nothing runs at start and the model waits to be needed: asleep, as before.
        hub.set_keep(KeepMode::AlwaysOn, Some("fast".into()), false);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Asleep, None));

        // Loading it failed: "asleep, loads when you ask" would be a promise it cannot keep.
        hub.set_model_problem(Some("fast could not be loaded: its server does not answer".into()));
        let status = hub.status(&models).await;
        assert_eq!(status.state, State::ModelDown);
        assert_eq!(status.model_problem.as_deref(), Some("fast could not be loaded: its server does not answer"));

        // A model runs again, however it got there: the old failure is forgotten for good.
        models.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Idle, None));
        models.0.store(false, std::sync::atomic::Ordering::SeqCst);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Asleep, None));
    }

    /// Marked `always_ask`, so a yolo file in the state directory of the machine running
    /// the tests cannot answer in the test's place.
    fn approval(id: &str, session: &str) -> Approval {
        Approval {
            id: id.into(),
            session: session.into(),
            tool: "shell".into(),
            summary: "echo hi".into(),
            reason: "runs a command".into(),
            always_ask: true,
            once_only: false,
            site: None,
        }
    }

    // The clock is paused in these tests: a wait of a day takes no time, and nothing
    // depends on how loaded the machine is.

    #[tokio::test(start_paused = true)]
    async fn a_desktop_approval_times_out_as_a_no_and_a_channel_one_waits_for_its_answer() {
        let hub = hub(120, 0);

        assert!(hub.begin("desktop-s"));
        assert_eq!(hub.request(approval("a-desk", "desktop-s")).await, Decision::Deny);
        assert!(!hub.resolve("a-desk", Decision::Allow), "a timed-out approval is gone");
        hub.end("desktop-s");

        assert!(hub.begin_channel("chan-s", "telegram"));
        let h = hub.clone();
        let ask = tokio::spawn(async move { h.request(approval("a-chan", "chan-s")).await });
        tokio::time::sleep(DAY).await;
        assert!(!ask.is_finished(), "nobody answered, so nothing was decided");
        assert!(hub.resolve("a-chan", Decision::Allow));
        assert_eq!(ask.await.unwrap(), Decision::Allow);
        hub.end("chan-s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_channel_approval_with_a_limit_times_out_as_a_no() {
        let hub = hub(120, 300);
        assert!(hub.begin_channel("chan-s", "telegram"));
        let started = tokio::time::Instant::now();
        assert_eq!(hub.request(approval("a-chan", "chan-s")).await, Decision::Deny);
        assert_eq!(started.elapsed(), Duration::from_secs(300), "the channel's limit, not the desktop's");
        assert!(!hub.resolve("a-chan", Decision::Allow));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_turn_begun_by_a_channel_gets_the_channel_wait() {
        let hub = hub(120, 0);
        // The same session, once the channel's turn is over, run from the desktop.
        assert!(hub.begin_channel("s", "telegram"));
        hub.end("s");
        assert!(hub.begin("s"));
        assert_eq!(hub.request(approval("a1", "s")).await, Decision::Deny);
        hub.end("s");
        // A session the hub was never told about is the desktop's.
        assert_eq!(hub.request(approval("a2", "unknown")).await, Decision::Deny);
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_wait_ends_when_the_turn_is_stopped_and_leaves_nothing_pending() {
        let hub = hub(0, 0);
        assert!(hub.begin("desktop-s"));
        let h = hub.clone();
        let ask = tokio::spawn(async move { h.request(approval("a-desk", "desktop-s")).await });
        tokio::time::sleep(DAY).await;
        assert!(!ask.is_finished(), "timeout_secs = 0 waits");
        // A stopped turn drops the request, as the agent does when its turn is cancelled.
        ask.abort();
        let _ = ask.await;
        assert!(!hub.resolve("a-desk", Decision::Allow), "a late yes finds nothing to allow");
        hub.end("desktop-s");
        assert!(!hub.busy());
    }

    #[tokio::test]
    async fn pending_approvals_and_secrets_sync_computer_approval_lock() {
        let mut cfg = Config::default();
        cfg.approvals.notify = false;
        cfg.computer.enabled = true;
        let hub = Hub::new(&cfg);
        let computer = omakai_computer::ComputerHost::new(&cfg);
        hub.attach_computer(computer.clone());
        assert!(!computer.is_approval_pending());

        // Pending approval immediately locks ComputerHost until resolved.
        let req_hub = hub.clone();
        let req_task = tokio::spawn(async move { req_hub.request(approval("ap-lock", "s1")).await });
        tokio::task::yield_now().await;
        assert!(computer.is_approval_pending());
        assert!(hub.resolve("ap-lock", Decision::Allow));
        assert_eq!(req_task.await.unwrap(), Decision::Allow);
        assert!(!computer.is_approval_pending());

        // Pending secret request locks ComputerHost and unlocks even if the task is aborted mid-select.
        let sec_hub = hub.clone();
        let cancel = CancellationToken::new();
        let sec_req = SecretRequest {
            id: "sec-lock".into(),
            session: "s1".into(),
            name: "api_key".into(),
            kind: "token".into(),
            origin: None,
            username: None,
            env_var: None,
            prompt: "Enter API key".into(),
        };
        let sec_task = tokio::spawn(async move { sec_hub.request_secret(sec_req, cancel).await });
        tokio::task::yield_now().await;
        assert!(computer.is_approval_pending());
        sec_task.abort();
        let _ = sec_task.await;
        assert!(!computer.is_approval_pending());
        assert!(!hub.has_pending_secret("sec-lock"));
    }

    #[tokio::test]
    async fn channel_scoped_approvals_only_see_and_resolve_own_channel() {
        let hub = hub(60, 0);
        assert!(hub.begin_channel("tg-s", "telegram"));
        assert!(hub.begin_channel("wa-s", "whatsapp"));
        assert!(hub.begin("desk-s"));

        let mut tg_ap = approval("ap-tg", "tg-s");
        tg_ap.always_ask = true;
        tg_ap.once_only = false;
        tg_ap.site = Some("example.com".into());

        // Ordinary non-site channel approval: `always_ask = true` (guards desktop yolo/toast)
        // while `once_only = false` so "Always" (`AllowSession`) is offered and accepted.
        let mut tg_shell_ap = approval("ap-tg-shell", "tg-s");
        tg_shell_ap.always_ask = true;
        tg_shell_ap.once_only = false;
        tg_shell_ap.site = None;

        // Genuine `force_ask` channel approval: `once_only = true`, refuses `AllowSession`.
        let mut wa_ap = approval("ap-wa", "wa-s");
        wa_ap.always_ask = true;
        wa_ap.once_only = true;

        let desk_ap = approval("ap-desk", "desk-s");

        let h1 = hub.clone();
        let tg_wait = tokio::spawn(async move { h1.request(tg_ap).await });
        let h1b = hub.clone();
        let tg_shell_wait = tokio::spawn(async move { h1b.request(tg_shell_ap).await });
        let h2 = hub.clone();
        let wa_wait = tokio::spawn(async move { h2.request(wa_ap).await });
        let h3 = hub.clone();
        let desk_wait = tokio::spawn(async move { h3.request(desk_ap).await });

        for _ in 0..50 {
            if hub.pending_approvals_for_channel("telegram").len() == 2
                && hub.pending_approvals_for_channel("whatsapp").len() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Each channel sees only its own pending approvals.
        assert_eq!(hub.pending_approvals_for_channel("telegram").len(), 2);
        assert_eq!(hub.pending_approvals_for_channel("whatsapp").len(), 1);
        assert_eq!(hub.pending_approvals_for_channel("whatsapp")[0].id, "ap-wa");

        // Cross-channel and desktop approvals cannot be resolved by telegram.
        assert!(hub.resolve_for_channel("telegram", "ap-wa", Decision::Allow).is_err());
        assert!(hub.resolve_for_channel("telegram", "ap-desk", Decision::Allow).is_err());

        // Genuine force_ask (`once_only = true`) channel approval refuses AllowSession.
        assert!(hub.resolve_for_channel("whatsapp", "ap-wa", Decision::AllowSession).is_err());

        // Ordinary non-site channel approval (`always_ask = true, once_only = false`) accepts AllowSession!
        assert!(hub.resolve_for_channel("telegram", "ap-tg-shell", Decision::AllowSession).is_ok());
        assert_eq!(tg_shell_wait.await.unwrap(), Decision::AllowSession);

        // Site approval accepts AllowSession; once-only accepts Deny.
        assert!(hub.resolve_for_channel("telegram", "ap-tg", Decision::AllowSession).is_ok());
        assert_eq!(tg_wait.await.unwrap(), Decision::AllowSession);
        assert!(hub.resolve_for_channel("whatsapp", "ap-wa", Decision::Deny).is_ok());
        assert_eq!(wa_wait.await.unwrap(), Decision::Deny);
        assert!(hub.resolve("ap-desk", Decision::Allow));
        assert_eq!(desk_wait.await.unwrap(), Decision::Allow);

        hub.end("tg-s");
        hub.end("wa-s");
        hub.end("desk-s");
    }
}
