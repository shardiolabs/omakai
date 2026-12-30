//! Channel files: `~/.config/omakai/channels/<name>.toml`, with the service's key beside
//! it in `<name>.key`, readable by the user only.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const KINDS: [&str; 2] = ["whatsapp", "telegram"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelFile {
    pub kind: String,
    pub enabled: bool,
    /// `ask`: ask in chat unless the desktop mode answers.
    /// `auto`: the configured decision model decides when to ask.
    /// `bypass`: skip ordinary prompts for this channel.
    /// `read_only`: every state-changing tool call is denied automatically.
    pub approvals: String,
    /// Telegram: numeric chat/user ID allowed to talk to this computer. Ignored for WhatsApp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<i64>,
    /// A conversation left alone this long starts fresh, so it cannot outgrow the model.
    pub new_session_after_hours: u64,
    /// Another address for the service; empty for its own.
    pub base_url: String,
    /// While the agent works in the browser, send the chat a picture of the page. Off unless
    /// asked for: the browser keeps its logins, and a picture leaves the machine. Written
    /// only when on, so a file without it is still read by an older daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub previews: bool,
    /// Exact `https://host[:port]` origins allowed to open inside Telegram Mini App (`web_app`)
    /// buttons in private chats. Automatically added to `[browser] blocked_origins` so agent
    /// browser tools cannot drive those origins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mini_app_origins: Vec<String>,
}

impl Default for ChannelFile {
    fn default() -> Self {
        Self {
            kind: String::new(),
            enabled: true,
            approvals: "ask".into(),
            chat_id: None,
            new_session_after_hours: 4,
            base_url: String::new(),
            previews: false,
            mini_app_origins: Vec::new(),
        }
    }
}

impl ChannelFile {
    pub fn mode(&self) -> omakai_proto::ApprovalMode {
        omakai_proto::ApprovalMode::parse(&self.approvals).unwrap_or_default()
    }

    pub fn read_only(&self) -> bool {
        self.approvals == "read_only"
    }
}

pub fn dir() -> PathBuf {
    omakai_core::paths::config_dir().join("channels")
}

pub fn state_dir() -> PathBuf {
    omakai_core::paths::state_dir().join("channels")
}

/// Names double as file names and are typed in commands.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !name.starts_with('-');
    if !ok {
        bail!("A channel name is lowercase letters, digits and dashes, such as `whatsapp`. `{name}` is not.");
    }
    Ok(())
}

pub fn check(file: &ChannelFile) -> Result<()> {
    if !KINDS.contains(&file.kind.as_str()) {
        bail!("Unknown channel kind `{}`. Known: {}.", file.kind, KINDS.join(", "));
    }
    if !["ask", "auto", "bypass", "read_only"].contains(&file.approvals.as_str()) {
        bail!("`approvals` is `ask`, `auto`, `bypass`, or `read_only`, not `{}`.", file.approvals);
    }
    if file.kind == "telegram" && !file.chat_id.is_some_and(|id| id > 0) {
        bail!("A Telegram channel requires a positive `--chat-id <ID>` (your numeric Telegram user ID for a private chat) so nobody else can control this computer.");
    }
    for origin in &file.mini_app_origins {
        parse_mini_app_origin(origin)?;
    }
    Ok(())
}

/// Parse and canonicalize an exact `https://host[:port]` origin for `mini_app_origins`.
/// Rejects `http://`, wildcards, backslashes, userinfo, paths, queries, and fragments,
/// and normalizes trailing DNS dots (`https://app.example.com.` -> `https://app.example.com`).
pub fn parse_mini_app_origin(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("`mini_app_origins` entry cannot be empty.");
    }
    if trimmed.contains('*')
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("`mini_app_origins` entry `{trimmed}` must be an exact origin without wildcards, backslashes, or whitespace.");
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        bail!("`mini_app_origins` entry `{trimmed}` must start with `https://`.");
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        bail!(
            "`mini_app_origins` entry `{trimmed}` must be `https://host` (plus optional `:port`) with no path, query, fragment, or credentials."
        );
    }
    let parsed = reqwest::Url::parse(trimmed)
        .with_context(|| format!("`mini_app_origins` entry `{trimmed}` is not a valid URL"))?;
    if parsed.scheme() != "https" {
        bail!("`mini_app_origins` entry `{trimmed}` must use `https://`, not `{}://`.", parsed.scheme());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("`mini_app_origins` entry `{trimmed}` must not contain embedded credentials.");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("`mini_app_origins` entry `{trimmed}` must not contain a query string or fragment.");
    }
    let Some(host) = parsed.host_str() else {
        bail!("`mini_app_origins` entry `{trimmed}` has no host.");
    };
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lower.is_empty() {
        bail!("`mini_app_origins` entry `{trimmed}` has no host.");
    }
    Ok(match parsed.port() {
        Some(port) if port != 443 => format!("https://{host_lower}:{port}"),
        _ => format!("https://{host_lower}"),
    })
}

