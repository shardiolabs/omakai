//! `~/.config/omakai/config.toml`. Every field has a default, so an empty or missing file works.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub system: SystemConfig,
    pub agent: AgentConfig,
    pub model: ModelConfig,
    pub keystone: KeystoneConfig,
    pub omarchy_models: OmarchyModelsConfig,
    pub cloud: CloudConfig,
    pub approvals: ApprovalConfig,
    pub mcp: McpConfig,
    pub browser: BrowserConfig,
    pub channels: ChannelsConfig,
    pub computer: ComputerConfig,
    pub skills: SkillsConfig,
    pub sandbox: SandboxConfig,
    pub spaces: SpacesConfig,
    pub vault: VaultConfig,
    pub sudo: SudoConfig,
    pub subagents: SubagentsConfig,
    pub voice: VoiceConfig,
}

/// Configured system/desktop profile (`[system] profile = "auto" | "generic" | "omarchy"`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SystemProfileSetting {
    /// Detect Omarchy once at daemon startup; fall back to `generic`.
    #[default]
    Auto,
    /// Portable Linux / headless / non-Omarchy profile (4 core tools).
    Generic,
    /// Omarchy / Arch Linux / Hyprland desktop profile (6 core tools).
    Omarchy,
}

impl SystemProfileSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Generic => "generic",
            Self::Omarchy => "omarchy",
        }
    }
}

/// Resolved runtime profile pinned once for the lifetime of a daemon run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SystemProfile {
    Generic,
    #[default]
    Omarchy,
}

impl SystemProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Omarchy => "omarchy",
        }
    }

    /// Capability tags active under this profile for filtering `SKILL.md` `requires` lists.
    pub fn capabilities(self) -> &'static [&'static str] {
        match self {
            Self::Generic => &[],
            Self::Omarchy => &["omarchy"],
        }
    }

    /// Convert into an explicit [`SystemProfileSetting`] so `Config` can pin the resolved choice.
    pub fn into_setting(self) -> SystemProfileSetting {
        match self {
            Self::Generic => SystemProfileSetting::Generic,
            Self::Omarchy => SystemProfileSetting::Omarchy,
        }
    }
}

/// Host OS and desktop profile configuration (`[system]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SystemConfig {
    /// `"auto"` (default), `"generic"`, or `"omarchy"`.
    #[serde(default)]
    pub profile: SystemProfileSetting,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Model calls allowed in one user turn before the turn stops.
    pub max_steps: u32,
    /// Tool calls allowed to execute in one user turn before further calls are refused. `0` disables the limit.
    pub max_tool_calls: usize,
    /// Mutating (non-read-only) tool calls allowed to execute in one user turn before further mutations are refused. `0` disables the limit.
    pub max_mutations: usize,
    /// Active execution time limit in seconds for one user turn, excluding time spent waiting on human approval. `0` disables the limit.
    pub max_active_secs: u64,
    /// Consecutive identical failures of the same `(tool, arguments)` within one turn before the circuit breaker stops retrying it. `0` disables the breaker.
    pub max_repeat_failures: usize,
    /// Budget for the fixed prompt (system prompt, tool definitions, skill index), in tokens.
    pub fixed_prompt_tokens: u32,
    /// Largest tool result passed to the model, in bytes.
    pub tool_output_bytes: usize,
    pub max_output_tokens: u32,
    /// How hard a local model thinks before it answers, sent as `reasoning_effort` with
    /// every call to it: `none`, `minimal`, `low`, `medium` or `high`. Less thinking means
    /// the answer starts sooner; skills carry the knowledge instead. `""` sends nothing and
    /// leaves the model at its own default. Never sent to a model that is not local.
    pub reasoning_effort: Option<String>,
    /// Have a local model read ahead (the fixed prompt, the conversation, the desktop
    /// context) when it loads, when a client says a question is coming and after each
    /// answer, so a question only waits for its own words to be read.
    pub warm_up: bool,
    /// Put the Omarchy commands that may fit a request after it, so the model need not
    /// search for them. On the benchmark this took the pass rate from 73% to 81% and
    /// nearly halved the time per task; the price is that an answer to a request that gets
    /// them starts about a second later. On by default.
    pub command_hints: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 12,
            max_tool_calls: 48,
            max_mutations: 24,
            max_active_secs: 0,
            max_repeat_failures: 3,
            fixed_prompt_tokens: 4000,
            tool_output_bytes: 8000,
            max_output_tokens: 2048,
            reasoning_effort: Some("minimal".into()),
            warm_up: true,
            command_hints: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    /// Kept so older config files load. It no longer selects one backend: Keystone recipes,
    /// Omarchy's local models and every endpoint are all listed, and `omakai model use`
    /// switches between them. `endpoint` or `cloud` here only makes the old
    /// `[model.endpoint]` or `[cloud]` entry the model in use until another one is chosen.
    pub provider: String,
    /// Recipe started when none is recorded in model.toml.
    pub default_recipe: Option<String>,
    /// Start the last used (or default) recipe when the daemon starts.
    pub autostart: bool,
    /// The old single endpoint. Still read: it is listed as one more endpoint when it is
    /// changed from the default or `provider = "endpoint"`. New ones go in `endpoints`.
    pub endpoint: EndpointConfig,
    /// `[[model.endpoints]]`: named OpenAI-compatible servers, on this machine or not.
    /// None by default. `omakai model endpoint add` keeps its own in `endpoints.toml`.
    pub endpoints: Vec<EndpointEntry>,
    /// Extra recipe directories, searched after the user and shipped ones.
    pub recipe_dirs: Vec<PathBuf>,
    /// `smart`: a local model is put to sleep (its memory freed) while unused and loaded
    /// again when a question is coming. `always_on`: it stays loaded. `omakai model keep`
    /// changes it without editing this file.
    pub keep: String,
    /// Smart mode: sleep after this long without use, on mains power. 0: never for idleness.
    pub sleep_after_secs: u64,
    /// The same on battery.
    pub sleep_after_secs_on_battery: u64,
    /// Smart mode: sleep soon after the screen is locked.
    pub sleep_when_locked: bool,
    /// Smart mode: sleep when another program starts using the GPU while the model is idle.
    pub yield_gpu: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self { provider: "keystone".into(), default_recipe: None, autostart: true, endpoint: EndpointConfig::default(), endpoints: vec![],
            recipe_dirs: vec![],
            keep: "smart".into(),
            sleep_after_secs: 900,
            sleep_after_secs_on_battery: 180,
            sleep_when_locked: true,
            yield_gpu: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EndpointConfig {
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the key. Empty: no key.
    pub api_key_env: String,
    pub context_tokens: u32,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self { base_url: "http://127.0.0.1:8080/v1".into(), model: "default".into(), api_key_env: String::new(), context_tokens: 32768 }
    }
}

