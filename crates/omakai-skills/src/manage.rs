//! Installing, removing, inspecting companion files and persisting disabled skills.

use crate::frontmatter::{self, NAME_RULE, valid_name};
use anyhow::{Context, Result, anyhow, bail};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Maximum bytes accepted when downloading a remote `SKILL.md` over HTTP(S).
const MAX_HTTP_SKILL_BYTES: usize = 64 * 1024;
/// Maximum bytes read from a local `SKILL.md` before frontmatter/body validation.
const MAX_LOCAL_SKILL_MD_BYTES: u64 = 256 * 1024;
/// Safety caps when installing a local skill directory with companion files.
const MAX_COMPANION_FILES: usize = 64;
const MAX_COMPANION_BYTES: usize = 2 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 8;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) struct FetchedSkill {
    pub skill_md: String,
    /// Relative paths (only normal components) and raw bytes of companion files.
    pub files: Vec<(PathBuf, Vec<u8>)>,
}

/// Collect sorted relative paths (using `/` separators) of companion files inside a skill
/// directory, excluding `SKILL.md`, symlinks and hidden/VCS entries.
pub(crate) fn collect_companion_files(skill_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    walk_companion_names(skill_dir, Path::new(""), 0, &mut out);
    out.sort();
    out
}

fn walk_companion_names(root: &Path, rel: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH || out.len() >= 128 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else { return };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if is_skipped_entry(name_str, depth == 0) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let next_rel = if rel.as_os_str().is_empty() { PathBuf::from(name_str) } else { rel.join(name_str) };
        if ft.is_dir() {
            walk_companion_names(root, &next_rel, depth + 1, out);
        } else if ft.is_file() {
            let display = next_rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(part) => part.to_str(),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/");
            if !display.is_empty() {
                out.push(display);
                if out.len() >= 128 {
                    return;
                }
            }
        }
    }
}

/// An error with its cause inside the first sentence and what to do after it: a message
/// reads "what happened: why. What to do.", not "what happened. What to do.: why".
fn explain(cause: impl std::fmt::Display, message: String) -> anyhow::Error {
    match message.trim_end_matches('.').rsplit_once(". ") {
        Some((what, fix)) => anyhow!("{what}: {cause}. {fix}."),
        None => anyhow!("{}: {cause}.", message.trim_end_matches('.')),
    }
}

fn is_skipped_entry(name: &str, at_root: bool) -> bool {
    if at_root && name == "SKILL.md" {
        return true;
    }
    // Skip hidden files and VCS directories such as `.git`, `.hg`, `.svn`, `.DS_Store`.
    name.starts_with('.')
}

/// Read a skill from a local `SKILL.md` file, a local skill directory, or an `https://` URL
/// (plain `http://` is only accepted for loopback hosts, for local tests).
pub(crate) async fn fetch_or_read_source(source: &str) -> Result<FetchedSkill> {
    let source = source.trim();
    if source.is_empty() {
        bail!("No skill source given. Pass a path to SKILL.md, a skill directory, or an https:// URL.");
    }
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = validate_skill_url(source)?;
        let skill_md = fetch_url(url).await?;
        return Ok(FetchedSkill { skill_md, files: Vec::new() });
    }

    let path = PathBuf::from(source);
    let meta = std::fs::metadata(&path).map_err(|e| explain(e, {
        format!(
            "Cannot find skill source '{}'. Check the path or https:// URL and run `omakai skill install` again.",
            path.display()
        )
    }))?;
    if meta.is_file() {
        let skill_md = read_local_skill_md(&path)?;
        return Ok(FetchedSkill { skill_md, files: Vec::new() });
    }
    if meta.is_dir() {
        let skill_path = path.join("SKILL.md");
        let skill_meta = std::fs::symlink_metadata(&skill_path).map_err(|e| explain(e, {
            format!("No SKILL.md found in {}. Pass a skill directory containing SKILL.md or a path to SKILL.md.", path.display())
        }))?;
        if skill_meta.file_type().is_symlink() || !skill_meta.file_type().is_file() {
            bail!(
                "{} is not a regular file (it is a symbolic link or directory). Replace it with a regular SKILL.md file and run `omakai skill install` again.",
                skill_path.display()
            );
        }
        let skill_md = read_local_skill_md(&skill_path)?;
        let mut files = Vec::new();
        let mut total_bytes = 0usize;
        collect_install_files(&path, Path::new(""), 0, &mut files, &mut total_bytes)?;
        return Ok(FetchedSkill { skill_md, files });
    }
    bail!(
        "'{}' is neither a regular file nor a directory. Pass a path to SKILL.md, a skill directory, or an https:// URL.",
        path.display()
    );
}

