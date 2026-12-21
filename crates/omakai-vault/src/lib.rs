//! Local origin-bound credential vault for Omakai.
//!
//! Secrets live outside the LLM context, prompts, tool outputs, and SQLite transcripts.
//! Metadata (`vault.toml`) binds entries to exact web origins or environment variable names;
//! secret values live in the system keyring (`secret-tool` on Linux, `security` Keychain on
//! macOS) with an atomic `0600` file fallback under `state_dir()/vault-secrets/`.
//!
//! Implements [`omakai_core::ToolProvider`] so vault tools (`vault__*`) stay deferred behind
//! `find_tools` and `call_tool`, preserving the fixed 6-tool prompt and cache.

pub mod redact;
pub mod store;
mod tools;
pub mod totp;

pub use redact::redact_secret;
pub use store::{
    FileSecretStore, KeyringOrFile, MAX_SESSION_SECRETS, MemorySecretStore, ResolvedExecEnv, SESSION_SECRET_IDLE,
    SecretStore, SecretToolStore, SecurityKeychainStore, Vault, VaultEntry, VaultKind, canonicalize_origin, check_env_var, check_name,
    default_secret_store,
};
pub use totp::{generate_totp, totp_now, validate_totp_seed};

use async_trait::async_trait;
use omakai_core::config::SandboxConfig;
use omakai_core::{Config, SecretRequester, Tool, ToolProvider};
use std::sync::Arc;

pub struct VaultHost {
    enabled: bool,
    tools: Vec<Arc<dyn Tool>>,
}

impl VaultHost {
    pub fn new(config: &Config) -> Arc<Self> {
        let vault = Arc::new(Vault::default_paths());
        Self::with_vault_and_requester(config, vault, None)
    }

    pub fn with_requester(config: &Config, requester: Arc<dyn SecretRequester>) -> Arc<Self> {
        let vault = Arc::new(Vault::default_paths());
        Self::with_vault_and_requester(config, vault, Some(requester))
    }

    pub fn with_vault(config: &Config, vault: Arc<Vault>) -> Arc<Self> {
        Self::with_vault_and_requester(config, vault, None)
    }

    pub fn with_vault_and_requester(
        config: &Config,
        vault: Arc<Vault>,
        requester: Option<Arc<dyn SecretRequester>>,
    ) -> Arc<Self> {
        Self::with_vault_requester_and_sandbox(config, vault, requester, config.sandbox.clone())
    }

    pub fn with_vault_requester_and_sandbox(
        config: &Config,
        vault: Arc<Vault>,
        requester: Option<Arc<dyn SecretRequester>>,
        sandbox: SandboxConfig,
    ) -> Arc<Self> {
        let tools = if config.vault.enabled {
            tools::all_tools(vault, config.vault.clone(), sandbox, requester)
        } else {
            vec![]
        };
        Arc::new(Self { enabled: config.vault.enabled, tools })
    }
}

#[async_trait]
impl ToolProvider for VaultHost {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.enabled {
            return vec![];
        }
        self.tools.clone()
    }
}
