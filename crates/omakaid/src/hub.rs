//! Shared daemon state: what the status line shows, and approvals waiting for an answer.

use async_trait::async_trait;
use omakai_core::{Approver, CancellationToken, Config, ModelManager, SecretOutcome, SecretRequester};
use omakai_proto::{Approval, Decision, KeepMode, SecretRequest, State, Status};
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
    keep: KeepMode,
    asleep: Option<String>,
    loading: bool,
    artifacts_url: Option<String>,
}

pub struct Hub {
    inner: Mutex<Inner>,
    /// Bumped on every change; subscribers recompute the status when it moves.
    changed: watch::Sender<u64>,
    timeout: Duration,
    notify: bool,
    /// Allow without asking. Set in the config or with `omakai yolo`, which is remembered in `yolo_file`.
    yolo: std::sync::atomic::AtomicBool,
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
        if self.hub.lock().pending.remove(&self.id).is_some() {
            self.hub.touch();
        }
    }
}

impl Hub {
    pub fn new(config: &Config) -> Arc<Self> {
        let yolo_file = omakai_core::paths::state_dir().join("yolo");
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            changed: watch::channel(0).0,
            timeout: Duration::from_secs(config.approvals.timeout_secs),
            notify: config.approvals.notify,
            yolo: std::sync::atomic::AtomicBool::new(match std::fs::read_to_string(&yolo_file).as_deref().map(str::trim) {
                Ok("on") => true,
                Ok("off") => false,
                _ => config.approvals.yolo,
            }),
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

    pub fn yolo(&self) -> bool {
        self.yolo.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Stop or resume asking. Remembered across restarts.
    pub fn set_yolo(&self, on: bool) -> std::io::Result<()> {
        if let Some(dir) = self.yolo_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.yolo_file, if on { "on\n" } else { "off\n" })?;
        self.yolo.store(on, std::sync::atomic::Ordering::SeqCst);
        tracing::info!(on, "yolo mode changed");
        self.touch();
        Ok(())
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
        let mut inner = self.lock();
        if inner.busy.iter().any(|s| s == session) {
            return false;
        }
        inner.busy.push(session.to_string());
        drop(inner);
        self.touch();
        true
    }

    pub fn end(&self, session: &str) {
        self.lock().busy.retain(|s| s != session);
        self.touch();
    }

    /// Answer a pending approval. False when the id is unknown (already answered or timed out).
    pub fn resolve(&self, approval_id: &str, decision: Decision) -> bool {
        let Some(pending) = self.lock().pending.remove(approval_id) else { return false };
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
        let Some(pending) = self.lock().pending_secrets.remove(request_id) else { return false };
        let _ = pending.answer.send(outcome);
        self.touch();
        true
    }

    pub async fn status(&self, models: &dyn ModelManager) -> Status {
        let model = models.active().await;
        let model_running = model.is_some();
        let inner = self.lock();
        let state = if !inner.pending.is_empty() || !inner.pending_secrets.is_empty() {
            State::WaitingApproval
        } else if !inner.busy.is_empty() {
            State::Thinking
        } else if inner.loading {
            State::Loading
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
            keep: inner.keep,
            asleep: if model_running { None } else { inner.asleep.clone() },
            artifacts_url: inner.artifacts_url.clone(),
        }
    }
}

#[async_trait]
impl Approver for Hub {
    fn allows_everything(&self) -> bool {
        self.yolo()
    }

    async fn request(&self, approval: Approval) -> Decision {
        if self.yolo() && !approval.always_ask {
            return Decision::Allow; // turned on while this one was on its way
        }
        let (answer, wait) = oneshot::channel();
        let id = approval.id.clone();
        self.lock().pending.insert(id.clone(), Pending { approval: approval.clone(), answer });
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

        let decision = tokio::select! {
            answered = wait => answered.unwrap_or(Decision::Deny),
            decision = notification => decision,
            _ = tokio::time::sleep(self.timeout) => {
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
        self.lock().pending_secrets.insert(id.clone(), PendingSecret { request, answer });
        self.touch();

        // Give the user enough time to look up a credential in a password manager (at least 10 minutes).
        let wait_limit = self.timeout.max(Duration::from_secs(600));
        let outcome = tokio::select! {
            answered = wait => answered.unwrap_or(SecretOutcome::Cancelled),
            _ = cancel.cancelled() => SecretOutcome::Cancelled,
            _ = tokio::time::sleep(wait_limit) => {
                tracing::info!(secret_request = %id, "secret request timed out; cancelling");
                SecretOutcome::Cancelled
            }
        };
        self.lock().pending_secrets.remove(&id);
        self.touch();
        outcome
    }
}