/// Canonical `https://host[:port]` origin extracted from a full `https://` URL.
pub fn canonical_https_origin(url: &reqwest::Url) -> Option<String> {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) if port != 443 => format!("https://{host}:{port}"),
        _ => format!("https://{host}"),
    })
}

/// Collect canonical `mini_app_origins` across every valid channel file in `dir` so
/// `[browser] blocked_origins` automatically isolates all configured Mini App origins.
pub fn collect_all_mini_app_origins(dir: &Path) -> Vec<String> {
    collect_all_mini_app_origins_with(dir, &[])
}

/// Collect canonical `mini_app_origins` across every valid channel file in `dir`, unioned
/// with global `[channels.telegram] mini_app_origins` from `config.toml`.
pub fn collect_all_mini_app_origins_with(dir: &Path, extra: &[String]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for raw in extra {
        if let Ok(origin) = parse_mini_app_origin(raw) {
            set.insert(origin);
        }
    }
    for (_, res) in load_all(dir) {
        if let Ok(file) = res {
            for raw in &file.mini_app_origins {
                if let Ok(origin) = parse_mini_app_origin(raw) {
                    set.insert(origin);
                }
            }
        }
    }
    set.into_iter().collect()
}

/// Validate `base_url` when saving new or edited channel files. Kept out of `load` so
/// existing configs (such as LAN addresses) keep loading.
pub fn check_base_url(base_url: &str) -> Result<()> {
    if !base_url.trim().is_empty() {
        let parsed = reqwest::Url::parse(base_url.trim())
            .with_context(|| format!("`base_url` is not a valid URL: `{base_url}`"))?;
        let is_loopback = parsed.host_str().is_some_and(|h| {
            let bare = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(h);
            bare.eq_ignore_ascii_case("localhost")
                || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        });
        match parsed.scheme() {
            "https" => {}
            "http" if is_loopback => {}
            other => bail!("`base_url` must use https:// (or http:// on loopback), not `{other}://`."),
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("`base_url` must not contain embedded credentials.");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            bail!("`base_url` must not contain a query string or fragment.");
        }
    }
    Ok(())
}

/// Every channel file in `dir`, by name. A file that cannot be read is returned with its error.
pub fn load_all(dir: &Path) -> Vec<(String, Result<ChannelFile>)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if check_name(&name).is_err() {
            continue;
        }
        out.push((name, load(&path)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn load(path: &Path) -> Result<ChannelFile> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let file: ChannelFile = toml::from_str(&text).with_context(|| format!("{} is not a valid channel file", path.display()))?;
    check(&file)?;
    Ok(file)
}

/// Write a file atomically with mode 0600 inside a 0700 directory (no world-readable TOCTOU window).
pub(crate) fn write_private_atomic(dir: &Path, path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;

    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("channel");
    let tmp = dir.join(format!(".{stem}.{}.{n}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", path.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", path.display()));
    }
    Ok(())
}

pub fn save(dir: &Path, name: &str, file: &ChannelFile) -> Result<()> {
    check_name(name)?;
    check(file)?;
    check_base_url(&file.base_url)?;
    let path = dir.join(format!("{name}.toml"));
    write_private_atomic(dir, &path, &toml::to_string(file)?)
}

pub fn key_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.key"))
}

/// Keep the key where only the user can read it (created atomically with mode 0600).
pub fn save_key(dir: &Path, name: &str, key: &str) -> Result<()> {
    check_name(name)?;
    let key = key.trim();
    if key.is_empty() {
        bail!("The key is empty.");
    }
    let path = key_path(dir, name);
    write_private_atomic(dir, &path, &format!("{key}\n"))
}

pub fn read_key(dir: &Path, name: &str) -> Result<String> {
    let path = key_path(dir, name);
    let key = std::fs::read_to_string(&path).with_context(|| format!("cannot read the key in {}", path.display()))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("{} is empty.", path.display());
    }
    Ok(key)
}

/// Remove the channel's file and key, and what was remembered about its conversation in
/// `state`. False when there was no such channel.
pub fn remove(dir: &Path, state: &Path, name: &str) -> Result<bool> {
    check_name(name)?;
    let path = dir.join(format!("{name}.toml"));
    let existed = path.exists();
    for file in [path, key_path(dir, name), state.join(format!("{name}.cursor")), state.join(format!("{name}.session"))] {
        if file.exists() {
            std::fs::remove_file(&file).with_context(|| format!("cannot remove {}", file.display()))?;
        }
    }
    Ok(existed)
}

#[cfg(unix)]
#[cfg(test)]
mod perm_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn channel_files_and_directory_are_created_private_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let channels = dir.path().join("channels");
        save(&channels, "whatsapp", &ChannelFile { kind: "whatsapp".into(), ..ChannelFile::default() }).unwrap();
        save_key(&channels, "whatsapp", "secret-token").unwrap();

        assert_eq!(std::fs::metadata(&channels).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(channels.join("whatsapp.toml")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(channels.join("whatsapp.key")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_key(&channels, "whatsapp").unwrap(), "secret-token");
    }
}
