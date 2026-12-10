//! Tailscale Serve helper for exposing the local live browser viewer over automatic tailnet HTTPS.
//!
//! Only invoked when `omakaid --tailscale` or `[browser] tailscale = true` is explicitly set.
//! Uses `tailscale status --json` to discover this node's MagicDNS name and `tailscale serve`
//! to terminate TLS on the tailnet, so the viewer gets a valid HTTPS address without opening
//! a public port. Only `serve` is ever run, never `funnel`: the viewer stays off the internet.
//!
//! Every command has fixed arguments, no shell, no terminal to ask on and a time limit, so
//! a Tailscale that waits for an answer cannot hold the daemon.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

/// `tailscale serve` waits for the user when Serve is not enabled for the tailnet yet.
const COMMAND_LIMIT: Duration = Duration::from_secs(20);

pub(crate) struct TailscaleServe {
    https_port: u16,
    public_url: String,
}

async fn tailscale(args: &[&str]) -> Result<Output> {
    let shown = format!("tailscale {}", args.join(" "));
    let run = Command::new("tailscale")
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

impl TailscaleServe {
    /// Discover this machine's Tailscale DNS name and configure `tailscale serve --bg` to proxy
    /// `https://<dns_name>:<https_port>` to `http://<bind_addr>`.
    pub(crate) async fn start(bind_addr: &str, https_port: u16) -> Result<Self> {
        let port = if https_port == 0 { 8443 } else { https_port };
        let status_out = tailscale(&["status", "--json"]).await?;
        if !status_out.status.success() {
            let err = String::from_utf8_lossy(&status_out.stderr);
            bail!("`tailscale status --json` failed: {}. Run `tailscale up` first.", err.trim());
        }
        let dns_name = parse_tailscale_dns_name(&String::from_utf8_lossy(&status_out.stdout))?;

        let target = format!("http://{bind_addr}");
        let https = format!("--https={port}");
        let serve_out = tailscale(&["serve", "--bg", &https, &target]).await?;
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

        let public_url = if port == 443 {
            format!("https://{dns_name}")
        } else {
            format!("https://{dns_name}:{port}")
        };
        Ok(Self { https_port: port, public_url })
    }

    pub(crate) fn public_url(&self) -> &str {
        &self.public_url
    }

    /// Best-effort teardown of the Tailscale Serve rule on daemon shutdown.
    pub(crate) async fn stop(&self) {
        let https = format!("--https={}", self.https_port);
        if let Err(e) = tailscale(&["serve", &https, "off"]).await {
            tracing::warn!("could not remove the Tailscale Serve rule: {e:#}. Remove it with `tailscale serve {https} off`.");
        }
    }
}

/// Extract and validate `Self.DNSName` from `tailscale status --json` output.
pub(crate) fn parse_tailscale_dns_name(raw_json: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw_json).context("cannot parse `tailscale status --json` output")?;
    let state = v.get("BackendState").and_then(Value::as_str).unwrap_or("");
    if state != "Running" {
        bail!("Tailscale is not running (state: `{state}`). Start it with `tailscale up`.");
    }
    let raw = v
        .get("Self")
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
    Ok(raw.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::parse_tailscale_dns_name;

    #[test]
    fn parses_running_tailscale_dns_name_and_strips_trailing_dot() {
        let sample = r#"{"BackendState":"Running","Self":{"DNSName":"workstation.tail1234.ts.net."}}"#;
        assert_eq!(parse_tailscale_dns_name(sample).unwrap(), "workstation.tail1234.ts.net");
    }

    #[test]
    fn rejects_stopped_or_missing_dns_name() {
        let stopped = r#"{"BackendState":"Stopped","Self":{"DNSName":"workstation.tail1234.ts.net."}}"#;
        assert!(parse_tailscale_dns_name(stopped).unwrap_err().to_string().contains("tailscale up"));
        let empty = r#"{"BackendState":"Running","Self":{"DNSName":""}}"#;
        assert!(parse_tailscale_dns_name(empty).unwrap_err().to_string().contains("MagicDNS"));
    }

    #[test]
    fn a_name_that_is_not_a_host_name_is_refused() {
        for name in ["box.ts.net/x?y", "box.ts.net --https=1", "-box.ts.net", "box.ts.net@evil.example", "bóx.ts.net"] {
            let raw = serde_json::json!({ "BackendState": "Running", "Self": { "DNSName": name } }).to_string();
            assert!(parse_tailscale_dns_name(&raw).is_err(), "{name}");
        }
    }
}