/// True when `model` asks Omakai to discover and select a tool-capable chat model
/// dynamically from the endpoint's `/models` listing.
pub fn is_auto_model(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("auto")
}

/// One named OpenAI-compatible endpoint: a `[[model.endpoints]]` entry in config.toml or
/// an `[[endpoints]]` entry in `endpoints.toml`. The key itself is never stored here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EndpointEntry {
    pub name: String,
    pub base_url: String,
    /// Sent as `model` in chat requests, or `"auto"` for dynamic `/models` discovery.
    pub model: String,
    /// Name of the environment variable holding the key. Empty: none.
    pub api_key_env: String,
    /// File holding the key: the bare key, or JSON with an `api_key` field.
    pub api_key_file: Option<PathBuf>,
    pub context_tokens: u32,
    /// Optional ordered preference list of concrete model IDs consulted when `model = "auto"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_models: Vec<String>,
    /// Ordered sibling endpoint names tried before the first streamed token when this endpoint fails.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// Required when any fallback endpoint uses a different origin (`scheme://host[:port]`) than `base_url`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_cross_origin_fallback: bool,
    /// Pre-first-token deadline in seconds, used only when `fallbacks` is non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_timeout_secs: Option<u64>,
    /// Consecutive pre-first-token failures on a leg before opening its cooldown breaker (default 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breaker_failures: Option<u32>,
}

impl Default for EndpointEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            base_url: String::new(),
            model: String::new(),
            api_key_env: String::new(),
            api_key_file: None,
            context_tokens: 32768,
            prefer_models: Vec::new(),
            fallbacks: Vec::new(),
            allow_cross_origin_fallback: false,
            first_token_timeout_secs: None,
            breaker_failures: None,
        }
    }
}

/// Omarchy's own local models (`omarchy models`, newer Omarchy). Listed next to the
/// Keystone recipes when the command exists; a machine without it lists none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OmarchyModelsConfig {
    pub enabled: bool,
    pub binary: String,
    /// Seconds to wait for a model to load.
    pub start_timeout_secs: u64,
    /// Seconds to wait for a model to be gone after asking it to stop.
    pub stop_timeout_secs: u64,
}

impl Default for OmarchyModelsConfig {
    fn default() -> Self {
        Self { enabled: true, binary: "omarchy-models".into(), start_timeout_secs: 300, stop_timeout_secs: 60 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeystoneConfig {
    /// The program that runs model servers. A path is used as it is; a bare name is looked
    /// for on `PATH` and in `~/.local/bin`.
    pub binary: String,
    /// The Keystone server role document, passed as `--config`. `None`: let Keystone find the running role.
    pub server_config: Option<PathBuf>,
    /// OpenAI-compatible inference endpoint of the Keystone server.
    pub base_url: String,
    /// File holding the inference API key: either the bare key or JSON with an `api_key` field.
    pub api_key_file: Option<PathBuf>,
    /// Seconds to wait for a deployment to become ready.
    pub start_timeout_secs: u64,
    /// Seconds to wait, after Keystone accepts a stop, for the deployment to be seen stopped.
    pub stop_timeout_secs: u64,
}

impl Default for KeystoneConfig {
    fn default() -> Self {
        Self {
            binary: "keystone".into(),
            server_config: None,
            base_url: "http://127.0.0.1:8443/v1".into(),
            api_key_file: None,
            start_timeout_secs: 300,
            stop_timeout_secs: 60,
        }
    }
}

/// The old cloud section. Still read: with `enabled = true` it is listed as one more
/// endpoint. Nothing is sent to it unless it is enabled and then chosen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CloudConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub context_tokens: u32,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self { enabled: false, base_url: String::new(), model: String::new(), api_key_env: String::new(), context_tokens: 128000 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalConfig {
    /// Seconds an approval asked at the desktop waits before it counts as denied.
    /// `0` waits until it is answered or the turn is stopped.
    pub timeout_secs: u64,
    /// The same for an approval asked in a channel (WhatsApp, Telegram), where the person
    /// may read the question hours later. `0`, the default, waits until it is answered or
    /// the turn is stopped; waiting allows nothing.
    pub channel_timeout_secs: u64,
    /// Also raise a desktop notification with Allow/Deny actions.
    pub notify: bool,
    /// Approval mode: `ask` (default), `auto` (decision model via Keystone), or `bypass`.
    /// `omakai mode <ask|auto|bypass>` changes it without editing this file.
    pub mode: omakai_proto::ApprovalMode,
    /// Ask for approval on state-changing tools after a session reads untrusted MCP tool
    /// output, untrusted shell command output, or untrusted metadata, even when `bypass`,
    /// `auto`, or session-allow is on.
    pub ask_after_untrusted: bool,
    /// Command prefixes (e.g. `["gh", "curl", "git log", "shardio-ops* logs"]`) whose `shell`
    /// tool output is marked untrusted so `ask_after_untrusted` taints the session. A bare
    /// first token (no `/`) may end with a single `*` after a non-empty stem. Empty by default.
    #[serde(default)]
    pub untrusted_shell_prefixes: Vec<String>,
    /// Command prefixes (e.g. `["shardio-ops* episodes", "t3-escalate list"]`) whose `shell`
    /// calls are classified `Risk::ReadOnly` when every simple command in the line matches one
    /// of these prefixes (or pipes into a stdin-only `head`/`tail`/`wc`/`grep`/`jq` filter with
    /// no file arguments) without variables, command substitutions, control-flow blocks,
    /// environment overrides, or file redirections. Note that configuring a prefix trusts all
    /// flags and positional arguments accepted by that subcommand. Empty by default.
    #[serde(default)]
    pub read_only_shell_prefixes: Vec<String>,
    /// During unattended trigger runs, refuse subsequent state-changing (`Risk::Ask`) tool
    /// calls once the session is tainted by untrusted output, even when matched by `--allow`
    /// (unless `allow_tainted_writes = true` is set on that trigger). On by default.
    #[serde(default = "default_true")]
    pub unattended_refuse_writes_when_tainted: bool,
    /// Decision model settings used when approval mode is `auto`.
    pub decision: DecisionModelConfig,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 120,
            channel_timeout_secs: 0,
            notify: true,
            mode: omakai_proto::ApprovalMode::Ask,
            ask_after_untrusted: true,
            untrusted_shell_prefixes: Vec::new(),
            read_only_shell_prefixes: Vec::new(),
            unattended_refuse_writes_when_tainted: true,
            decision: DecisionModelConfig::default(),
        }
    }
}