fn is_loopback_host(url: &reqwest::Url) -> bool {
    match url.host_str() {
        Some(host) => host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]",
        None => false,
    }
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether a URL names this machine or a private, link-local or unspecified address. A public
/// name that resolves to such an address is not caught here.
fn is_local_target(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else { return true };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast()
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let seg = ip.segments();
            ip.is_loopback()
                || ip.is_unspecified()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
                })
        }
        Err(_) => false,
    }
}

fn validate_skill_url(raw: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw).map_err(|e| explain(e, {
        format!(
            "'{raw}' is not a valid URL. Pass an https:// URL to a raw SKILL.md or a local path, then run `omakai skill install` again."
        )
    }))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_host(&parsed) => Ok(parsed),
        "http" => bail!(
            "Plain http:// URLs are not allowed ({raw}). Use an https:// URL or a local file or directory path instead, then run `omakai skill install` again."
        ),
        other => bail!(
            "Unsupported URL scheme '{other}://' ({raw}). Use an https:// URL or a local file or directory path instead, then run `omakai skill install` again."
        ),
    }
}

fn read_local_skill_md(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path).map_err(|e| explain(e, {
        format!("Cannot read {}. Check that the file exists and is readable, then run `omakai skill install` again.", path.display())
    }))?;
    if meta.len() > MAX_LOCAL_SKILL_MD_BYTES {
        bail!(
            "{} is {} bytes, which exceeds the {MAX_LOCAL_SKILL_MD_BYTES}-byte limit. Shorten SKILL.md and run `omakai skill install` again.",
            path.display(),
            meta.len()
        );
    }
    let bytes = std::fs::read(path).map_err(|e| explain(e, {
        format!("Cannot read {}. Check its permissions and run `omakai skill install` again.", path.display())
    }))?;
    String::from_utf8(bytes).map_err(|_| {
        anyhow!("{} is not valid UTF-8 text. Save it as UTF-8 and run `omakai skill install` again.", path.display())
    })
}

fn collect_install_files(
    root: &Path,
    rel: &Path,
    depth: usize,
    out: &mut Vec<(PathBuf, Vec<u8>)>,
    total_bytes: &mut usize,
) -> Result<()> {
    if depth > MAX_WALK_DEPTH {
        bail!(
            "Skill directory {} is nested more than {MAX_WALK_DEPTH} levels deep. Flatten its subdirectories to at most {MAX_WALK_DEPTH} levels and run `omakai skill install` again.",
            root.display()
        );
    }
    let entries = std::fs::read_dir(root.join(rel)).map_err(|e| explain(e, {
        format!("Cannot read directory {}. Check its permissions and run `omakai skill install` again.", root.join(rel).display())
    }))?;
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if is_skipped_entry(name_str, depth == 0) {
            continue;
        }
        let ft = entry.file_type().map_err(|e| explain(e, {
            format!("Cannot inspect {}. Check its permissions and run `omakai skill install` again.", entry.path().display())
        }))?;
        if ft.is_symlink() {
            // Never copy symlinks out of untrusted skill directories.
            continue;
        }
        let next_rel = if rel.as_os_str().is_empty() { PathBuf::from(name_str) } else { rel.join(name_str) };
        if !next_rel.components().all(|c| matches!(c, Component::Normal(_))) {
            continue;
        }
        if ft.is_dir() {
            collect_install_files(root, &next_rel, depth + 1, out, total_bytes)?;
        } else if ft.is_file() {
            if out.len() >= MAX_COMPANION_FILES {
                bail!(
                    "Skill directory {} has more than {MAX_COMPANION_FILES} companion files. Remove extra files so at most {MAX_COMPANION_FILES} remain, then run `omakai skill install` again.",
                    root.display()
                );
            }
            let file_path = entry.path();
            let meta = std::fs::metadata(&file_path).map_err(|e| explain(e, {
                format!("Cannot read {}. Check its permissions and run `omakai skill install` again.", file_path.display())
            }))?;
            let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            if total_bytes.saturating_add(len) > MAX_COMPANION_BYTES {
                bail!(
                    "Companion files in {} exceed the 2 MB size limit. Remove or shrink large files in the skill directory, then run `omakai skill install` again.",
                    root.display()
                );
            }
            let bytes = std::fs::read(&file_path).map_err(|e| explain(e, {
                format!("Cannot read {}. Check its permissions and run `omakai skill install` again.", file_path.display())
            }))?;
            if total_bytes.saturating_add(bytes.len()) > MAX_COMPANION_BYTES {
                bail!(
                    "Companion files in {} exceed the 2 MB size limit. Remove or shrink large files in the skill directory, then run `omakai skill install` again.",
                    root.display()
                );
            }
            *total_bytes += bytes.len();
            out.push((next_rel, bytes));
        }
    }
    Ok(())
}

