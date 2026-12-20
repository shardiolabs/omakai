//! The MCP host: connects to the servers listed in `~/.config/omakai/mcp.toml` (local commands
//! over stdio, remote servers over Streamable HTTP with OAuth 2.1) through the official `rmcp`
//! SDK, and offers their tools to the agent as deferred tools named `<server>__<tool>`.

mod config;
mod host;
mod oauth;
mod presets;
mod redact;
mod tokens;
mod tool;

pub use config::{McpFile, RESERVED_NAMES, ServerEntry, Target, is_reserved_name};
pub use presets::{Auth, Preset, PresetOptions, catalog, find_preset, key_storage};
pub use host::{HostOptions, McpHost, ReconnectPolicy};
pub use tokens::{
    FileTokenStore, KeyringOrFile, MemoryTokenStore, SecretToolStore, ServerSecrets, TokenStore, default_token_store,
};