/// Decision model configuration for `auto` approval mode (Keystone `POST /v1/systemone`,
/// e.g. `clef-flash-q4km-8gib`). Always fails closed to asking the user on error or low confidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionModelConfig {
    /// Keystone deployment name to query at `POST /v1/systemone`.
    pub model: String,
    /// Optional inference base URL override. Empty uses `[keystone] base_url`.
    pub base_url: String,
    /// Optional API key file override. Empty uses `[keystone] api_key_file`.
    pub api_key_file: Option<PathBuf>,
    /// Minimum calibrated `allow` probability required to execute without asking (0.0..=1.0).
    pub min_allow_probability: f64,
    /// HTTP timeout in seconds per decision call.
    pub timeout_secs: u64,
    /// Optional skill name whose body/policy encodes custom auto-approval rules.
    pub policy_skill: String,
}

impl Default for DecisionModelConfig {
    fn default() -> Self {
        Self {
            model: "clef-flash-q4km-8gib".into(),
            base_url: String::new(),
            api_key_file: None,
            min_allow_probability: 0.85,
            timeout_secs: 15,
            policy_skill: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Seconds one MCP tool call may take.
    pub call_timeout_secs: u64,
    /// Enable DPoP proof-of-possession where a server asks for it. Off: not part of the MCP spec yet.
    pub dpop: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self { call_timeout_secs: 60, dpop: false }
    }
}

/// Remote `/s/<token>` browser sharing level when `tailscale` or `live_public_url` is active.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserShareMode {
    /// Disable `/s/<token>` browser viewer links (`/v/`, `/a/`, and `/d/` links remain unaffected).
    Off,
    /// Watch-only `/s/<token>` links: viewers can watch frames and stop a running task, never take control or approve.
    View,
    /// Interactive `/s/<token>` links on writable channels (watch-only on `read-only` channels).
    #[default]
    Takeover,
}

