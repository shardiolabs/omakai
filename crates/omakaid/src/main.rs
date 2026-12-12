use anyhow::{Result, bail};
use omakai_core::{Config, paths};

#[tokio::main]
async fn main() -> Result<()> {
    let mut tailscale = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--tailscale" => tailscale = true,
            "-h" | "--help" => {
                println!(
                    "omakaid — Omakai assistant daemon\n\n\
                     Options:\n  \
                     --tailscale    Offer channels a live view of the browser, on your tailnet only\n  \
                     -h, --help     Show this help"
                );
                return Ok(());
            }
            other => bail!("unknown option `{other}`. Run `omakaid --help` to see supported options."),
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let mut config = Config::load()?;
    if tailscale {
        config.browser.tailscale = true;
        if !config.browser.enabled && !config.vault.enabled && !config.spaces.remote_view {
            tracing::warn!("--tailscale does nothing while browser navigation, the vault and the remote artifact view are all off. Set `enabled = true` under [browser] or [vault], or `remote_view = true` under [spaces], in config.toml.");
        }
    }

    let built = omakaid::build(config).await?;
    built.autostart_model();
    built.daemon.start_channels();
    let result = built.daemon.serve(&paths::socket()).await;
    built.browser.shutdown().await;
    built.mcp.shutdown().await;
    result
}
