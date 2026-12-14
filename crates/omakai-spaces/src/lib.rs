//! Persistent local Spaces and versioned Artifacts for Omakai.
//!
//! A Space is a named directory under `data_dir()/spaces/<slug>/` holding optional
//! `INSTRUCTIONS.md`, `space.toml`, and sibling Artifacts under `artifacts/<name>.<ext>`.
//! Previous versions are snapshotted automatically under `artifacts/.history/`.
//!
//! Sibling artifacts inside the same Space can reference each other by relative filename
//! (for example, `dashboard.html` loading `./data.json` or `./diagram.svg`), served locally
//! over loopback (`127.0.0.1`) via [`serve::ArtifactServer`] so browser `fetch()` works
//! without `file://` CORS restrictions.
//!
//! Implements [`omakai_core::ToolProvider`] so space and artifact tools stay deferred behind
//! `find_tools` and `call_tool`, preserving the fixed 6-tool prompt and cache.

pub mod open;
pub mod serve;
pub mod store;
mod tools;

pub use open::{close_preview_window, open_default, open_editor, open_webapp, open_webapp_with_path};
pub use serve::{ArtifactServer, PanelAction, PanelMode, WebAskHandler, request_launch_ticket, request_panel_action};
pub use store::{
    ArtifactContent, ArtifactWriteResult, DEFAULT_SPACE, SpaceDetail, Spaces, check_slug, normalize_format,
};

pub use tools::SessionSpaceFn;

use async_trait::async_trait;
use omakai_core::{Tool, ToolProvider};
use std::sync::Arc;

pub struct SpacesHost {
    tools: Vec<Arc<dyn Tool>>,
}

impl SpacesHost {
    pub fn new(spaces: Arc<Spaces>) -> Arc<Self> {
        Self::new_with_base_url(spaces, None)
    }

    pub fn new_with_base_url(spaces: Arc<Spaces>, base_url: Option<String>) -> Arc<Self> {
        Arc::new(Self { tools: tools::all_tools(spaces, base_url, None) })
    }

    /// Like [`Self::new_with_base_url`], knowing which Space each session is bound to, so
    /// the question about removing or opening an artifact names the Space it is in.
    pub fn new_for_sessions(spaces: Arc<Spaces>, base_url: Option<String>, session_space: SessionSpaceFn) -> Arc<Self> {
        Arc::new(Self { tools: tools::all_tools(spaces, base_url, Some(session_space)) })
    }
}

#[async_trait]
impl ToolProvider for SpacesHost {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
}