async fn fetch_url(url: reqwest::Url) -> Result<String> {
    // A public page must not be able to send the download to a service on this machine or the
    // local network: a redirect is followed only to the address the user typed, or to an
    // https:// host that is not a local address.
    let start = url.clone();
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if same_origin(attempt.url(), &start)
            || (attempt.url().scheme() == "https" && !is_local_target(attempt.url()))
        {
            attempt.follow()
        } else {
            attempt.error(
                "redirect to a plain http:// or local address is not allowed; download SKILL.md and install it from a local path",
            )
        }
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(redirect)
        .user_agent("omakai")
        .build()
        .context("Could not initialize HTTP client. Check your system network/TLS setup or install from a local path with: omakai skill install <path>")?;

    let url_str = url.to_string();
    let mut resp = client.get(url).send().await.map_err(|e| explain(e, {
        format!("Could not download skill from {url_str}. Check the URL and your network connection, or download SKILL.md and install it from a local path.")
    }))?;
    if !resp.status().is_success() {
        bail!(
            "Could not download skill from {url_str}: HTTP {}. Check that the URL points to a reachable raw SKILL.md file and run `omakai skill install` again.",
            resp.status()
        );
    }
    if let Some(len) = resp.content_length()
        && len > MAX_HTTP_SKILL_BYTES as u64
    {
        bail!(
            "The file at {url_str} is too large ({len} bytes; limit is {MAX_HTTP_SKILL_BYTES} bytes). Point to a raw SKILL.md file or shorten it, then run `omakai skill install` again."
        );
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| explain(e, {
        format!("Error reading {url_str}. Check your network connection and run `omakai skill install` again.")
    }))? {
        if buf.len().saturating_add(chunk.len()) > MAX_HTTP_SKILL_BYTES {
            bail!(
                "The file at {url_str} is too large (over {MAX_HTTP_SKILL_BYTES} bytes). Point to a raw SKILL.md file or shorten it, then run `omakai skill install` again."
            );
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|_| {
        anyhow!("The file at {url_str} is not valid UTF-8 text. Check that the URL points to a plain-text raw SKILL.md file.")
    })
}

/// The front-matter name of the skill in `dir`, when it holds a `SKILL.md` that parses.
pub(crate) fn skill_name_in_dir(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
    frontmatter::parse(&text).ok().map(|parsed| parsed.name)
}

/// Write `SKILL.md` and companion files into `user_dir/<dir_name>/` atomically via a staging
/// directory on the same filesystem. `dir_name` is the skill's name for a new skill, and the
/// directory an existing skill of that name was loaded from when it is being replaced.
pub(crate) fn write_skill_dir_atomic(
    user_dir: &Path,
    dir_name: &str,
    skill_name: &str,
    skill_md: &str,
    files: &[(PathBuf, Vec<u8>)],
    replace: bool,
) -> Result<PathBuf> {
    if !valid_name(skill_name) {
        bail!("'{skill_name}' cannot be a skill name: {NAME_RULE}. Pass --name <valid-name> or fix `name:` in SKILL.md.");
    }
    let mut parts = Path::new(dir_name).components();
    if !matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)) || dir_name.starts_with('.') {
        bail!(
            "Cannot install '{skill_name}' into '{dir_name}': it is not a skill directory inside {}. Pass --name <other-name> to install under another name.",
            user_dir.display()
        );
    }
    std::fs::create_dir_all(user_dir)
        .map_err(|e| explain(e, format!("Could not create {}. Check that you can write to it.", user_dir.display())))?;

    let dest = user_dir.join(dir_name);
    if let Ok(meta) = std::fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            bail!(
                "Refusing to overwrite {}: it is a symbolic link. Remove the symlink manually or pass --name <other-name> to install under a different name.",
                dest.display()
            );
        }
        if !replace {
            bail!(
                "The skill '{skill_name}' already exists at {}. Pass --force to replace it, or use --name to pick another name.",
                dest.display()
            );
        }
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let staging = user_dir.join(format!(".{dir_name}.{pid}.{seq}.staging"));
    std::fs::create_dir(&staging).map_err(|e| explain(e, {
        format!("Could not create staging directory {}. Check permissions and free disk space in {}.", staging.display(), user_dir.display())
    }))?;

    let populate = || -> Result<()> {
        write_and_sync(&staging.join("SKILL.md"), skill_md.as_bytes())?;
        for (rel, bytes) in files {
            if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
                bail!(
                    "Refusing unsafe companion file path {}. Remove or rename that entry in the skill directory and run `omakai skill install` again.",
                    rel.display()
                );
            }
            let dst = staging.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).map_err(|e| explain(e, {
                    format!("Could not create {}. Check directory permissions and free disk space.", parent.display())
                }))?;
            }
            write_and_sync(&dst, bytes)?;
        }
        Ok(())
    };
    if let Err(e) = populate() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    if dest.exists() {
        let backup = user_dir.join(format!(".{dir_name}.{pid}.{seq}.old"));
        if let Err(e) = std::fs::rename(&dest, &backup) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e).map_err(|e| explain(e, {
                format!("Could not replace {}. Check permissions on {} and try again.", dest.display(), user_dir.display())
            }));
        }
        if let Err(e) = std::fs::rename(&staging, &dest) {
            let _ = std::fs::rename(&backup, &dest);
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e).map_err(|e| explain(e, {
                format!("Could not install skill at {}. Check permissions on {} and try again.", dest.display(), user_dir.display())
            }));
        }
        let _ = std::fs::remove_dir_all(&backup);
    } else if let Err(e) = std::fs::rename(&staging, &dest) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e).map_err(|e| explain(e, {
            format!("Could not install skill at {}. Check permissions on {} and try again.", dest.display(), user_dir.display())
        }));
    }

    Ok(dest.join("SKILL.md"))
}