fn default_browser_share_ttl_secs() -> u64 {
    900
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    /// Expose browser navigation tools (`browser__*`, deferred behind `find_tools`/`call_tool`).
    /// Off by default; opt in under `[browser]` in config.toml.
    pub enabled: bool,
    /// Chrome DevTools Protocol HTTP endpoint of a running browser.
    pub cdp_url: String,
    /// Optional browser binary (`chromium`, `google-chrome-stable`, `brave`, ...). Empty: auto-detect on PATH.
    pub binary: String,
    /// Launch a local browser with `--remote-debugging-port` in an isolated profile when
    /// nothing is listening at `cdp_url`. Off by default.
    pub auto_launch: bool,
    /// Allow attaching to an already-running browser at `cdp_url` that Omakai did not launch.
    /// Off by default so Omakai never reads a logged-in profile unasked.
    pub attach_existing: bool,
    /// Launch the managed browser headless when `auto_launch` starts it.
    pub headless: bool,
    /// Simulate natural human-like browser interaction (curved pointer movement,
    /// character-by-character typing cadence, and interactive homepage search). Off by default.
    pub humanized: bool,
    /// Allow a non-loopback `cdp_url`. Off by default so CDP stays local to this machine.
    pub allow_remote: bool,
    /// Seconds one browser action may take.
    pub timeout_secs: u64,
    /// Largest page snapshot / tool result returned to the model, in bytes.
    pub output_bytes: usize,
    /// Offer a live view of the managed browser to channels, reached over Tailscale Serve
    /// HTTPS on the tailnet (`omakaid --tailscale`). Off by default.
    pub tailscale: bool,
    /// HTTPS port `tailscale serve` listens on when `tailscale = true`.
    pub tailscale_port: u16,
    /// Loopback address the live view listens on. Empty means `127.0.0.1:18443`. An
    /// address another machine could reach is refused.
    pub live_bind: String,
    /// The `https://` address of the user's own proxy in front of `live_bind`, instead of
    /// Tailscale. Setting it turns the live view on. Empty by default.
    pub live_public_url: String,
    /// Tailscale logins allowed to open the live view. Empty under `tailscale = true` means
    /// the Tailscale user who owns this machine; a machine with no owner then gets no live view.
    #[serde(default)]
    pub live_allowed_users: Vec<String>,
    /// Exact `http(s)://host[:port]` origins that `browser__*` agent tools are forbidden to
    /// open, read, click, or type into (automatically unioned with all channels' `mini_app_origins`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_origins: Vec<String>,
    /// Remote `/s/<token>` browser viewer capability: `"off"`, `"view"` (watch-only), or `"takeover"` (default).
    #[serde(default)]
    pub share_mode: BrowserShareMode,
    /// Lifetime in seconds for `/s/<token>` browser viewer links (`30..=7200`, default `900`).
    #[serde(default = "default_browser_share_ttl_secs")]
    pub share_ttl_secs: u64,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cdp_url: "http://127.0.0.1:9222".into(),
            binary: String::new(),
            auto_launch: false,
            attach_existing: false,
            headless: false,
            humanized: false,
            allow_remote: false,
            timeout_secs: 20,
            output_bytes: 16_000,
            tailscale: false,
            tailscale_port: 8443,
            live_bind: String::new(),
            live_public_url: String::new(),
            live_allowed_users: Vec::new(),
            blocked_origins: Vec::new(),
            share_mode: BrowserShareMode::Takeover,
            share_ttl_secs: default_browser_share_ttl_secs(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelsConfig {
    pub telegram: TelegramChannelConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramChannelConfig {
    /// Exact `https://host[:port]` origins allowed to open inside Telegram Mini App (`web_app`)
    /// buttons across all private Telegram channels, and automatically added to `[browser] blocked_origins`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mini_app_origins: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    /// Also load the skills Omarchy ships for coding agents. Off by default: they are long
    /// and written for large models, and they crowd the index a small model has to read.
    pub include_omarchy: bool,
    /// Skill names disabled by the user. Excluded from the prompt index and `load_skill`.
    #[serde(default)]
    pub disabled: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    /// Run `shell` and `vault__exec` tool commands inside Linux `bwrap` (bubblewrap): read-only
    /// `/`, private `/tmp`, and writable `cwd` plus `rw_paths`. Off by default.
    pub shell: bool,
    /// Enforce a zero-root Linux Landlock ABI 3+ filesystem write guard on non-root `shell`
    /// and `vault__exec` commands when `bwrap` (`shell = true`) is not active. `ReadOnly`
    /// shell calls may write only to `/dev/null` and `/dev/shm`; other calls may write only
    /// to non-home `cwd`, `/tmp`, `/var/tmp`, `/dev/null`, `/dev/shm`, and `rw_paths`.
    /// Fails closed on non-Linux or kernels below Landlock ABI 3. Off by default.
    #[serde(default)]
    pub write_guard: bool,
    /// Extra directories mounted read-write inside the shell sandbox (or allowed by `write_guard`).
    pub rw_paths: Vec<PathBuf>,
    /// Extra directories mounted read-only inside the shell sandbox.
    pub ro_paths: Vec<PathBuf>,
    /// Drop network access (`--unshare-net`) inside the shell sandbox.
    pub unshare_net: bool,
    /// Override path to the `bwrap` binary (defaults to searching `PATH`).
    pub bwrap_binary: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpacesConfig {
    /// Let the model read and write artifacts: offer the `spaces` skill and the deferred
    /// `space__*` and `artifact__*` tools. Off by default, so a setup that does not use
    /// Spaces sends the model nothing it did not send before. The `omakai space` and
    /// `omakai artifact` commands work either way.
    pub tools: bool,
    /// Host the token-authenticated loopback HTTP server for Space artifact previews in `omakaid`.
    /// On by default; set `false` to disable the daemon HTTP listener.
    pub artifact_server: bool,
    /// Let a channel open a Space's artifacts over the live view's HTTPS address (`/spaces`
    /// in a chat). Off by default: it lets every channel read every Space from outside this
    /// machine. Separate from `artifact_server`, which never leaves loopback.
    pub remote_view: bool,
}

impl Default for SpacesConfig {
    fn default() -> Self {
        Self { tools: false, artifact_server: true, remote_view: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VaultConfig {
    /// Expose deferred credential vault tools (`vault__list`, `vault__request`, `vault__exec`). Off by default.
    pub enabled: bool,
    /// Seconds one `vault__exec` command may run.
    pub timeout_secs: u64,
    /// Largest `vault__exec` output passed to the model, in bytes (after redaction).
    pub output_bytes: usize,
}

impl Default for VaultConfig {
    fn default() -> Self {
        Self { enabled: false, timeout_secs: 60, output_bytes: 8000 }
    }
}

/// Running a few named things as root. Off by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SudoConfig {
    /// Let the `shell` tool install packages, update the system and restart services as
    /// root, through the helper `omakai sudo setup` installs. Nothing else runs as root.
    pub enabled: bool,
    /// Also let `omarchy update` run: the whole update, which needs root for many
    /// different things. While it runs, this user can run anything as root. Needs
    /// `enabled`, and `omakai sudo setup --full-update` on the machine.
    pub full_update: bool,
    /// Let the `shell` tool run any command with `sudo`, as it is written, and let Omarchy
    /// commands that need root run. This user then has root without a password, always.
    /// Needs `enabled`, and `omakai sudo setup --all` on the machine.
    pub all: bool,
    /// Seconds one root command may run. A system update takes far longer than a shell command.
    pub timeout_secs: u64,
}

impl Default for SudoConfig {
    fn default() -> Self {
        Self { enabled: false, full_update: false, all: false, timeout_secs: 1800 }
    }
}

/// Sub-agents: the deferred `agent__run` tool, which hands self-contained tasks to fresh
/// sessions and returns only their short results. Off by default, so a setup that does not
/// use them sends the model nothing it did not send before (the `sub-agents` skill is left
/// out of the skill list too).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubagentsConfig {
    /// Offer `agent__run` through `find_tools`, and the `sub-agents` skill.
    pub enabled: bool,
    /// Sub-agents running at once, across the whole daemon. They share the one model, so
    /// more only helps while some of them wait on a tool.
    pub max_parallel: u32,
    /// Model calls one sub-agent may make. Never more than `[agent] max_steps`.
    pub max_steps: u32,
    /// Seconds one `agent__run` call may take before every sub-agent still running is stopped.
    pub timeout_secs: u64,
}

impl Default for SubagentsConfig {
    fn default() -> Self {
        Self { enabled: false, max_parallel: 2, max_steps: 20, timeout_secs: 900 }
    }
}

/// The root-owned helper sudo is allowed to run without a password. The path is fixed:
/// the sudoers rule names it, and a path from a file the user can write would not do.
pub const ROOT_HELPER: &str = "/usr/local/lib/omakai/omakai-root";

/// Pointer movement and typing speed profile for Wayland computer use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PointerSpeed {
    /// Curved Bézier pointer glide and natural typing cadence.
    Human,
    /// Short, brisk Bézier pointer glide and quick typing cadence.
    Fast,
    /// Immediate pointer jump and fast burst typing (default unless `humanized = true`).
    #[default]
    Instant,
}

/// Native Wayland/Hyprland desktop computer use (`computer__*` deferred tools). Off by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerConfig {
    /// Set true to expose `computer__*` deferred tools and the `computer-use` skill.
    pub enabled: bool,
    /// Dry-run mode: validate and report planned pointer/keyboard actions without injecting
    /// real input into the desktop.
    pub dry_run: bool,
    /// Simulate natural human-like interaction (curved pointer movement and character-by-character
    /// typing cadence). Off by default. Kept for backward compatibility; when `pointer_speed`
    /// is unset, `humanized = true` selects `PointerSpeed::Human` and `humanized = false`
    /// selects `PointerSpeed::Instant`.
    pub humanized: bool,
    /// Pointer movement and typing speed (`human`, `fast`, or `instant`). When omitted,
    /// falls back to `humanized` (`true` -> `human`, `false` -> `instant`).
    #[serde(default)]
    pub pointer_speed: Option<PointerSpeed>,
    /// Maximum screenshot width in pixels sent to the vision model (default: 1024).
    pub max_width: u32,
    /// Serve a live desktop + voice page (`/d/<token>`) to channels over Tailscale HTTPS.
    pub remote_view: bool,
    /// Optional OpenAI-compatible `/v1` TTS base URL (e.g. a local `fishaudio/s2-pro` endpoint)
    /// used by `/d/<token>/voice` to synthesize neural spoken replies. When empty, falls back to
    /// `[voice.tts]` if enabled, otherwise browser speech synthesis.
    pub tts_url: String,
    /// TTS model name sent to `{tts_url}/audio/speech` (default: `fishaudio/s2-pro`).
    pub tts_model: String,
    /// Optional voice identifier sent to `{tts_url}/audio/speech`.
    pub tts_voice: String,
    /// Optional environment variable holding the Bearer API key for `tts_url`.
    pub tts_api_key_env: String,
    /// Optional private file path holding the Bearer API key for `tts_url`
    /// (e.g. a Shardio Keystone JSON/YAML/raw key file).
    pub tts_api_key_file: String,
    /// Optional reference audio file path (WAV/MP3) or data URI for zero-shot voice cloning
    /// (such as Fish Audio `s2-pro`, which otherwise picks a random voice per request).
    pub tts_ref_audio: String,
    /// Transcript of `tts_ref_audio`, required by Fish Audio `s2-pro` when `tts_ref_audio` is set.
    pub tts_ref_text: String,
}

impl ComputerConfig {
    /// Effective pointer speed, honoring explicit `pointer_speed` and falling back to legacy `humanized`.
    pub fn effective_pointer_speed(&self) -> PointerSpeed {
        self.pointer_speed.unwrap_or(if self.humanized {
            PointerSpeed::Human
        } else {
            PointerSpeed::Instant
        })
    }
}

impl Default for ComputerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: false,
            humanized: false,
            pointer_speed: None,
            max_width: 1024,
            remote_view: false,
            tts_url: String::new(),
            tts_model: "fishaudio/s2-pro".into(),
            tts_voice: String::new(),
            tts_api_key_env: String::new(),
            tts_api_key_file: String::new(),
            tts_ref_audio: String::new(),
            tts_ref_text: String::new(),
        }
    }
}

