//! Starts a runner for every enabled channel file, and starts them again when the files change.

use crate::runner::{Live, Runner};
use crate::store::{self, ChannelFile};
use crate::{Channel, Host, whatsapp::WhatsApp};
use omakai_core::CancellationToken;
use omakai_proto::ChannelInfo;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Running {
    file: ChannelFile,
    key: String,
    live: Arc<Mutex<Live>>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub struct Manager {
    host: Arc<dyn Host>,
    dir: PathBuf,
    state_dir: PathBuf,
    running: Mutex<BTreeMap<String, Running>>,
}

impl Manager {
    pub fn new(host: Arc<dyn Host>) -> Arc<Self> {
        Self::in_dirs(host, store::dir(), store::state_dir())
    }

    pub fn in_dirs(host: Arc<dyn Host>, dir: PathBuf, state_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { host, dir, state_dir, running: Mutex::new(BTreeMap::new()) })
    }

    fn connect(&self, name: &str, file: &ChannelFile, key: String) -> Arc<dyn Channel> {
        // `store::check` lets only known kinds through, and WhatsApp is the one there is.
        Arc::new(WhatsApp::new(key, &file.base_url, self.state_dir.join(format!("{name}.cursor"))))
    }

    /// Bring the running channels in line with the files: start new and changed ones, stop
    /// removed and disabled ones, leave the rest alone.
    pub fn reload(&self) {
        let mut wanted = BTreeMap::new();
        for (name, file) in store::load_all(&self.dir) {
            match file {
                Ok(file) if file.enabled => match store::read_key(&self.dir, &name) {
                    Ok(key) => {
                        wanted.insert(name, (file, key));
                    }
                    Err(e) => tracing::warn!(channel = %name, "not started: {e:#}"),
                },
                Ok(_) => {}
                Err(e) => tracing::warn!(channel = %name, "not started: {e:#}"),
            }
        }

        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let mut stopped: BTreeMap<String, tokio::task::JoinHandle<()>> = BTreeMap::new();
        let names: Vec<String> = running.keys().cloned().collect();
        for name in names {
            let keep = running.get(&name).is_some_and(|r| {
                wanted.get(&name).is_some_and(|(file, key)| *file == r.file && *key == r.key)
            });
            if !keep
                && let Some(old) = running.remove(&name)
            {
                old.stop.cancel();
                stopped.insert(name, old.task);
            }
        }
        for (name, (file, key)) in wanted {
            if running.contains_key(&name) {
                continue;
            }
            let live = Arc::new(Mutex::new(Live::default()));
            let stop = CancellationToken::new();
            let runner = Runner {
                name: name.clone(),
                channel: self.connect(&name, &file, key.clone()),
                host: self.host.clone(),
                yolo: file.yolo(),
                session_file: self.state_dir.join(format!("{name}.session")),
                new_session_after: Duration::from_secs(file.new_session_after_hours.max(1).saturating_mul(3600)),
                live: live.clone(),
                max_backoff: Duration::from_secs(60),
            };
            tracing::info!(channel = %name, kind = %file.kind, "channel started");
            let prev = stopped.remove(&name);
            let run_stop = stop.clone();
            let task = tokio::spawn(async move {
                // Wait briefly for the previous runner to exit so two WhatsApp pollers do not
                // collide with HTTP 409 or race on the same cursor/session files.
                if let Some(prev) = prev {
                    let _ = tokio::time::timeout(Duration::from_secs(5), prev).await;
                }
                if !run_stop.is_cancelled() {
                    runner.run(run_stop).await;
                }
            });
            running.insert(name, Running { file, key, live, stop, task });
        }
    }

    /// Every channel file, with what its runner is doing.
    pub fn list(&self) -> Vec<ChannelInfo> {
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        store::load_all(&self.dir)
            .into_iter()
            .map(|(name, file)| match file {
                Ok(file) => {
                    let live = running.get(&name).map(|r| r.live.lock().unwrap_or_else(|p| p.into_inner()).clone());
                    let (state, detail, messages) = match (file.enabled, live) {
                        (false, _) => ("disabled".to_string(), None, 0),
                        (true, Some(live)) => (live.state, live.detail, live.messages),
                        (true, None) => ("not running".to_string(), store::read_key(&self.dir, &name).err().map(|e| format!("{e:#}")), 0),
                    };
                    ChannelInfo { name, kind: file.kind, enabled: file.enabled, approvals: file.approvals, state, detail, messages }
                }
                Err(e) => ChannelInfo { name, state: "broken".into(), detail: Some(format!("{e:#}")), ..ChannelInfo::default() },
            })
            .collect()
    }

    pub fn stop(&self) {
        for r in self.running.lock().unwrap_or_else(|p| p.into_inner()).values() {
            r.stop.cancel();
        }
    }
}