fn write_and_sync(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| explain(e, format!("Could not create {}. Check permissions and free disk space.", path.display())))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| explain(e, format!("Could not write {}. Check permissions and free disk space.", path.display())))?;
    Ok(())
}

/// Safely remove `target` (the directory a loaded user skill came from), verifying it is not a
/// symlink, is directly inside `user_dir`, and contains a regular `SKILL.md`.
pub(crate) fn remove_user_skill_dir(user_dir: &Path, target: &Path, name: &str) -> Result<()> {
    let canon_user = std::fs::canonicalize(user_dir).map_err(|e| explain(e, {
        format!("No user skills directory at {}. Run `omakai skill list` to check where '{name}' is installed.", user_dir.display())
    }))?;
    let target_meta = std::fs::symlink_metadata(target).map_err(|e| explain(e, {
        format!("No user skill directory at {}. Run `omakai skill reload` to refresh the skill list.", target.display())
    }))?;
    if target_meta.file_type().is_symlink() {
        bail!(
            "Refusing to remove {}: it is a symbolic link. Remove the symlink manually, or run: omakai skill disable {name}",
            target.display()
        );
    }
    if !target_meta.file_type().is_dir() {
        bail!(
            "Refusing to remove {}: it is not a directory. Check {} manually, then run: omakai skill reload",
            target.display(),
            user_dir.display()
        );
    }
    let canon_target = std::fs::canonicalize(target).map_err(|e| explain(e, {
        format!("Could not inspect {}. Check its permissions and try again.", target.display())
    }))?;
    if canon_target == canon_user || canon_target.parent() != Some(canon_user.as_path()) {
        bail!(
            "Refusing to remove {}: it is outside {}. Remove it manually, or run: omakai skill disable {name}",
            target.display(),
            user_dir.display()
        );
    }
    let skill_file = target.join("SKILL.md");
    let skill_meta = std::fs::symlink_metadata(&skill_file).map_err(|e| explain(e, {
        format!("Refusing to remove {}: it does not contain SKILL.md. Check the directory manually, then run: omakai skill reload", target.display())
    }))?;
    if skill_meta.file_type().is_symlink() || !skill_meta.file_type().is_file() {
        bail!(
            "Refusing to remove {}: SKILL.md is not a regular file. Check or remove it manually, then run: omakai skill reload",
            target.display()
        );
    }
    std::fs::remove_dir_all(target).map_err(|e| explain(e, {
        format!("Could not remove {}. Check permissions on {} and try again.", target.display(), user_dir.display())
    }))?;
    Ok(())
}

