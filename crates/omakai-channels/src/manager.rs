//! Starts a runner for every enabled channel file, and starts them again when the files change.

use crate::runner::{Live, Runner, split_message};
use crate::store::{self, ChannelFile};
use crate::{Channel, Host, MenuAction, MenuItem, telegram::Telegram, whatsapp::WhatsApp};
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::CancellationToken;
use omakai_proto::{ApprovalMode, ChannelInfo};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum time one proactive outbound message (such as a trigger delivery) may wait on a chat service.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum number of inline link buttons attached to one `omakai channel send` message.
pub const MAX_SEND_BUTTONS: usize = 3;

/// One explicit HTTPS button passed to [`send_buttons_to`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkButton {
    pub label: String,
    pub url: String,
}
/// Maximum time one proactive image upload + send may wait.
const IMAGE_SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum image size accepted by `send_image_to` (10 MiB, within Telegram/WhatsApp limits).
pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum time one proactive file upload + send may wait. A file is larger than a picture.
const FILE_SEND_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum file size accepted by `send_file_to` (50 MiB: what a Telegram bot may upload, and
/// under what WhatsApp takes as a document). The file is held in memory while it is sent.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

fn build_channel(
    file: &ChannelFile,
    key: String,
    cursor: PathBuf,
    native_audio: bool,
    global_mini_app_origins: &[String],
    live_origin: Option<crate::telegram::LiveOriginFn>,
) -> Arc<dyn Channel> {
    match file.kind.as_str() {
        "telegram" => {
            let mut tg = Telegram::new(key, file.chat_id.unwrap_or(0), &file.base_url, cursor)
                .with_native_audio(native_audio)
                .with_mini_app_origins(global_mini_app_origins)
                .with_mini_app_origins(&file.mini_app_origins);
            if let Some(origin_fn) = live_origin {
                tg = tg.with_live_origin(origin_fn);
            }
            Arc::new(tg)
        }
        _ => Arc::new(WhatsApp::new(key, &file.base_url, cursor).with_native_audio(native_audio)),
    }
}

fn load_sibling_telegram_mini_app_origins(channels_dir: &Path) -> Vec<String> {
    channels_dir
        .parent()
        .map(|parent| parent.join("config.toml"))
        .and_then(|cfg_path| omakai_core::Config::load_from(&cfg_path).ok())
        .map(|cfg| cfg.channels.telegram.mini_app_origins)
        .unwrap_or_default()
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
    let global_origins = load_sibling_telegram_mini_app_origins(dir);
    let channel = build_channel(&file, key, cursor, false, &global_origins, None);
    let body = text.trim();
    if body.is_empty() {
        return Ok(());
    }
    deliver(channel.as_ref(), name, body, SEND_TIMEOUT).await
}

/// Validate and send a proactive message carrying up to [`MAX_SEND_BUTTONS`] HTTPS link buttons
/// (`omakai channel send <channel> "<text>" --button-label "<label>" --button-url "<https-url>"`).
pub async fn send_buttons_to(name: &str, text: &str, buttons: &[LinkButton]) -> Result<()> {
    send_buttons_to_in_dirs(&store::dir(), &store::state_dir(), name, text, buttons).await
}

/// [`send_buttons_to`] with explicit config and state directories (for tests).
pub async fn send_buttons_to_in_dirs(
    dir: &Path,
    state_dir: &Path,
    name: &str,
    text: &str,
    buttons: &[LinkButton],
) -> Result<()> {
    store::check_name(name)?;
    if buttons.is_empty() {
        bail!("Provide at least one --button-label and --button-url pair.");
    }
    if buttons.len() > MAX_SEND_BUTTONS {
        bail!("At most {MAX_SEND_BUTTONS} buttons may be attached to one message (got {}).", buttons.len());
    }
    let body = text.trim();
    if body.is_empty() {
        bail!("Give non-empty message text when sending inline buttons.");
    }
    let mut items = Vec::with_capacity(buttons.len());
    for btn in buttons {
        if btn.label.chars().any(char::is_control) {
            bail!("Button label must not contain control characters.");
        }
        let clean_label = crate::telegram::strip_label_spoofing_chars(&btn.label);
        if clean_label.is_empty() {
            bail!("Button label cannot be empty.");
        }
        if clean_label.chars().count() > 64 {
            bail!("Button label `{clean_label}` is longer than 64 characters.");
        }
        let raw_url = btn.url.trim();
        if crate::telegram::has_ambiguous_url_chars(raw_url) {
            bail!("Button URL `{raw_url}` must not contain backslashes, whitespace, or control characters.");
        }
        let parsed = reqwest::Url::parse(raw_url)
            .with_context(|| format!("Button URL `{raw_url}` is not a valid URL"))?;
        let Some(origin) = store::canonical_https_origin(&parsed) else {
            bail!("Button URL `{raw_url}` must use `https://` with a valid host and no embedded credentials.");
        };
        let host_display = origin.strip_prefix("https://").unwrap_or(&origin);
        let suffix = format!("({host_display})");
        let shown_label = if clean_label.ends_with(&suffix) {
            clean_label
        } else {
            format!("{clean_label} {suffix}")
        };
        items.push(MenuItem {
            label: shown_label,
            action: MenuAction::ExternalUrl(parsed.as_str().to_string()),
        });
    }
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
    let global_origins = load_sibling_telegram_mini_app_origins(dir);
    let channel = build_channel(&file, key, cursor, false, &global_origins, None);
    tokio::time::timeout(SEND_TIMEOUT, channel.send_menu(body, &items))
        .await
        .map_err(|_| anyhow!("sending to channel `{name}` took longer than {} s and was stopped. Check the connection and the channel with: omakai channel", SEND_TIMEOUT.as_secs()))?
        .map_err(|e| anyhow!("the message did not reach channel `{name}`: {e}"))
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
    let meta = std::fs::metadata(image_path).with_context(|| format!("cannot read image {}", image_path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file.", image_path.display());
    }
    if meta.len() > MAX_IMAGE_BYTES {
        bail!("Image {} is larger than {} MiB.", image_path.display(), MAX_IMAGE_BYTES / (1024 * 1024));
    }
    let bytes = std::fs::read(image_path).with_context(|| format!("cannot read image {}", image_path.display()))?;
    send_image_bytes_to_in_dirs(dir, state_dir, name, image_path, bytes, caption).await
}

/// Send image bytes the caller already read, under the name of `image_path`. For a caller
/// that checked the file it opened and must send exactly those bytes: nothing is read
/// from `image_path` again.
pub async fn send_image_bytes_to(name: &str, image_path: &Path, bytes: Vec<u8>, caption: &str) -> Result<()> {
    send_image_bytes_to_in_dirs(&store::dir(), &store::state_dir(), name, image_path, bytes, caption).await
}

/// [`send_image_bytes_to`] with explicit config and state directories (for tests).
pub async fn send_image_bytes_to_in_dirs(
    dir: &Path,
    state_dir: &Path,
    name: &str,
    image_path: &Path,
    bytes: Vec<u8>,
    caption: &str,
) -> Result<()> {
    store::check_name(name)?;
    let path = dir.join(format!("{name}.toml"));
    if !path.is_file() {
        bail!("There is no channel named `{name}`. See: omakai channel");
    }
    let file = store::load(&path).with_context(|| format!("channel `{name}` cannot be loaded"))?;
    if !file.enabled {
        bail!("Channel `{name}` is disabled. Enable it with: omakai channel enable {name}");
    }
    if bytes.is_empty() {
        bail!("Image {} is empty.", image_path.display());
    }
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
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
    // WhatsApp enforces a 500 KiB limit on `image/webp`, and Telegram handles JPEG photos more
    // reliably than WebP. Transcode WebP to JPEG when ImageMagick (`magick`) is installed,
    // falling back to the original WebP bytes otherwise.
    let (mime, filename, bytes) = if mime == "image/webp" {
        match transcode_webp_to_jpeg(&bytes).await {
            Some(jpeg) => {
                let stem = image_path.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
                ("image/jpeg", format!("{stem}.jpg"), jpeg)
            }
            None => (mime, filename.to_string(), bytes),
        }
    } else {
        (mime, filename.to_string(), bytes)
    };
    let key = store::read_key(dir, name)?;
    let cursor = state_dir.join(format!("{name}.cursor"));
    let channel = build_channel(&file, key, cursor, false, &[], None);
    tokio::time::timeout(IMAGE_SEND_TIMEOUT, channel.send_image(mime, &filename, &bytes, caption))
        .await
        .map_err(|_| anyhow!("sending image to channel `{name}` timed out after {} s", IMAGE_SEND_TIMEOUT.as_secs()))?
        .map_err(|e| anyhow!("channel `{name}` refused the image: {e}"))?;
    Ok(())
}

/// Transcode WebP bytes to a <=1920px JPEG using `magick` (ImageMagick) over stdin/stdout.
/// Returns `None` if `magick` is unavailable, fails, times out, or produces non-JPEG output.
async fn transcode_webp_to_jpeg(webp: &[u8]) -> Option<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("magick")
        .args(["webp:-", "-resize", "1920x1920>", "-quality", "85", "jpeg:-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input = webp.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    let _ = writer.await;
    if !output.status.success() || output.stdout.len() < 3 || output.stdout[..3] != [0xFF, 0xD8, 0xFF] {
        return None;
    }
    Some(output.stdout)
}

/// Send any file as a document (a PDF, a spreadsheet, an archive) with an optional caption
/// to an enabled channel. The chat shows it under its own file name.
pub async fn send_file_to(name: &str, file_path: &Path, caption: &str) -> Result<()> {
    send_file_to_in_dirs(&store::dir(), &store::state_dir(), name, file_path, caption).await
}

/// [`send_file_to`] with explicit config and state directories (for tests).
pub async fn send_file_to_in_dirs(dir: &Path, state_dir: &Path, name: &str, file_path: &Path, caption: &str) -> Result<()> {
    let meta = std::fs::metadata(file_path).with_context(|| format!("cannot read file {}", file_path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file. To send a folder, pack it first: tar -czf <name>.tar.gz <folder>", file_path.display());
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("File {} is larger than {} MiB, the most a channel takes.", file_path.display(), MAX_FILE_BYTES / (1024 * 1024));
    }
    let bytes = std::fs::read(file_path).with_context(|| format!("cannot read file {}", file_path.display()))?;
    send_file_bytes_to_in_dirs(dir, state_dir, name, file_path, bytes, caption).await
}

/// Send file bytes the caller already read, as a document under the name of `file_path`.
/// For a caller that checked the file it opened and must send exactly those bytes: nothing
/// is read from `file_path` again.
pub async fn send_file_bytes_to(name: &str, file_path: &Path, bytes: Vec<u8>, caption: &str) -> Result<()> {
    send_file_bytes_to_in_dirs(&store::dir(), &store::state_dir(), name, file_path, bytes, caption).await
}

/// [`send_file_bytes_to`] with explicit config and state directories (for tests).
pub async fn send_file_bytes_to_in_dirs(
    dir: &Path,
    state_dir: &Path,
    name: &str,
    file_path: &Path,
    bytes: Vec<u8>,
    caption: &str,
) -> Result<()> {
    store::check_name(name)?;
    let path = dir.join(format!("{name}.toml"));
    if !path.is_file() {
        bail!("There is no channel named `{name}`. See: omakai channel");
    }
    let file = store::load(&path).with_context(|| format!("channel `{name}` cannot be loaded"))?;
    if !file.enabled {
        bail!("Channel `{name}` is disabled. Enable it with: omakai channel enable {name}");
    }
    if bytes.is_empty() {
        bail!("File {} is empty.", file_path.display());
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("File {} is larger than {} MiB, the most a channel takes.", file_path.display(), MAX_FILE_BYTES / (1024 * 1024));
    }
    let Some(filename) = file_path.file_name().and_then(|n| n.to_str()) else {
        bail!("The name of {} cannot be shown in a chat. Rename the file and send it again.", file_path.display());
    };
    let mime = file_mime(file_path);
    let key = store::read_key(dir, name)?;
    let cursor = state_dir.join(format!("{name}.cursor"));
    let channel = build_channel(&file, key, cursor, false, &[], None);
    tokio::time::timeout(FILE_SEND_TIMEOUT, channel.send_file(mime, filename, &bytes, caption))
        .await
        .map_err(|_| anyhow!("sending the file to channel `{name}` took longer than {} s and was stopped. Check the connection and the channel with: omakai channel", FILE_SEND_TIMEOUT.as_secs()))?
        .map_err(|e| anyhow!("channel `{name}` did not take the file: {e}"))?;
    Ok(())
}

/// The type a chat service is told a file has, from its extension. A service uses it to
/// pick an icon and a viewer; a type it does not know is sent as plain bytes.
fn file_mime(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

struct Running {
    file: ChannelFile,
    key: String,
    global_mini_app_origins: Vec<String>,
    channel: tokio::sync::watch::Receiver<Option<Arc<dyn Channel>>>,
    live: Arc<Mutex<Live>>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// True when two channel files match in every non-approval setting (so a writable
/// `approvals` change can be applied in-place without stopping the runner).
fn non_approval_eq(a: &ChannelFile, b: &ChannelFile) -> bool {
    a.kind == b.kind
        && a.enabled == b.enabled
        && a.chat_id == b.chat_id
        && a.new_session_after_hours == b.new_session_after_hours
        && a.base_url == b.base_url
        && a.previews == b.previews
        && a.mini_app_origins == b.mini_app_origins
}

/// The conversation a live viewer started its turn in. A late reply must never undo /new.
pub struct WebSession {
    pub id: Option<String>,
    pub asking: omakai_proto::Asking,
    path: PathBuf,
    live: Arc<Mutex<Live>>,
    generation: u64,
}

impl WebSession {
    pub fn remember(&self, id: &str) -> std::io::Result<()> {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.remember(&self.path, self.generation, id)
    }
}

fn writable_channel(dir: &Path, name: &str) -> Result<ChannelFile> {
    store::check_name(name)?;
    let file = store::load(&dir.join(format!("{name}.toml")))?;
    if !file.enabled || file.read_only() {
        bail!("the channel is disabled or read-only");
    }
    Ok(file)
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

    pub fn web_session(&self, name: &str) -> Result<WebSession> {
        store::check_name(name)?;
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let entry = running.get(name).context("channel is no longer running")?;
        let live = entry.live.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.state_dir.join(format!("{name}.session"));
        let id = std::fs::read_to_string(&path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let file = store::load(&self.dir.join(format!("{name}.toml")))?;
        if !file.enabled || entry.stop.is_cancelled() {
            bail!("channel is no longer running");
        }
        let asking = live.asking(file.read_only() || entry.file.read_only(), entry.file.mode());
        Ok(WebSession { id, asking, path, live: entry.live.clone(), generation: live.generation })
    }

    fn with_live(&self, name: &str, update: impl FnOnce(&mut Live, &Path) -> Result<()>) -> Result<()> {
        store::check_name(name)?;
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.state_dir.join(format!("{name}.session"));
        match running.get(name) {
            Some(entry) => update(&mut entry.live.lock().unwrap_or_else(|p| p.into_inner()), &path),
            None => update(&mut Live::default(), &path),
        }
    }

    pub fn forget_session(&self, name: &str) -> Result<()> {
        self.with_live(name, |live, path| {
            live.forget_session(path, self.host.as_ref())?;
            self.host.revoke_artifact_links(name);
            Ok(())
        })
    }

    /// Current effective approval mode string for `name` (`ask`, `auto`, `bypass`, or `read-only`),
    /// checking disk first so a `read_only` lockdown is never bypassed and reading the live
    /// runner state when writable.
    pub fn channel_approvals(&self, name: &str) -> Option<String> {
        store::check_name(name).ok()?;
        let path = self.dir.join(format!("{name}.toml"));
        let file = store::load(&path).ok()?;
        if file.read_only() {
            return Some("read-only".into());
        }
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = running.get(name) {
            if entry.file.read_only() {
                return Some("read-only".into());
            }
            let live = entry.live.lock().unwrap_or_else(|p| p.into_inner());
            return Some(live.mode_override.unwrap_or(entry.file.mode()).as_str().into());
        }
        Some(file.approvals)
    }

    /// Update a writable channel's approval mode (`ask`, `auto`, or `bypass`) on disk and in the
    /// live `Runner` in-place, without restarting the runner, aborting any running turn, or
    /// ending the channel's `/s/<token>` live view. Refuses `read_only` channels before mutating
    /// anything.
    pub fn set_channel_approvals(&self, name: &str, next: ApprovalMode) -> Result<ApprovalMode, String> {
        self.with_live(name, |live, path| {
            let old = writable_channel(&self.dir, name)?;
            let mut file = old.clone();
            file.approvals = next.as_str().into();
            store::save(&self.dir, name, &file)?;
            if (old.mode() != next || live.mode_override.is_some_and(|mode| mode != next))
                && let Err(e) = live.forget_session(path, self.host.as_ref())
            {
                store::save(&self.dir, name, &old).context("could not restore the previous channel mode")?;
                return Err(e.into());
            }
            live.mode_override = Some(next);
            Ok(())
        }).map_err(|e| format!("Could not change channel `{name}`: {e:#}"))?;
        Ok(next)
    }

    /// Bring the running channels in line with the files: start new and changed ones, stop
    /// removed and disabled ones, apply writable approval mode edits in-place, and leave
    /// the rest alone.
    pub fn reload(&self) {
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let mut global_mini_app_origins = self.host.global_telegram_mini_app_origins();
        if global_mini_app_origins.is_empty() {
            global_mini_app_origins = load_sibling_telegram_mini_app_origins(&self.dir);
        }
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

        let mut stopped: BTreeMap<String, tokio::task::JoinHandle<()>> = BTreeMap::new();
        let names: Vec<String> = running.keys().cloned().collect();
        for name in names {
            let mut keep = false;
            if let (Some(r), Some((file, key))) = (running.get_mut(&name), wanted.get(&name)) {
                let mut live = r.live.lock().unwrap_or_else(|p| p.into_inner());
                let current = live.mode_override.unwrap_or(r.file.mode());
                let same_globals = r.global_mini_app_origins == global_mini_app_origins;
                if *file == r.file && *key == r.key && same_globals && current == file.mode() {
                    keep = true;
                } else if *key == r.key
                    && same_globals
                    && non_approval_eq(file, &r.file)
                    && !r.file.read_only()
                    && !file.read_only()
                    && let Some(next) = ApprovalMode::parse(&file.approvals)
                {
                    // Only writable approval mode changed: update live runner in-place without
                    // restarting it, aborting active turns, or killing `/s/<token>`.
                    r.file.approvals = file.approvals.clone();
                    if current != next
                        && let Err(e) = live.forget_session(&self.state_dir.join(format!("{name}.session")), self.host.as_ref())
                    {
                        tracing::warn!(channel = %name, "cannot clear the old conversation: {e}");
                    }
                    live.mode_override = Some(next);
                    keep = true;
                }
            }
            if !keep
                && let Some(old) = running.remove(&name)
            {
                // If approval mode changed (e.g. ask -> read_only), clear the saved session so
                // previously session-allowed commands cannot carry over into the new mode.
                let mut live = old.live.lock().unwrap_or_else(|p| p.into_inner());
                let current = live.mode_override.map(ApprovalMode::as_str).unwrap_or(&old.file.approvals);
                if wanted.get(&name).is_some_and(|(new_file, _)| new_file.approvals != current)
                    && let Err(e) = live.forget_session(&self.state_dir.join(format!("{name}.session")), self.host.as_ref())
                {
                    tracing::warn!(channel = %name, "cannot clear the old conversation: {e}");
                }
                // Even a key-only replacement must fence replies from the retired runner.
                live.generation += 1;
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
            let host_for_origin = self.host.clone();
            let cursor = self.state_dir.join(format!("{name}.cursor"));
            let (chan_tx, chan_rx) = tokio::sync::watch::channel::<Option<Arc<dyn Channel>>>(None);
            let config_dir = self.dir.clone();
            let state_dir = self.state_dir.clone();
            let run_name = name.clone();
            let run_file = file.clone();
            let run_key = key.clone();
            let run_globals = global_mini_app_origins.clone();
            let run_live = live.clone();
            let task = tokio::spawn(async move {
                // Wait for the previous runner to exit completely BEFORE calling `build_channel`,
                // so `Telegram::new` / `WhatsApp::new` reads the latest saved cursor offset from disk
                // and two pollers never collide with HTTP 409.
                if let Some(prev) = prev {
                    let _ = prev.await;
                }
                if run_stop.is_cancelled() {
                    return;
                }
                let run_channel = build_channel(
                    &run_file,
                    run_key,
                    cursor,
                    host.native_audio(),
                    &run_globals,
                    Some(Arc::new(move || host_for_origin.live_public_origin())),
                );
                let _ = chan_tx.send(Some(run_channel.clone()));
                let session_file = state_dir.join(format!("{run_name}.session"));
                let save_name = run_name.clone();
                let on_mode = Arc::new(move |next: ApprovalMode| -> Result<(), String> {
                    let mut file = writable_channel(&config_dir, &save_name).map_err(|e| format!("{e:#}"))?;
                    file.approvals = next.as_str().into();
                    store::save(&config_dir, &save_name, &file).map_err(|e| format!("{e:#}"))?;
                    Ok(())
                });
                let runner = Runner {
                    name: run_name,
                    channel: run_channel,
                    host,
                    mode: run_file.mode(),
                    read_only: run_file.read_only(),
                    previews: run_file.previews,
                    session_file,
                    new_session_after: Duration::from_secs(run_file.new_session_after_hours.max(1).saturating_mul(3600)),
                    live: run_live,
                    max_backoff: Duration::from_secs(60),
                    on_mode: Some(on_mode),
                };
                runner.run(run_stop).await;
            });
            running.insert(
                name,
                Running {
                    file,
                    key,
                    global_mini_app_origins: global_mini_app_origins.clone(),
                    channel: chan_rx,
                    live,
                    stop,
                    task,
                },
            );
        }
    }

    /// Deliver an interactive `"Open live browser"` card directly through the running writable
    /// channel `name` (used by `browser__share_live` so the single-conversation `<token>` URL
    /// never passes through model tool output or session storage).
    pub async fn send_live_browser_card(&self, name: &str, url: &str, watch_only: bool) -> Result<(), String> {
        let (mut channel_rx, live) = {
            let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
            let entry = running.get(name).ok_or_else(|| format!("Channel `{name}` is not running."))?;
            if !entry.file.enabled || entry.file.read_only() || entry.stop.is_cancelled() {
                return Err(format!("Channel `{name}` is read-only or disabled."));
            }
            (entry.channel.clone(), entry.live.clone())
        };
        let file = store::load(&self.dir.join(format!("{name}.toml")))
            .map_err(|e| format!("Could not read channel `{name}`: {e:#}"))?;
        if !file.enabled || file.read_only() {
            return Err(format!("Channel `{name}` is read-only or disabled."));
        }
        let items = vec![MenuItem {
            label: "Open live browser".into(),
            action: MenuAction::OpenUrl(url.to_string()),
        }];
        let header = if watch_only {
            "Live browser (watch-only — remote takeover is off):"
        } else {
            "Live browser — watch, approve, or take control:"
        };
        let send_fut = async move {
            let channel = loop {
                if let Some(ch) = channel_rx.borrow().clone() {
                    break ch;
                }
                channel_rx
                    .changed()
                    .await
                    .map_err(|_| format!("Channel `{name}` stopped before delivering live browser link."))?;
            };
            channel
                .send_menu(header, &items)
                .await
                .map_err(|_| format!("Could not deliver live browser link to `{name}`."))
        };
        tokio::time::timeout(SEND_TIMEOUT, send_fut)
            .await
            .map_err(|_| format!("Sending live browser link to `{name}` timed out."))??;
        live.lock().unwrap_or_else(|p| p.into_inner()).live_link_sent = true;
        Ok(())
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

    #[tokio::test]
    async fn reload_waits_for_previous_runner_exit_before_reading_cursor_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct ShutdownCursorHost {
            cursor_path: PathBuf,
        }
        #[async_trait]
        impl Host for ShutdownCursorHost {
            async fn prompt(
                &self,
                _channel: &str,
                _params: omakai_proto::PromptParams,
                _events: tokio::sync::mpsc::Sender<omakai_proto::Event>,
                _cancel: CancellationToken,
            ) -> std::result::Result<omakai_proto::Reply, String> {
                Ok(omakai_proto::Reply::Ok)
            }
            fn answer(&self, _approval_id: &str, _decision: omakai_proto::Decision) -> bool {
                false
            }
            fn revoke_artifact_links(&self, _channel: &str) {
                // Runs inside the old runner task just before `prev.await` completes (well AFTER
                // `Manager::reload()` has returned synchronously!).
                std::fs::write(&self.cursor_path, r#"{"offset":42}"#).unwrap();
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_offsets: Arc<Mutex<Vec<Option<i64>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = seen_offsets.clone();
        let first_in_flight = Arc::new(tokio::sync::Notify::new());
        let first_in_flight_srv = first_in_flight.clone();

        let srv = tokio::spawn(async move {
            let mut call_num = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                call_num += 1;
                let this_call = call_num;
                let seen_srv = seen_srv.clone();
                let first_in_flight_srv = first_in_flight_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let offset = serde_json::from_str::<serde_json::Value>(body_str)
                        .ok()
                        .and_then(|v| v.get("offset").and_then(serde_json::Value::as_i64));
                    seen_srv.lock().unwrap().push(offset);

                    if this_call == 1 {
                        first_in_flight_srv.notify_one();
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    let resp_body = r#"{"ok":true,"result":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let ch_dir = dir.path().join("channels");
        let st_dir = dir.path().join("state");
        std::fs::create_dir_all(&st_dir).unwrap();
        let cursor_path = st_dir.join("tg.cursor");
        std::fs::write(&cursor_path, r#"{"offset":10}"#).unwrap();

        let mut file = ChannelFile {
            kind: "telegram".into(),
            enabled: true,
            approvals: "ask".into(),
            chat_id: Some(4242),
            base_url: format!("http://{addr}"),
            previews: false,
            ..Default::default()
        };
        store::save(&ch_dir, "tg", &file).unwrap();
        store::save_key(&ch_dir, "tg", "tok-1").unwrap();

        let mgr = Manager::in_dirs(Arc::new(ShutdownCursorHost { cursor_path }), ch_dir.clone(), st_dir);
        mgr.reload();
        tokio::time::timeout(Duration::from_secs(2), first_in_flight.notified()).await.unwrap();

        // Trigger a channel reload: `ShutdownCursorHost::revoke_artifact_links` writes offset 42
        // asynchronously as the old runner exits, AFTER `mgr.reload()` has already returned.
        file.previews = true;
        store::save(&ch_dir, "tg", &file).unwrap();
        mgr.reload();

        // Wait for the reloaded runner's first getUpdates call.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while seen_offsets.lock().unwrap().len() < 2 {
            assert!(tokio::time::Instant::now() < deadline, "reloaded runner never polled");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        mgr.stop();
        srv.abort();

        let offsets = seen_offsets.lock().unwrap().clone();
        assert_eq!(offsets[0], Some(10));
        assert_eq!(
            offsets[1],
            Some(42),
            "reloaded runner must construct Telegram AFTER prev.await so it reads offset 42, not stale 10"
        );
    }
}
