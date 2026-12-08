use anyhow::Result;
use omakai_core::{Config, paths};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let built = omakaid::build(Config::load()?).await?;
    built.autostart_model();
    built.daemon.start_channels();
    let result = built.daemon.serve(&paths::socket()).await;
    built.browser.shutdown().await;
    built.mcp.shutdown().await;
    result
}