/// Persist `[skills] disabled = [...]` in `config.toml` atomically, preserving other sections
/// and comments whenever possible.
pub(crate) fn update_disabled_in_config(path: &Path, disabled: &[String]) -> Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(e).map_err(|e| explain(e, format!("Cannot read {}. Check its permissions and try again.", path.display())));
        }
    };

    let candidate = edit_skills_disabled_text(&existing, disabled);
    let updated = match toml::from_str::<omakai_core::Config>(&candidate) {
        Ok(parsed) if parsed.skills.disabled == disabled => candidate,
        _ => update_disabled_via_table(&existing, disabled).map_err(|e| explain(e, {
            format!("Cannot update [skills] disabled in {}. Fix the syntax in {} and try again.", path.display(), path.display())
        }))?,
    };

    write_file_atomic(path, updated.as_bytes())
}

fn format_disabled_line(disabled: &[String]) -> String {
    let items: Vec<String> = disabled
        .iter()
        .map(|s| toml::Value::String(s.clone()).to_string())
        .collect();
    format!("disabled = [{}]", items.join(", "))
}

/// Line-based updater for `[skills] disabled = [...]` that keeps comments and formatting intact.
fn edit_skills_disabled_text(existing: &str, disabled: &[String]) -> String {
    let disabled_line = format_disabled_line(disabled);
    if existing.trim().is_empty() {
        return format!("[skills]\n{disabled_line}\n");
    }

    let lines: Vec<&str> = existing.split_inclusive('\n').collect();
    let mut skills_header: Option<usize> = None;
    let mut section_end = lines.len();

    for (idx, line) in lines.iter().enumerate() {
        let header = strip_toml_comment(line).trim();
        if let Some(after_open) = header.strip_prefix('[')
            && !after_open.starts_with('[')
            && let Some(table_name) = after_open.strip_suffix(']')
        {
            if skills_header.is_some() {
                section_end = idx;
                break;
            }
            if table_name.trim() == "skills" {
                skills_header = Some(idx);
            }
        } else if header.starts_with("[[") && skills_header.is_some() {
            section_end = idx;
            break;
        }
    }

    let Some(header_idx) = skills_header else {
        let mut out = existing.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format!("[skills]\n{disabled_line}\n"));
        return out;
    };

    let eol = if lines[header_idx].ends_with("\r\n") { "\r\n" } else { "\n" };

    // Look for an existing `disabled = [...]` inside `[skills]`.
    let mut found_range: Option<(usize, usize)> = None;
    let mut i = header_idx + 1;
    while i < section_end {
        let trimmed = lines[i].trim_start();
        if let Some(after_key) = trimmed.strip_prefix("disabled")
            && let Some(after_eq) = after_key.trim_start().strip_prefix('=')
        {
            let mut end = i;
            let mut depth = bracket_delta(after_eq);
            while depth > 0 && end + 1 < section_end {
                end += 1;
                depth += bracket_delta(lines[end]);
            }
            found_range = Some((i, end));
            break;
        }
        i += 1;
    }

    let mut out = String::with_capacity(existing.len() + disabled_line.len() + 16);
    match found_range {
        Some((start, end)) => {
            for line in &lines[..start] {
                out.push_str(line);
            }
            out.push_str(&disabled_line);
            out.push_str(eol);
            for line in &lines[end + 1..] {
                out.push_str(line);
            }
        }
        None => {
            // Insert before trailing blank lines at the end of the `[skills]` section.
            let mut insert_at = section_end;
            while insert_at > header_idx + 1 && lines[insert_at - 1].trim().is_empty() {
                insert_at -= 1;
            }
            for line in &lines[..insert_at] {
                out.push_str(line);
            }
            if !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(&disabled_line);
            out.push_str(eol);
            for line in &lines[insert_at..] {
                out.push_str(line);
            }
        }
    }
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn bracket_delta(line: &str) -> isize {
    let clean = strip_toml_comment(line);
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut delta = 0isize;
    for c in clean.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' if !in_single && !in_double => delta += 1,
            ']' if !in_single && !in_double => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn update_disabled_via_table(existing: &str, disabled: &[String]) -> Result<String> {
    let mut table: toml::Table = if existing.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(existing).context("config.toml is not valid TOML. Fix the syntax error and try again.")?
    };
    let skills = table
        .entry("skills".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(skills_table) = skills.as_table_mut() else {
        bail!("[skills] in config.toml is not a table. Fix the [skills] section in config.toml and try again.");
    };
    skills_table.insert(
        "disabled".to_string(),
        toml::Value::Array(disabled.iter().cloned().map(toml::Value::String).collect()),
    );
    let text = toml::to_string_pretty(&table)
        .context("Could not serialize config.toml. Check config.toml for unsupported values.")?;
    let parsed: omakai_core::Config = toml::from_str(&text)
        .context("Updated config.toml failed validation. Check [skills] in config.toml and try again.")?;
    if parsed.skills.disabled != disabled {
        bail!("Updated config.toml did not preserve disabled skills. Check [skills] in config.toml and try again.");
    }
    Ok(text)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| explain(e, format!("Cannot create {}. Check directory permissions and try again.", dir.display())))?;
    }
    let existing_mode = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
        }
        #[cfg(not(unix))]
        {
            None::<u32>
        }
    };
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("config.toml");
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(existing_mode.unwrap_or(0o600));
    }
    let mut file = options.open(&tmp).map_err(|e| explain(e, {
        format!("Cannot write {}. Check permissions and free disk space, then try again.", tmp.display())
    }))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).map_err(|e| explain(e, {
            format!("Cannot write {}. Check permissions and free disk space, then try again.", tmp.display())
        }));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).map_err(|e| explain(e, {
            format!("Cannot replace {}. Check permissions and try again.", path.display())
        }));
    }
    Ok(())
}

