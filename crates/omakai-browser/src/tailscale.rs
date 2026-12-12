//! Tailscale Serve helper for exposing the local live browser viewer over automatic tailnet HTTPS.
//!
//! Only invoked when `omakaid --tailscale` or `[browser] tailscale = true` is explicitly set.
//! Uses `tailscale status --json` to discover this node's MagicDNS name and owner login, and
//! `tailscale serve` to terminate TLS on the tailnet so the viewer gets a valid HTTPS address
//! without opening a public port. Only `serve` is ever run, never `funnel`: the viewer stays
//! off the internet.
//!
//! Every command has fixed arguments, no shell, no terminal to ask on and a time limit, so
//! a Tailscale that waits for an answer cannot hold the daemon. A small state marker records
//! the active Serve port so a rule left behind by a crash is removed on the next daemon start.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

/// `tailscale serve` waits for the user when Serve is not enabled for the tailnet yet.
const COMMAND_LIMIT: Duration = Duration::from_secs(20);
/// Default Tailscale Serve HTTPS port when `tailscale_port` is 0.
pub(crate) const DEFAULT_HTTPS_PORT: u16 = 8443;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TailscaleIdentity {
    pub(crate) dns_name: String,
    /// LoginName of the Tailscale user who owns this node (lowercase), or `None` for
    /// tagged nodes (`tagged-devices`) or when Tailscale does not report one.
    pub(crate) owner_login: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServeMarker {
    https_port: u16,
}

pub(crate) struct TailscaleServe {
    bin: String,
    https_port: u16,
    public_url: String,
    owner_login: Option<String>,
    marker: PathBuf,
}

async fn run_tailscale(bin: &str, args: &[&str]) -> Result<Output> {
    let shown = format!("tailscale {}", args.join(" "));
    let run = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(COMMAND_LIMIT, run).await {
        Ok(out) => out.with_context(|| format!("cannot run `{shown}`. Install Tailscale, or turn `tailscale` off under [browser] in config.toml.")),
        Err(_) => bail!(
            "`{shown}` did not finish in {}s. Run it once in a terminal to see what Tailscale asks for, then restart omakaid.",
            COMMAND_LIMIT.as_secs()
        ),
    }
}

/// Normalize the configured Tailscale HTTPS port (`0` -> `8443`).
pub(crate) fn effective_port(https_port: u16) -> u16 {
    if https_port == 0 { DEFAULT_HTTPS_PORT } else { https_port }
}

/// Location of the crash-recovery marker for an active Tailscale Serve rule.
pub(crate) fn marker_path(profile_dir: &Path) -> PathBuf {
    profile_dir.parent().unwrap_or(profile_dir).join("tailscale-serve.json")
}

fn read_marker(path: &Path) -> Option<u16> {
    let raw = std::fs::read_to_string(path).ok()?;
    let m: ServeMarker = serde_json::from_str(&raw).ok()?;
    (m.https_port != 0).then_some(m.https_port)
}

fn write_marker(path: &Path, https_port: u16) {
    let Ok(body) = serde_json::to_vec(&ServeMarker { https_port }) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    // Private from the first byte, not after the write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open.open(&tmp).and_then(|mut f| std::io::Write::write_all(&mut f, &body));
    if written.is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn remove_marker(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Remove a stale Tailscale Serve rule left behind by a previous daemon crash.
/// Runs only when a marker file exists and its port differs from `active_port` (or `active_port`
/// is `None`, meaning Tailscale Serve is now off).
pub(crate) async fn cleanup_stale(marker: PathBuf, active_port: Option<u16>) {
    cleanup_stale_with("tailscale", marker, active_port).await;
}

async fn cleanup_stale_with(bin: &str, marker: PathBuf, active_port: Option<u16>) {
    let Some(stale_port) = read_marker(&marker) else { return };
    if active_port == Some(stale_port) {
        return;
    }
    let https = format!("--https={stale_port}");
    match run_tailscale(bin, &["serve", &https, "off"]).await {
        Ok(out) if out.status.success() => {
            remove_marker(&marker);
            tracing::info!(port = stale_port, "removed stale Tailscale Serve rule from a previous run");
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(
                port = stale_port,
                "could not remove stale Tailscale Serve rule ({}): {}. Remove it with `tailscale serve {https} off`.",
                out.status,
                err.trim()
            );
        }
        Err(e) => {
            tracing::warn!(port = stale_port, "could not remove stale Tailscale Serve rule: {e:#}. Remove it with `tailscale serve {https} off`.");
        }
    }
}

impl TailscaleServe {
    /// Discover this machine's Tailscale DNS name and owner login, and configure
    /// `tailscale serve --bg` to proxy `https://<dns_name>:<https_port>` to `http://<bind_addr>`.
    ///
    /// With `need_owner`, a machine Tailscale gives no user for (a tagged node) is refused
    /// before any rule is set: the owner is who may open the live view, and without one the
    /// address would be open to the whole tailnet.
    pub(crate) async fn start(bind_addr: &str, https_port: u16, marker: PathBuf, need_owner: bool) -> Result<Self> {
        Self::start_with("tailscale", bind_addr, https_port, marker, need_owner).await
    }

    async fn start_with(bin: &str, bind_addr: &str, https_port: u16, marker: PathBuf, need_owner: bool) -> Result<Self> {
        let port = effective_port(https_port);
        // Clean up any leftover rule on a different port before setting the new one.
        cleanup_stale_with(bin, marker.clone(), Some(port)).await;

        let status_out = run_tailscale(bin, &["status", "--json"]).await?;
        if !status_out.status.success() {
            let err = String::from_utf8_lossy(&status_out.stderr);
            bail!("`tailscale status --json` failed: {}. Run `tailscale up` first.", err.trim());
        }
        let identity = parse_tailscale_status(&String::from_utf8_lossy(&status_out.stdout))?;
        if need_owner && identity.owner_login.is_none() {
            bail!(
                "Tailscale names no user for this machine (a tagged node has none), so nobody could be let in. Set `live_allowed_users` under [browser] in config.toml to the Tailscale logins that may open the live view, like `[\"you@example.com\"]`, then restart omakaid."
            );
        }

        let target = format!("http://{bind_addr}");
        let https = format!("--https={port}");
        let serve_out = run_tailscale(bin, &["serve", "--bg", &https, &target]).await?;
        if !serve_out.status.success() {
            let err = String::from_utf8_lossy(&serve_out.stderr);
            let lower = err.to_ascii_lowercase();
            let hint = if lower.contains("access denied") || lower.contains("permission") {
                " Run `sudo tailscale set --operator=$USER` once so Omakai can manage Tailscale Serve."
            } else {
                " Run the command in a terminal to see what Tailscale needs."
            };
            bail!("`tailscale serve --bg {https} {target}` failed: {}.{hint}", err.trim());
        }

        write_marker(&marker, port);

        let public_url = if port == 443 {
            format!("https://{}", identity.dns_name)
        } else {
            format!("https://{}:{port}", identity.dns_name)
        };
        Ok(Self { bin: bin.to_string(), https_port: port, public_url, owner_login: identity.owner_login, marker })
    }

    pub(crate) fn public_url(&self) -> &str {
        &self.public_url
    }

    pub(crate) fn owner_login(&self) -> Option<&str> {
        self.owner_login.as_deref()
    }

    /// Best-effort teardown of the Tailscale Serve rule on daemon shutdown.
    pub(crate) async fn stop(&self) {
        let https = format!("--https={}", self.https_port);
        match run_tailscale(&self.bin, &["serve", &https, "off"]).await {
            Ok(out) if out.status.success() => remove_marker(&self.marker),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                tracing::warn!(
                    "could not remove the Tailscale Serve rule ({}): {}. Remove it with `tailscale serve {https} off`.",
                    out.status,
                    err.trim()
                );
            }
            Err(e) => {
                tracing::warn!("could not remove the Tailscale Serve rule: {e:#}. Remove it with `tailscale serve {https} off`.");
            }
        }
    }
}

/// Extract and validate `Self.DNSName` and the node owner's `LoginName` from
/// `tailscale status --json` output.
pub(crate) fn parse_tailscale_status(raw_json: &str) -> Result<TailscaleIdentity> {
    let v: Value = serde_json::from_str(raw_json).context("cannot parse `tailscale status --json` output")?;
    let state = v.get("BackendState").and_then(Value::as_str).unwrap_or("");
    if state != "Running" {
        bail!("Tailscale is not running (state: `{state}`). Start it with `tailscale up`.");
    }
    let self_node = v.get("Self");
    let raw = self_node
        .and_then(|s| s.get("DNSName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('.');
    // The name becomes part of a command argument and of every link sent to the chat.
    if raw.is_empty()
        || raw.len() > 253
        || !raw.contains('.')
        || raw.starts_with(['.', '-'])
        || raw.chars().any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
    {
        bail!("Tailscale reported no valid MagicDNS name. Enable MagicDNS and HTTPS certificates in your Tailscale admin console.");
    }
    let owner_login = extract_owner_login(&v);
    Ok(TailscaleIdentity { dns_name: raw.to_ascii_lowercase(), owner_login })
}

fn extract_owner_login(v: &Value) -> Option<String> {
    let uid = v.get("Self")?.get("UserID")?;
    let key = match uid {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    let raw = v.get("User")?.get(&key)?.get("LoginName")?.as_str()?;
    normalize_login(raw)
}

/// Normalize a Tailscale user login for comparison (`Tailscale-User-Login` header and config).
/// Rejects empty values, control characters, whitespace, and the pseudo-user `tagged-devices`.
pub(crate) fn normalize_login(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 254
        || trimmed.eq_ignore_ascii_case("tagged-devices")
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::{TailscaleServe, cleanup_stale_with, normalize_login, parse_tailscale_status, read_marker, write_marker};

    #[test]
    fn parses_running_tailscale_dns_name_and_owner_login() {
        let sample = r#"{
            "BackendState": "Running",
            "Self": { "DNSName": "Workstation.tail1234.ts.net.", "UserID": 42 },
            "User": { "42": { "ID": 42, "LoginName": "Alice@Example.com" } }
        }"#;
        let id = parse_tailscale_status(sample).unwrap();
        assert_eq!(id.dns_name, "workstation.tail1234.ts.net");
        assert_eq!(id.owner_login.as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn tagged_node_reports_no_owner_login() {
        let sample = r#"{
            "BackendState": "Running",
            "Self": { "DNSName": "box.tail1234.ts.net.", "UserID": 99 },
            "User": { "99": { "ID": 99, "LoginName": "tagged-devices" } }
        }"#;
        let id = parse_tailscale_status(sample).unwrap();
        assert_eq!(id.dns_name, "box.tail1234.ts.net");
        assert_eq!(id.owner_login, None);
    }

    #[test]
    fn rejects_stopped_or_missing_dns_name() {
        let stopped = r#"{"BackendState":"Stopped","Self":{"DNSName":"workstation.tail1234.ts.net."}}"#;
        assert!(parse_tailscale_status(stopped).unwrap_err().to_string().contains("tailscale up"));
        let empty = r#"{"BackendState":"Running","Self":{"DNSName":""}}"#;
        assert!(parse_tailscale_status(empty).unwrap_err().to_string().contains("MagicDNS"));
    }

    #[test]
    fn a_name_that_is_not_a_host_name_is_refused() {
        for name in ["box.ts.net/x?y", "box.ts.net --https=1", "-box.ts.net", "box.ts.net@evil.example", "bóx.ts.net"] {
            let raw = serde_json::json!({ "BackendState": "Running", "Self": { "DNSName": name } }).to_string();
            assert!(parse_tailscale_status(&raw).is_err(), "{name}");
        }
    }

    #[test]
    fn normalize_login_filters_invalid_and_tagged_entries() {
        assert_eq!(normalize_login(" Alice@Example.com ").as_deref(), Some("alice@example.com"));
        assert_eq!(normalize_login("tagged-devices"), None);
        assert_eq!(normalize_login("TAGGED-DEVICES"), None);
        assert_eq!(normalize_login(""), None);
        assert_eq!(normalize_login("alice\nbob"), None);
        assert_eq!(normalize_login("alice bob"), None);
    }

    #[tokio::test]
    async fn marker_records_active_port_and_cleans_up_stale_rules() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let bin = dir.path().join("fake-tailscale");
        let marker = dir.path().join("tailscale-serve.json");
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
if [ "$1" = "status" ]; then
  echo '{{"BackendState":"Running","Self":{{"DNSName":"box.tail.ts.net.","UserID":7}},"User":{{"7":{{"LoginName":"owner@example.com"}}}}}}'
fi
exit 0
"#,
            log.display()
        );
        omakai_testkit::write_executable(&bin, &script);
        let bin_s = bin.to_string_lossy().to_string();

        // Simulate a crashed daemon that left port 9443 registered.
        write_marker(&marker, 9443);
        assert_eq!(read_marker(&marker), Some(9443));

        // Starting on 8443 removes stale 9443 first, starts 8443, and records 8443.
        let ts = TailscaleServe::start_with(&bin_s, "127.0.0.1:18443", 8443, marker.clone(), true).await.unwrap();
        assert_eq!(ts.public_url(), "https://box.tail.ts.net:8443");
        assert_eq!(ts.owner_login(), Some("owner@example.com"));
        assert_eq!(read_marker(&marker), Some(8443));

        // Clean shutdown removes 8443 and deletes the marker.
        ts.stop().await;
        assert_eq!(read_marker(&marker), None);

        // Simulate another crash, then starting with tailscale off cleans up the stale rule.
        write_marker(&marker, 8443);
        cleanup_stale_with(&bin_s, marker.clone(), None).await;
        assert_eq!(read_marker(&marker), None);

        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(
            lines,
            vec![
                "serve --https=9443 off",
                "status --json",
                "serve --bg --https=8443 http://127.0.0.1:18443",
                "serve --https=8443 off",
                "serve --https=8443 off",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_marker_is_private_and_a_port_that_is_not_a_number_is_ignored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("tailscale-serve.json");
        write_marker(&marker, 8443);
        assert_eq!(std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777, 0o600);
        for bad in [r#"{"https_port":"8443 off; true"}"#, r#"{"https_port":70000}"#, r#"{"https_port":-1}"#, r#"{"https_port":0}"#, "8443", ""] {
            std::fs::write(&marker, bad).unwrap();
            assert_eq!(read_marker(&marker), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_machine_without_an_owner_gets_no_rule_unless_users_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let bin = dir.path().join("fake-tailscale");
        let marker = dir.path().join("tailscale-serve.json");
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
if [ "$1" = "status" ]; then
  echo '{{"BackendState":"Running","Self":{{"DNSName":"box.tail.ts.net.","UserID":7}},"User":{{"7":{{"LoginName":"tagged-devices"}}}}}}'
fi
exit 0
"#,
            log.display()
        );
        omakai_testkit::write_executable(&bin, &script);
        let bin_s = bin.to_string_lossy().to_string();

        // No owner and no list: refused before `tailscale serve` runs, with what to set.
        let Err(err) = TailscaleServe::start_with(&bin_s, "127.0.0.1:18443", 8443, marker.clone(), true).await else {
            panic!("a tagged node with no list must not be served");
        };
        assert!(err.to_string().contains("live_allowed_users"), "{err}");
        assert_eq!(read_marker(&marker), None);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().collect::<Vec<_>>(), vec!["status --json"]);

        // With a list the caller holds, the rule is set and there is still no owner.
        let ts = TailscaleServe::start_with(&bin_s, "127.0.0.1:18443", 8443, marker.clone(), false).await.unwrap();
        assert_eq!(ts.owner_login(), None);
        assert_eq!(read_marker(&marker), Some(8443));
    }

    #[tokio::test]
    async fn cleanup_without_tailscale_or_without_a_marker_does_nothing_and_does_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("tailscale-serve.json");
        let missing = dir.path().join("no-such-tailscale").to_string_lossy().to_string();
        // No marker: the program is not even looked for.
        cleanup_stale_with(&missing, marker.clone(), None).await;
        // A marker but no Tailscale on the machine: it stays for a later start.
        write_marker(&marker, 8443);
        cleanup_stale_with(&missing, marker.clone(), None).await;
        assert_eq!(read_marker(&marker), Some(8443));
    }
}