/// Native audio input (`input_audio`, e.g. Fish Audio Realtime1-Mini Thinker) and
/// optional streaming text-to-speech (`[voice.tts]`, e.g. `fishaudio/s2-pro`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceConfig {
    /// Send channel voice notes and dropped audio paths directly as OpenAI `input_audio`
    /// WAV attachments instead of transcribing them locally with `superwhisper`.
    /// Off by default so standard text/vision models continue transcribing voice notes cleanly.
    pub native_audio: bool,
    pub tts: TtsConfig,
}

/// OpenAI-compatible `/v1/audio/speech` text-to-speech endpoint (e.g. Shardio Keystone / vLLM-Omni
/// serving `fishaudio/s2-pro`). Off by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TtsConfig {
    /// Enable speech synthesis for `omakai speak`, optional voice replies in channels,
    /// and `/screen` live desktop voice replies when `[computer] tts_url` is unset.
    pub enabled: bool,
    /// Base URL ending in `/v1` or `/audio/speech` (e.g. `http://127.0.0.1:8091/v1` or a remote Shardio Keystone host).
    pub base_url: String,
    /// Model identifier sent to `/audio/speech` (default: `fishaudio/s2-pro`).
    pub model: String,
    /// Optional voice name; empty leaves the server's default or configured reference voice.
    pub voice: String,
    /// Optional environment variable holding the bearer API key.
    pub api_key_env: String,
    /// Optional file holding the bearer API key (bare key, `api_key: ...`, or JSON).
    pub api_key_file: Option<PathBuf>,
    /// Optional reference audio file path (WAV/MP3/OGG/FLAC) or `data:`/`http://`/`https://` URI
    /// for zero-shot voice cloning (such as Fish Audio `s2-pro`, which otherwise picks a random
    /// voice per request).
    #[serde(default)]
    pub ref_audio: String,
    /// Transcript of `ref_audio`, required by Fish Audio `s2-pro` when `ref_audio` is set.
    #[serde(default)]
    pub ref_text: String,
    /// Streaming wire format sent alongside `stream: true`. `vLLM-Omni 0.35.0` S2-Pro
    /// requires `"audio"` to emit raw binary PCM instead of SSE JSON.
    pub stream_format: String,
    /// Output sample rate in Hz for raw PCM16 responses (`fishaudio/s2-pro` outputs 44100 Hz).
    pub sample_rate: u32,
    /// When true, channels reply with a synthesized voice note whenever the user sent audio.
    pub reply_on_voice: bool,
    /// HTTP timeout for a single synthesis call, in seconds.
    pub timeout_secs: u64,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://127.0.0.1:8091/v1".into(),
            model: "fishaudio/s2-pro".into(),
            voice: String::new(),
            api_key_env: String::new(),
            api_key_file: None,
            ref_audio: String::new(),
            ref_text: String::new(),
            stream_format: "audio".into(),
            sample_rate: 44100,
            reply_on_voice: true,
            timeout_secs: 60,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        omakai_proto::paths::config_dir().join("config.toml")
    }

    /// Load from the default path. A missing file gives the defaults.
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let cfg: Self = toml::from_str(&text).with_context(|| {
                    let hint = if toml::from_str::<Self>(&text)
                        .err()
                        .is_some_and(|e| e.to_string().contains("unknown field"))
                    {
                        " (if you upgraded from an older release, rename any old model-runner table to `[keystone]` and run `omakai daemon restart`)"
                    } else {
                        ""
                    };
                    format!("invalid config {}{hint}", path.display())
                })?;
                for raw in &cfg.browser.blocked_origins {
                    validate_exact_origin_syntax(raw, false)
                        .with_context(|| format!("invalid [browser] blocked_origins entry in {}", path.display()))?;
                }
                if !(30..=7200).contains(&cfg.browser.share_ttl_secs) {
                    anyhow::bail!(
                        "invalid [browser] share_ttl_secs = {} in {}: expected 30..=7200 seconds",
                        cfg.browser.share_ttl_secs,
                        path.display()
                    );
                }
                for raw in &cfg.channels.telegram.mini_app_origins {
                    validate_exact_origin_syntax(raw, true).with_context(|| {
                        format!("invalid [channels.telegram] mini_app_origins entry in {}", path.display())
                    })?;
                }
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
}