#[cfg(test)]
mod redirect_tests {
    use super::{is_local_target, same_origin};

    fn url(raw: &str) -> reqwest::Url {
        reqwest::Url::parse(raw).expect("test URL")
    }

    #[test]
    fn local_addresses_are_recognised_in_every_spelling() {
        for raw in [
            "https://localhost/x",
            "https://LOCALHOST./x",
            "https://app.localhost/x",
            "https://127.0.0.1:8443/x",
            "https://127.9.9.9/x",
            "https://[::1]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://0.0.0.0/x",
            "https://10.0.0.5/x",
            "https://192.168.1.1/x",
            "https://169.254.169.254/latest",
            "https://[fe80::1]/x",
            "https://[fd00::1]/x",
        ] {
            assert!(is_local_target(&url(raw)), "{raw}");
        }
        for raw in ["https://example.com/x", "https://93.184.216.34/x", "https://localhost.example.com/x"] {
            assert!(!is_local_target(&url(raw)), "{raw}");
        }
    }

    #[test]
    fn only_the_typed_address_counts_as_the_same_origin() {
        let start = url("http://127.0.0.1:8080/SKILL.md");
        assert!(same_origin(&url("http://127.0.0.1:8080/other"), &start));
        assert!(!same_origin(&url("http://127.0.0.1:9090/other"), &start));
        assert!(!same_origin(&url("http://localhost:8080/other"), &start));
        assert!(!same_origin(&url("https://127.0.0.1:8080/other"), &start));
    }
}

#[cfg(test)]
mod explain_tests {
    use super::explain;

    #[test]
    fn the_cause_goes_inside_the_first_sentence() {
        let e = explain("No such file or directory", "Cannot find skill source '/x'. Check the path and run `omakai skill install` again.".into());
        assert_eq!(e.to_string(), "Cannot find skill source '/x': No such file or directory. Check the path and run `omakai skill install` again.");
        assert_eq!(explain("denied", "Cannot write the file.".into()).to_string(), "Cannot write the file: denied.");
    }
}
