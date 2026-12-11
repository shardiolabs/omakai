//! Starts a runner for every enabled channel file, and starts them again when the files change.

use crate::runner::{Live, Runner, split_message};
use crate::store::{self, ChannelFile};
use crate::{Channel, Host, telegram::Telegram, whatsapp::WhatsApp};
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::CancellationToken;
use omakai_proto::ChannelInfo;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum time one proactive outbound message (such as a trigger delivery) may wait on a chat service.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time one proactive image upload + send may wait.
const IMAGE_SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum image size accepted by `send_image_to` (10 MiB, within Telegram/WhatsApp limits).
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

fn build_channel(file: &ChannelFile, key: String, cursor: PathBuf) -> Arc<dyn Channel> {
    match file.kind.as_str() {
        "telegram" => Arc::new(Telegram::new(key, file.chat_id.unwrap_or(0), &file.base_url, cursor)),
        _ => Arc::new(WhatsApp::new(key, &file.base_url, cursor)),
    }
}

/// Send one proactive message (e.g. a trigger result) to a configured, enabled channel.
/// Independent of the daemon's inbound polling loop: sends directly using the channel's
/// stored config and key, splitting long messages to the service's limit.
pub async fn send_to(name: &str, text: &str) -> Result<()> {
    send_to_in_dirs(&store::dir(), &store::state_dir(), name, text).await
}

/// [`send_to`] with explicit config and state directories (for tests).
pub async fn send_to_in_dirs(dir: &Path, state_dir: &Path, name: &str, text: &str) -> Result<()> {
    store::check_name(name)?;
    let path = dir.join(format!("{name}.toml"));
    if !path.is_file() {
        bail!("There is no channel named `{name}`. See: omakai channel");
    }
    let file = store::load(&path).with_context(|| format!("channel `{name}` cannot be loaded"))?;
    if !file.enabled {
        bail!("Channel `{name}` is disabled. Enable it with: omakai channel enable {name}");
    }
    let key = store::read_key(dir, name)?;
    let cursor = state_dir.join(format!("{name}.cursor"));
    let channel = build_channel(&file, key, cursor);
    let body = text.trim();
    if body.is_empty() {
        return Ok(());
    }
    deliver(channel.as_ref(), name, body, SEND_TIMEOUT).await
}

/// Send every part of `body` within `limit`. The limit covers the whole message, however
/// many parts it is split into: a trigger tick must not wait once per part.
async fn deliver(channel: &dyn Channel, name: &str, body: &str, limit: Duration) -> Result<()> {
    let parts = split_message(body, channel.max_len());
    let all = async {
        for part in &parts {
            channel.send(part).await?;
        }
        Ok::<(), crate::ChannelError>(())
    };
    tokio::time::timeout(limit, all)
        .await
        .map_err(|_| anyhow!("sending to channel `{name}` took longer than {} s and was stopped. Check the connection and the channel with: omakai channel", limit.as_secs()))?
        .map_err(|e| anyhow!("the message did not reach channel `{name}`: {e}"))
}

/// Send an image file (PNG, JPEG, or WebP) with an optional caption to an enabled channel.
pub async fn send_image_to(name: &str, image_path: &Path, caption: &str) -> Result<()> {
    send_image_to_in_dirs(&store::dir(), &store::state_dir(), name, image_path, caption).await
}

