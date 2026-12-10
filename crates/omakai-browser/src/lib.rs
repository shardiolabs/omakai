//! Native Chrome DevTools Protocol browser navigation for Omakai.
//!
//! Implements [`omakai_core::ToolProvider`] so browser tools (`browser__*`) stay deferred
//! behind `find_tools` and `call_tool`, preserving the fixed 6-tool prompt and cache.

mod cdp;
mod preview;
mod scripts;
mod tools;
mod ws;

pub use cdp::{find_browser_binary, validate_navigation_url};
pub use preview::Preview;

use async_trait::async_trait;
use cdp::CdpClient;
use omakai_core::{Config, Tool, ToolProvider};
use std::path::PathBuf;
use std::sync::Arc;

pub struct BrowserHost {
    enabled: bool,
    cdp: Arc<CdpClient>,
    tools: Vec<Arc<dyn Tool>>,
}

impl BrowserHost {
    pub fn new(config: &Config) -> Arc<Self> {
        let profile = omakai_proto::paths::state_dir().join("browser-profile");
        Self::with_profile(config, profile)
    }

    pub fn with_profile(config: &Config, profile_dir: PathBuf) -> Arc<Self> {
        let cdp = Arc::new(CdpClient::new(config.browser.clone(), profile_dir));
        let tools = if config.browser.enabled { tools::all_tools(cdp.clone()) } else { vec![] };
        Arc::new(Self { enabled: config.browser.enabled, cdp, tools })
    }

    /// A picture of the page the agent is on, for a client that cannot show the browser
    /// window (a chat on a phone). `None` when there is nothing to show; see `preview.rs`.
    pub async fn preview(&self, cancel: &omakai_core::CancellationToken) -> Option<Preview> {
        if !self.enabled {
            return None;
        }
        preview::capture(&self.cdp, cancel).await
    }

    /// Stop any managed Chromium process launched by Omakai itself.
    pub async fn shutdown(&self) {
        self.cdp.shutdown().await;
    }
}

#[async_trait]
impl ToolProvider for BrowserHost {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.enabled {
            return vec![];
        }
        self.tools.clone()
    }
}