fn validate_exact_origin_syntax(raw: &str, https_only: bool) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("origin cannot be empty");
    }
    if trimmed.contains('*')
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        anyhow::bail!("`{trimmed}` must be an exact origin without wildcards, backslashes, control characters, or whitespace");
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        anyhow::bail!("`{trimmed}` must start with https://{}", if https_only { "" } else { " or http://" });
    };
    if https_only {
        if !scheme.eq_ignore_ascii_case("https") {
            anyhow::bail!("`{trimmed}` must use https://");
        }
    } else if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        anyhow::bail!("`{trimmed}` must use https:// or http://");
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        anyhow::bail!(
            "`{trimmed}` must be scheme + host (+ optional port) only, with no path, query, fragment, or credentials"
        );
    }
    let host_part = if let Some(bracketed) = rest.strip_prefix('[') {
        let Some((v6, after)) = bracketed.split_once(']') else {
            anyhow::bail!("`{trimmed}` has an unclosed IPv6 host");
        };
        if let Some(port) = after.strip_prefix(':') {
            let p: u16 = port.parse().with_context(|| format!("invalid port in `{trimmed}`"))?;
            if p == 0 {
                anyhow::bail!("port in `{trimmed}` must be non-zero");
            }
        } else if !after.is_empty() {
            anyhow::bail!("invalid authority in `{trimmed}`");
        }
        v6
    } else if let Some((h, port)) = rest.rsplit_once(':') {
        if h.contains(':') {
            anyhow::bail!("IPv6 host in `{trimmed}` must be enclosed in brackets");
        }
        let p: u16 = port.parse().with_context(|| format!("invalid port in `{trimmed}`"))?;
        if p == 0 {
            anyhow::bail!("port in `{trimmed}` must be non-zero");
        }
        h
    } else {
        rest
    };
    if host_part.trim_end_matches('.').is_empty() {
        anyhow::bail!("`{trimmed}` has no host");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load_from(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.model.provider, "keystone");
        assert!(!c.cloud.enabled);
        assert!(c.spaces.artifact_server);
        assert!(!c.spaces.remote_view, "artifacts are not served to channels unless asked for");
        assert!(!c.subagents.enabled, "sub-agents add nothing to what the model is sent unless asked for");
    }

    #[test]
    fn a_subagents_section_keeps_the_defaults_it_does_not_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[subagents]\nenabled = true\nmax_parallel = 3\n").unwrap();
        let c = Config::load_from(&path).unwrap();
        assert!(c.subagents.enabled);
        assert_eq!(c.subagents.max_parallel, 3);
        assert_eq!((c.subagents.max_steps, c.subagents.timeout_secs), (20, 900));
    }

    #[test]
    fn spaces_remote_view_is_off_until_set_and_independent_of_the_loopback_server() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[spaces]\nartifact_server = true\n").unwrap();
        assert!(!Config::load_from(&p).unwrap().spaces.remote_view);
        std::fs::write(&p, "[spaces]\nremote_view = true\nartifact_server = false\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.spaces.remote_view && !c.spaces.artifact_server);
    }

    #[test]
    fn spaces_artifact_server_can_be_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[spaces]\nartifact_server = false\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(!c.spaces.artifact_server);
    }

    #[test]
    fn an_approvals_section_from_before_the_channel_limit_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[approvals]\ntimeout_secs = 30\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.approvals.timeout_secs, 30);
        assert_eq!(c.approvals.channel_timeout_secs, 0, "a channel waits unless told otherwise");
        assert_eq!(c.approvals.mode, omakai_proto::ApprovalMode::Ask, "and asking stays on");
        assert!(c.approvals.untrusted_shell_prefixes.is_empty());
        assert!(c.approvals.read_only_shell_prefixes.is_empty());
        assert!(c.approvals.unattended_refuse_writes_when_tainted);
    }

    #[test]
    fn system_profile_and_shell_taint_approvals_parse_and_keep_defaults() {
        let def = Config::default();
        assert_eq!(def.system.profile, SystemProfileSetting::Auto);
        assert!(def.approvals.untrusted_shell_prefixes.is_empty());
        assert!(def.approvals.read_only_shell_prefixes.is_empty());
        assert!(def.approvals.unattended_refuse_writes_when_tainted);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[system]\nprofile = \"generic\"\n\n[approvals]\nuntrusted_shell_prefixes = [\"gh\", \"curl\"]\nread_only_shell_prefixes = [\"shardio-ops* episodes\", \"echo\"]\nunattended_refuse_writes_when_tainted = false\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.system.profile, SystemProfileSetting::Generic);
        assert_eq!(c.approvals.untrusted_shell_prefixes, vec!["gh", "curl"]);
        assert_eq!(
            c.approvals.read_only_shell_prefixes,
            vec!["shardio-ops* episodes", "echo"]
        );
        assert!(!c.approvals.unattended_refuse_writes_when_tainted);

        std::fs::write(&p, "[system]\nprofile = \"omarchy\"\n").unwrap();
        assert_eq!(Config::load_from(&p).unwrap().system.profile, SystemProfileSetting::Omarchy);

        std::fs::write(&p, "[system]\nprofile = \"unknown\"\n").unwrap();
        assert!(Config::load_from(&p).is_err(), "unknown system profile must be rejected");
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[agent]\nmax_steps = 3\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.agent.max_steps, 3);
        assert_eq!(c.agent.max_tool_calls, 48);
        assert_eq!(c.agent.max_mutations, 24);
        assert_eq!(c.agent.max_active_secs, 0);
        assert_eq!(c.agent.max_repeat_failures, 3);
        assert_eq!(c.agent.tool_output_bytes, 8000);
    }

    #[test]
    fn agent_execution_budgets_default_and_parse_from_toml() {
        let def = Config::default();
        assert_eq!(def.agent.max_tool_calls, 48);
        assert_eq!(def.agent.max_mutations, 24);
        assert_eq!(def.agent.max_active_secs, 0);
        assert_eq!(def.agent.max_repeat_failures, 3);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[agent]\nmax_tool_calls = 10\nmax_mutations = 5\nmax_active_secs = 120\nmax_repeat_failures = 2\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.agent.max_tool_calls, 10);
        assert_eq!(c.agent.max_mutations, 5);
        assert_eq!(c.agent.max_active_secs, 120);
        assert_eq!(c.agent.max_repeat_failures, 2);

        // Zero disables every execution budget and the repeat-failure breaker.
        std::fs::write(
            &p,
            "[agent]\nmax_tool_calls = 0\nmax_mutations = 0\nmax_active_secs = 0\nmax_repeat_failures = 0\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.agent.max_tool_calls, 0);
        assert_eq!(c.agent.max_mutations, 0);
        assert_eq!(c.agent.max_active_secs, 0);
        assert_eq!(c.agent.max_repeat_failures, 0);
    }

    #[test]
    fn endpoints_are_named_entries_and_old_sections_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let text = r#"
