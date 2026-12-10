//! Tailscale Serve helper for exposing the local live browser viewer over automatic tailnet HTTPS.
//!
//! Only invoked when `omakaid --tailscale` or `[browser] tailscale = true` is explicitly set.
//! Uses `tailscale status --json` to discover this node's MagicDNS name and `tailscale serve`
//! to terminate TLS on the tailnet, so Telegram Mini Apps receive a valid Let's Encrypt HTTPS URL
//! without opening any public ports.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::process::Command;

pub(crate) struct TailscaleServe {
    https_port: u16,
    public_url: String,
}

impl TailscaleServe {
    /// Discover this machine's Tailscale DNS name and configure `tailscale serve --bg` to proxy
    /// `https://<dns_name>:<https_port>` to `http://<bind_addr>`.
    pub(crate) fn start(bind_addr: &str, https_port: u16) -> Result<Self> {
        let port = if https_port == 0 { 8443 } else { https_port };
        let status_out = Command::new("tailscale")
            .args(["status", "--json"])
            .output()
            .context("cannot run `tailscale status --json` (is Tailscale installed?)")?;
        if !status_out.status.success() {
            let err = String::from_utf8_lossy(&status_out.stderr);
            bail!("`tailscale status --json` failed: {} (run `tailscale up` first)", err.trim());
        }
        let dns_name = parse_tailscale_dns_name(&String::from_utf8_lossy(&status_out.stdout))?;

        let target = format!("http://{bind_addr}");
        let serve_out = Command::new("tailscale")
            .args(["serve", "--bg", &format!("--https={port}"), &target])
            .output()
            .context("cannot run `tailscale serve`")?;
        if !serve_out.status.success() {
            let err = String::from_utf8_lossy(&serve_out.stderr);
            let hint = if err.to_ascii_lowercase().contains("access denied") || err.to_ascii_lowercase().contains("permission") {
                " Run `sudo tailscale set --operator=$USER` once so Omakai can manage Tailscale Serve."
            } else {
                ""
            };
            bail!("`tailscale serve --bg --https={port} {target}` failed: {}.{hint}", err.trim());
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
    pub(crate) fn stop(&self) {
        let _ = Command::new("tailscale")
            .args(["serve", &format!("--https={}", self.https_port), "off"])
            .output();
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
    if raw.is_empty() || !raw.contains('.') || raw.chars().any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))) {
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
}