/// [`send_image_to`] with explicit config and state directories (for tests).
pub async fn send_image_to_in_dirs(dir: &Path, state_dir: &Path, name: &str, image_path: &Path, caption: &str) -> Result<()> {
    store::check_name(name)?;
    let path = dir.join(format!("{name}.toml"));
    if !path.is_file() {
        bail!("There is no channel named `{name}`. See: omakai channel");
    }
    let file = store::load(&path).with_context(|| format!("channel `{name}` cannot be loaded"))?;
    if !file.enabled {
        bail!("Channel `{name}` is disabled. Enable it with: omakai channel enable {name}");
    }
    let meta = std::fs::metadata(image_path).with_context(|| format!("cannot read image {}", image_path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file.", image_path.display());
    }
    if meta.len() == 0 {
        bail!("Image {} is empty.", image_path.display());
    }
    if meta.len() > MAX_IMAGE_BYTES {
        bail!("Image {} is larger than {} MiB.", image_path.display(), MAX_IMAGE_BYTES / (1024 * 1024));
    }
    let ext = image_path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => bail!("Unsupported image format `{}`: use .png, .jpg, or .webp.", image_path.display()),
    };
    let filename = image_path.file_name().and_then(|n| n.to_str()).unwrap_or("image.png");
    let bytes = std::fs::read(image_path).with_context(|| format!("cannot read image {}", image_path.display()))?;
    let key = store::read_key(dir, name)?;
    let cursor = state_dir.join(format!("{name}.cursor"));
    let channel = build_channel(&file, key, cursor);
    tokio::time::timeout(IMAGE_SEND_TIMEOUT, channel.send_image(mime, filename, &bytes, caption))
        .await
        .map_err(|_| anyhow!("sending image to channel `{name}` timed out after {} s", IMAGE_SEND_TIMEOUT.as_secs()))?
        .map_err(|e| anyhow!("channel `{name}` refused the image: {e}"))?;
    Ok(())
}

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
                // If approval mode changed (e.g. ask -> read_only), clear the saved session so
                // previously session-allowed commands cannot carry over into the new mode.
                if wanted.get(&name).is_some_and(|(new_file, _)| new_file.approvals != old.file.approvals) {
                    let _ = std::fs::remove_file(self.state_dir.join(format!("{name}.session")));
                }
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
            tracing::info!(channel = %name, kind = %file.kind, "channel started");
            let prev = stopped.remove(&name);
            let run_stop = stop.clone();
            let host = self.host.clone();
            let state_dir = self.state_dir.clone();
            let run_name = name.clone();
            let run_file = file.clone();
            let run_key = key.clone();
            let run_live = live.clone();
            let task = tokio::spawn(async move {
                // Wait for the previous runner to exit completely before constructing the new
                // channel so two pollers never collide with HTTP 409 and the new channel reads
                // the cursor after the old runner's final save.
                if let Some(prev) = prev {
                    let _ = prev.await;
                }
                if run_stop.is_cancelled() {
                    return;
                }
                let cursor = state_dir.join(format!("{run_name}.cursor"));
                let channel = build_channel(&run_file, run_key, cursor);
                let session_file = state_dir.join(format!("{run_name}.session"));
                let runner = Runner {
                    name: run_name,
                    channel,
                    host,
                    yolo: run_file.yolo(),
                    read_only: run_file.read_only(),
                    previews: run_file.previews,
                    session_file,
                    new_session_after: Duration::from_secs(run_file.new_session_after_hours.max(1).saturating_mul(3600)),
                    live: run_live,
                    max_backoff: Duration::from_secs(60),
                };
                runner.run(run_stop).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChannelError;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A service that takes a while over every message and takes ten characters at a time.
    struct Slow {
        each: Duration,
        sent: AtomicUsize,
    }

    #[async_trait]
    impl Channel for Slow {
        async fn receive(&self) -> Result<Vec<crate::Inbound>, ChannelError> {
            Ok(Vec::new())
        }
        async fn send(&self, _text: &str) -> Result<(), ChannelError> {
            tokio::time::sleep(self.each).await;
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn max_len(&self) -> usize {
            10
        }
    }

    #[tokio::test]
    async fn the_time_limit_covers_every_part_of_a_long_message() {
        let body = "one two three four five six seven eight nine ten eleven twelve";
        let parts = split_message(body, 10).len();
        assert!(parts > 3);

        // Each part alone fits the limit; all of them together do not.
        let slow = Slow { each: Duration::from_millis(200), sent: AtomicUsize::new(0) };
        let err = deliver(&slow, "telegram", body, Duration::from_millis(500)).await.unwrap_err();
        assert!(err.to_string().contains("took longer than"), "{err}");
        assert!(slow.sent.load(Ordering::SeqCst) < parts);

        let quick = Slow { each: Duration::from_millis(1), sent: AtomicUsize::new(0) };
        deliver(&quick, "telegram", body, Duration::from_secs(30)).await.unwrap();
        assert_eq!(quick.sent.load(Ordering::SeqCst), parts);
    }
}