[model]
provider = "endpoint"

[model.endpoint]
base_url = "http://127.0.0.1:9000/v1"
model = "old"

[[model.endpoints]]
name = "desk"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"

[[model.endpoints]]
name = "big"
base_url = "https://api.example.invalid/v1"
model = "big-1"
api_key_env = "BIG_KEY"
context_tokens = 128000

[cloud]
enabled = true
base_url = "https://cloud.example.invalid/v1"
model = "c"
"#;
        std::fs::write(&p, text).unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.model.endpoint.model, "old");
        assert_eq!(c.model.endpoints.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["desk", "big"]);
        assert_eq!((c.model.endpoints[0].context_tokens, c.model.endpoints[1].context_tokens), (32768, 128000));
        assert_eq!(c.model.endpoints[1].api_key_env, "BIG_KEY");
        assert!(c.cloud.enabled);
        assert!(Config::default().model.endpoints.is_empty(), "nothing external by default");
    }

    #[test]
    fn unknown_key_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[agent]\nmax_stepz = 3\n").unwrap();
        assert!(Config::load_from(&p).is_err());
    }

    #[test]
    fn skills_disabled_defaults_empty_and_parses() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[skills]\ninclude_omarchy = true\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.skills.include_omarchy);
        assert!(c.skills.disabled.is_empty());

        std::fs::write(&p, "[skills]\ndisabled = [\"find-files\", \"omarchy-themes\"]\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(!c.skills.include_omarchy);
        assert_eq!(c.skills.disabled, ["find-files", "omarchy-themes"]);
    }

    #[test]
    fn computer_humanized_defaults_false_and_parses() {
        let def = Config::default();
        assert!(!def.computer.enabled);
        assert!(!def.computer.dry_run);
        assert!(!def.computer.humanized);
        assert_eq!(def.computer.max_width, 1024);
        assert_eq!(def.computer.pointer_speed, None);
        assert_eq!(def.computer.effective_pointer_speed(), PointerSpeed::Instant);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[computer]\nhumanized = true\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.computer.humanized);
        assert_eq!(c.computer.effective_pointer_speed(), PointerSpeed::Human);

        std::fs::write(&p, "[computer]\npointer_speed = \"fast\"\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.computer.pointer_speed, Some(PointerSpeed::Fast));
        assert_eq!(c.computer.effective_pointer_speed(), PointerSpeed::Fast);

        std::fs::write(&p, "[computer]\nhumanized = true\npointer_speed = \"instant\"\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.computer.effective_pointer_speed(), PointerSpeed::Instant);
    }

    #[test]
    fn browser_humanized_defaults_false_and_parses() {
        assert!(!Config::default().browser.humanized);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[browser]\nhumanized = true\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.browser.humanized);
    }

    #[test]
    fn computer_remote_view_and_tts_defaults_and_parses() {
        let def = Config::default();
        assert!(!def.computer.remote_view);
        assert!(def.computer.tts_url.is_empty());
        assert_eq!(def.computer.tts_model, "fishaudio/s2-pro");
        assert!(def.computer.tts_voice.is_empty());
        assert!(def.computer.tts_api_key_env.is_empty());
        assert!(def.computer.tts_api_key_file.is_empty());
        assert!(def.computer.tts_ref_audio.is_empty());
        assert!(def.computer.tts_ref_text.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[computer]\nremote_view = true\ntts_url = \"http://127.0.0.1:8443/v1\"\ntts_model = \"fishaudio/s2-pro\"\ntts_voice = \"nova\"\ntts_api_key_env = \"TTS_KEY\"\ntts_api_key_file = \"~/.config/omakai/tts.key\"\ntts_ref_audio = \"/tmp/ref.wav\"\ntts_ref_text = \"Hello world\"\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.computer.remote_view);
        assert_eq!(c.computer.tts_url, "http://127.0.0.1:8443/v1");
        assert_eq!(c.computer.tts_model, "fishaudio/s2-pro");
        assert_eq!(c.computer.tts_voice, "nova");
        assert_eq!(c.computer.tts_api_key_env, "TTS_KEY");
        assert_eq!(c.computer.tts_api_key_file, "~/.config/omakai/tts.key");
        assert_eq!(c.computer.tts_ref_audio, "/tmp/ref.wav");
        assert_eq!(c.computer.tts_ref_text, "Hello world");
    }

    #[test]
    fn voice_and_tts_config_defaults_and_parses() {
        let def = Config::default();
        assert!(!def.voice.native_audio);
        assert!(!def.voice.tts.enabled);
        assert_eq!(def.voice.tts.model, "fishaudio/s2-pro");
        assert!(def.voice.tts.ref_audio.is_empty());
        assert!(def.voice.tts.ref_text.is_empty());
        assert_eq!(def.voice.tts.stream_format, "audio");
        assert_eq!(def.voice.tts.sample_rate, 44100);
        assert!(def.voice.tts.reply_on_voice);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[voice]\nnative_audio = true\n[voice.tts]\nenabled = true\nbase_url = \"http://127.0.0.1:8091/v1\"\napi_key_file = \"~/.config/omakai/fish.key\"\nref_audio = \"~/.config/omakai/voice-ref.wav\"\nref_text = \"Hello from reference clip.\"\nreply_on_voice = false\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.voice.native_audio);
        assert!(c.voice.tts.enabled);
        assert_eq!(c.voice.tts.api_key_file, Some(PathBuf::from("~/.config/omakai/fish.key")));
        assert_eq!(c.voice.tts.ref_audio, "~/.config/omakai/voice-ref.wav");
        assert_eq!(c.voice.tts.ref_text, "Hello from reference clip.");
        assert!(!c.voice.tts.reply_on_voice);
    }

    #[test]
    fn sandbox_write_guard_defaults_false_and_parses() {
        let def = Config::default();
        assert!(!def.sandbox.shell);
        assert!(!def.sandbox.write_guard);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");

        // Existing [sandbox] config without write_guard still loads cleanly.
        std::fs::write(&p, "[sandbox]\nshell = false\nrw_paths = [\"/tmp\"]\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(!c.sandbox.write_guard);
        assert_eq!(c.sandbox.rw_paths, [PathBuf::from("/tmp")]);

        std::fs::write(&p, "[sandbox]\nwrite_guard = true\nrw_paths = [\"/var/tmp\"]\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert!(c.sandbox.write_guard);
        assert!(!c.sandbox.shell);
        assert_eq!(c.sandbox.rw_paths, [PathBuf::from("/var/tmp")]);
    }

    #[test]
    fn keystone_section_loads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");

        std::fs::write(&p, "[keystone]\nbase_url = \"http://127.0.0.1:9000/v1\"\nstart_timeout_secs = 420\n").unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.keystone.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(c.keystone.start_timeout_secs, 420);

        // Unknown top-level table gives an actionable hint naming `[keystone]`.
        std::fs::write(&p, "[legacy_runner]\nbase_url = \"http://127.0.0.1:9000/v1\"\n").unwrap();
        let err = Config::load_from(&p).unwrap_err().to_string();
        assert!(err.contains("[keystone]") && err.contains("omakai daemon restart"), "{err}");
    }

    #[test]
    fn browser_share_mode_ttl_and_telegram_mini_app_origins_validate() {
        let def = Config::default();
        assert_eq!(def.browser.share_mode, BrowserShareMode::Takeover);
        assert_eq!(def.browser.share_ttl_secs, 900);
        assert!(def.channels.telegram.mini_app_origins.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[browser]\nshare_mode = \"view\"\nshare_ttl_secs = 300\n\n[channels.telegram]\nmini_app_origins = [\"https://review.example.com:8443\"]\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.browser.share_mode, BrowserShareMode::View);
        assert_eq!(c.browser.share_ttl_secs, 300);
        assert_eq!(c.channels.telegram.mini_app_origins, ["https://review.example.com:8443"]);

        for bad in [
            "[browser]\nshare_ttl_secs = 29\n",
            "[browser]\nshare_ttl_secs = 7201\n",
            "[browser]\nshare_mode = \"bogus\"\n",
            "[channels.telegram]\nmini_app_origins = [\"http://review.example.com\"]\n",
            "[channels.telegram]\nmini_app_origins = [\"https://review.example.com/path\"]\n",
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(Config::load_from(&p).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn auto_model_predicate_and_prefer_models_toml_roundtrip() {
        assert!(is_auto_model("auto"));
        assert!(is_auto_model(" AUTO "));
        assert!(is_auto_model("Auto"));
        assert!(!is_auto_model(""));
        assert!(!is_auto_model("auto-gpt"));
        assert!(!is_auto_model("qwen4-35b-a3b"));

        let default_entry = EndpointEntry {
            name: "shardio".into(),
            base_url: "https://api.shardio.ai/v1".into(),
            model: "auto".into(),
            ..Default::default()
        };
        let encoded_default = toml::to_string(&default_entry).unwrap();
        assert!(!encoded_default.contains("prefer_models"), "{encoded_default}");

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[[model.endpoints]]\nname = \"shardio\"\nbase_url = \"https://api.shardio.ai/v1\"\nmodel = \"auto\"\nprefer_models = [\"qwen4-35b-a3b\", \"gemma4-26b-a4b\"]\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.model.endpoints.len(), 1);
        assert_eq!(c.model.endpoints[0].model, "auto");
        assert_eq!(
            c.model.endpoints[0].prefer_models,
            vec!["qwen4-35b-a3b", "gemma4-26b-a4b"]
        );
    }
}
