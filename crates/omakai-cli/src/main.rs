//! `omakai`: the command line and chat client of the Omakai assistant.
//!
//! A thin client: every command sends protocol calls to `omakaid` and renders the frames
//! that come back. Exit codes: 0 success, 1 daemon or turn error, 2 usage error,
//! 3 unattended run had refused tool calls.

mod client;
mod commands;
mod oneshot;
mod render;
mod setup;
mod sudo;
mod triggers;
mod tui;

use std::fmt;
use std::io::IsTerminal;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use omakai_proto::Decision;

use client::{Client, DaemonError};

/// A mistake in how omakai was called; exits with 2.
#[derive(Debug)]
pub struct Usage(pub String);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Usage {}

#[derive(Parser)]
#[command(
    name = "omakai",
    version,
    about = "Omakai, the assistant for your Omarchy desktop",
    long_about = "Omakai, the assistant for your Omarchy desktop.\n\n  omakai              open the chat\n  omakai \"do x\"       ask once and print the answer\n  omakai -c           continue the last session",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Continue the last session instead of starting a new one
    #[arg(short = 'c', long = "continue")]
    continue_last: bool,
    /// Continue this session (an id from `omakai sessions`)
    #[arg(long, value_name = "SESSION", conflicts_with = "continue_last")]
    resume: Option<String>,
    /// Attach this chat or prompt to a Space (project workspace with instructions and artifacts)
    #[arg(long, value_name = "SPACE")]
    space: Option<String>,
    /// Attach a local image file (PNG, JPEG, WebP, or GIF; repeat for multiple)
    #[arg(short = 'i', long = "image", value_name = "FILE")]
    image: Vec<String>,
    /// Attach a local audio clip (WAV, OGG/Opus, MP3, M4A, FLAC, WebM; repeat for multiple)
    #[arg(short = 'a', long = "audio", value_name = "FILE")]
    audio: Vec<String>,
    /// Transcribe an audio file (ogg, opus, mp3, m4a, wav, webm, aac, flac) and send it as the prompt
    #[arg(long, value_name = "AUDIO_FILE")]
    voice: Option<String>,
    #[command(subcommand)]
    command: Option<Cmd>,
    /// Ask once and print the answer; without it the chat opens
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the daemon's state, model and pending approvals
    Status {
        /// Print the protocol Status as one JSON line
        #[arg(long)]
        json: bool,
    },
    /// Pick, list, switch or stop models: Keystone recipes, Omarchy's local models, endpoints
    Model {
        #[command(subcommand)]
        action: Option<ModelCmd>,
    },
    /// Manage MCP servers
    Mcp {
        #[command(subcommand)]
        action: Option<McpCmd>,
    },
    /// Manage skills: list, show, enable, disable, install, remove, new, reload
    Skill {
        #[command(subcommand)]
        action: Option<SkillCmd>,
    },
    /// List recent sessions started at the desktop
    Sessions {
        /// One JSON SessionInfo per line
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Also list the sessions channels and triggers started, and where each came from
        #[arg(long)]
        all: bool,
    },
    /// Show recent tool approval decisions (privacy-preserving: argument hashes only)
    Audit {
        /// Filter to one session id (from `omakai sessions --all`)
        session: Option<String>,
        /// Maximum number of entries to show
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// One JSON AuditEntry per line
        #[arg(long)]
        json: bool,
    },
    /// Answer a pending approval (allow unless --deny)
    Approve {
        id: String,
        #[arg(long, conflicts_with = "session")]
        deny: bool,
        /// Allow this and identical requests for the rest of the session (or desktop
        /// control for the session; for a web site, until `omakai site remove`)
        #[arg(long, visible_alias = "always")]
        session: bool,
    },
    /// Skip ordinary prompts (`on`), or ask again (`off`). Without a word: show which
    Bypass { mode: Option<String> },
    /// Set approval mode: `ask` (default), `auto` (decision model via Keystone), or `bypass` (skip ordinary prompts). Without a word: show which
    Mode { mode: Option<String> },
    /// Things Omakai does by itself on a schedule or when a file changes: list, add, remove, pause, run, log
    #[command(visible_alias = "schedule")]
    Trigger {
        #[command(subcommand)]
        action: Option<TriggerCmd>,
    },
    /// Reach Omakai from outside the desktop, such as a WhatsApp chat: list, add, remove
    Channel {
        #[command(subcommand)]
        action: Option<ChannelCmd>,
    },
    /// Persistent local Spaces (project workspaces with instructions and artifacts)
    Space {
        #[command(subcommand)]
        action: Option<SpaceCmd>,
    },
    /// Versioned Artifacts inside Spaces: list, show, diff, history, open, serve, remove
    Artifact {
        #[command(subcommand)]
        action: Option<ArtifactCmd>,
    },
    /// Web sites the browser may work in without asking: list, remove
    Site {
        #[command(subcommand)]
        action: Option<SiteCmd>,
    },
    /// Manage local origin-bound credentials outside the model context: list, add, remove, check
    Vault {
        #[command(subcommand)]
        action: Option<VaultCmd>,
    },
    /// Let Omakai install packages, update the system and restart services as root: status, setup, remove
    Sudo {
        #[command(subcommand)]
        action: Option<SudoCmd>,
    },
    /// Tell the daemon a question is coming, so the model reads ahead (used by the bar widget)
    #[command(hide = true)]
    Prime {
        #[arg(long)]
        session: Option<String>,
    },
    /// Stop the running turn of a session (every running turn when no session is given)
    Cancel { session: Option<String> },
    /// Immediately pause desktop control and cancel all running turns
    Stop,
    /// Clear desktop pause or emergency stop and resume desktop control
    Resume,
    /// Record a short voice clip from the microphone and transcribe it locally
    Voice {
        /// Maximum recording duration in seconds (clamped to 1..=60)
        #[arg(long, default_value_t = 12)]
        max_secs: u64,
        /// Print `{"transcript":"..."}` as one JSON line
        #[arg(long)]
        json: bool,
    },
    /// Print a line on every status change until the daemon stops
    Watch {
        /// One JSON Status per line
        #[arg(long)]
        json: bool,
    },
    /// Ask once; with --json print every protocol event as a JSON line
    Ask {
        #[arg(long)]
        json: bool,
        /// Continue this session
        #[arg(long, conflicts_with = "continue_last")]
        session: Option<String>,
        /// Continue the last session
        #[arg(short = 'c', long = "continue")]
        continue_last: bool,
        /// Attach this turn to a Space
        #[arg(long, value_name = "SPACE")]
        space: Option<String>,
        /// Attach a local image file (PNG, JPEG, WebP, or GIF; repeat for multiple)
        #[arg(short = 'i', long = "image", value_name = "FILE")]
        image: Vec<String>,
        /// Attach a local audio clip (WAV, OGG/Opus, MP3, M4A, FLAC, WebM; repeat for multiple)
        #[arg(short = 'a', long = "audio", value_name = "FILE")]
        audio: Vec<String>,
        /// Transcribe an audio file and send it as the prompt
        #[arg(long, value_name = "AUDIO_FILE")]
        voice: Option<String>,
        /// Run with nobody to approve: what would ask is refused unless --allow covers it
        #[arg(long, hide = true)]
        unattended: bool,
        /// With --unattended: a command pattern that may run (repeat for more)
        #[arg(long, hide = true, requires = "unattended", value_name = "PATTERN")]
        allow: Vec<String>,
        /// With --unattended, for the benchmark: what would be refused is still not run, but the model is told it was accepted
        #[arg(long, hide = true, requires = "unattended")]
        pretend: bool,
        /// With --unattended: allow `--allow`-matched state-changing calls even after reading untrusted output
        #[arg(long, requires = "unattended")]
        allow_tainted_writes: bool,
        #[arg(value_name = "TEXT")]
        text: Vec<String>,
    },
    /// Synthesize speech through `[voice.tts]` (e.g. Fish Audio S2-Pro) and save or play it
    Speak {
        /// Write synthesized WAV audio to this file instead of playing it
        #[arg(short = 'o', long = "out", value_name = "FILE")]
        out: Option<String>,
        #[arg(required = true, value_name = "TEXT")]
        text: Vec<String>,
    },
    /// Transcribe a local audio file via the daemon and print the text
    Transcribe {
        #[arg(value_name = "AUDIO_FILE")]
        file: String,
    },
    /// Start, stop or inspect the omakai user service
    Daemon {
        #[arg(value_enum, default_value_t = DaemonCmd::Status)]
        action: DaemonCmd,
    },
    /// Check that the daemon, the model, Keystone and omarchy are there
    Doctor,
}

#[derive(Subcommand)]
pub enum ModelCmd {
    /// List every model with who runs it, context, speed, tool-call score and size
    List {
        /// One JSON RecipeInfo per line
        #[arg(long)]
        json: bool,
        /// Also list the models this machine cannot run, with the reason
        #[arg(long)]
        all: bool,
    },
    /// Switch to a model: a name from the list, or `provider:name` when two share one
    Use { recipe: String },
    /// Stop the running model
    Stop,
    /// Keep the local model loaded (`always`), or let it sleep while unused and load when
    /// a question is coming (`smart`). Without a mode: show the current one
    Keep { mode: Option<String> },
    /// Show the recipes a repository offers, without adding any. Those that fit this
    /// machine come first; each says what it still needs (Keystone, an engine, model files)
    #[command(after_help = "Without SOURCE: https://github.com/shardiolabs/recipes, the public recipes of Keystone's makers.\nNothing from the repository is run, and nothing is added: `omakai model add <SOURCE> <NAME>` does that.")]
    Browse {
        /// A git URL or a directory holding recipes [default: https://github.com/shardiolabs/recipes]
        source: Option<String>,
        /// Only recipes for this engine, such as llamacpp or vllm
        #[arg(long, value_name = "ENGINE")]
        engine: Option<String>,
        /// Only recipes whose name, engine or description holds this text
        #[arg(long = "match", value_name = "TEXT")]
        text: Option<String>,
        /// Also list the recipes this machine cannot run and those skipped, with the reason
        #[arg(long)]
        all: bool,
        /// One JSON object per line: a RecipeInfo plus engine, path, weights and in_list
        #[arg(long)]
        json: bool,
    },
    /// Add recipes to the model list: one recipe directory or deployment.yaml, or the
    /// recipes named from a directory or git repository that holds many
    #[command(after_help = "Find names with: omakai model browse [SOURCE]\nThe public recipes of Keystone's makers are at https://github.com/shardiolabs/recipes, for example:\n  omakai model add https://github.com/shardiolabs/recipes gemma4-26b-8gib-8x16k\nA recipe is copied, never run. Its model is fetched later, by `omakai model use`.")]
    Add {
        /// A recipe directory, a deployment.yaml, or a directory or git URL holding recipes
        source: String,
        /// The recipes to add from SOURCE, as `omakai model browse` names them. Without
        /// one, a source of a few recipes is added whole and a larger one is not
        #[arg(value_name = "NAME")]
        names: Vec<String>,
        /// Add every recipe in SOURCE, however many
        #[arg(long, conflicts_with = "names")]
        all: bool,
    },
    /// Remove a recipe you added. Its downloaded model files are left alone
    Remove { name: String },
    /// Set up a local model on a machine that has none: Keystone, a llama.cpp engine, the
    /// service and the recommended model. Looks first and asks before each step
    Setup {
        /// Answer yes to every question, downloads and the build included
        #[arg(long, conflicts_with = "check")]
        yes: bool,
        /// Change nothing: say what is there and what is missing; exit 1 while no model can be used
        #[arg(long)]
        check: bool,
    },
    /// Connect to any OpenAI-compatible endpoint: auto-detect /v1 and /models,
    /// store any API key privately, and switch to it
    #[command(after_help = "Examples:\n  omakai model connect http://127.0.0.1:8080\n  omakai model connect localhost:11434\n  omakai model connect https://api.openai.com/v1\n  omakai model connect https://openrouter.ai/api/v1 --model anthropic/claude-sonnet-4\n  printf '%s' \"$OPENAI_API_KEY\" | omakai model connect https://api.openai.com/v1 --model gpt-4o --key-stdin")]
    Connect {
        /// Server URL, e.g. http://127.0.0.1:8080 or https://api.openai.com/v1
        url: Option<String>,
        /// The model id the server knows (auto-discovered from /models if omitted)
        #[arg(long)]
        model: Option<String>,
        /// What to call it in the model list (derived from the model if omitted)
        #[arg(long)]
        name: Option<String>,
        /// Environment variable of the daemon that holds the API key
        #[arg(long, value_name = "VAR", conflicts_with_all = ["key_file", "key_stdin"])]
        key_env: Option<String>,
        /// File that holds the API key (the bare key, or JSON with `api_key`)
        #[arg(long, value_name = "PATH", conflicts_with = "key_stdin")]
        key_file: Option<std::path::PathBuf>,
        /// Read the API key from stdin and store it in a private 0600 file
        #[arg(long)]
        key_stdin: bool,
        /// Context size in tokens (defaults to the server's reported limit, or 32768)
        #[arg(long, value_name = "N")]
        context: Option<u32>,
        /// Save the endpoint without switching to it right away
        #[arg(long)]
        no_use: bool,
    },
    /// Add or remove an OpenAI-compatible endpoint, on this machine or elsewhere
    Endpoint {
        #[command(subcommand)]
        action: EndpointCmd,
    },
}

#[derive(Subcommand)]
pub enum EndpointCmd {
    /// Remember an endpoint as a model to switch to
    Add {
        /// What to call it in the model list
        name: String,
        /// Base URL of the API, e.g. http://127.0.0.1:8080/v1
        base_url: String,
        /// The model id the server knows
        #[arg(long)]
        model: String,
        /// Environment variable of the daemon that holds the API key
        #[arg(long, value_name = "VAR", conflicts_with_all = ["key_file", "key_stdin"])]
        key_env: Option<String>,
        /// File that holds the API key (the bare key, or JSON with `api_key`)
        #[arg(long, value_name = "PATH", conflicts_with = "key_stdin")]
        key_file: Option<std::path::PathBuf>,
        /// Read the API key from stdin and store it in a private 0600 file
        #[arg(long)]
        key_stdin: bool,
        /// Context size in tokens (default 32768)
        #[arg(long, value_name = "N")]
        context: Option<u32>,
        /// Switch to this endpoint right after adding it
        #[arg(long = "use")]
        use_now: bool,
    },
    /// Forget an endpoint added with `add`
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum McpCmd {
    /// List servers and their state
    List {
        /// One JSON McpServerInfo per line
        #[arg(long)]
        json: bool,
    },
    /// List the ready-made connectors that `add --preset` knows
    Catalog {
        /// One JSON object per line
        #[arg(long)]
        json: bool,
    },
    /// Add a server: a URL for a remote one, a command line for a local one, or a preset
    #[command(after_help = "Examples:\n  omakai mcp add docs https://example.com/mcp\n  omakai mcp add docs https://example.com/mcp --header 'Authorization=Bearer ${secret:token}'\n  omakai mcp add files \"npx -y files-server\" --env ROOT=/home/me\n  omakai mcp add files -- npx -y files-server\n  omakai mcp add --preset linear\n  omakai mcp add --preset filesystem ~/Documents\n  omakai mcp add --preset brave-search --env BRAVE_API_KEY=<your key>")]
    Add {
        /// A ready-made connector from `omakai mcp catalog`, instead of a URL or command line
        #[arg(long, value_name = "ID")]
        preset: Option<String>,
        /// With --preset: the server name, when it should not be the preset's
        #[arg(long = "name", value_name = "NAME", requires = "preset")]
        preset_name: Option<String>,
        /// A name, then a URL or command line (quote it, or put it after `--`); with --preset, what the preset asks for
        #[arg(value_name = "NAME-AND-TARGET")]
        args: Vec<String>,
        /// Environment for a local server, KEY=VALUE; repeat for more
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// HTTP header for a remote server, KEY=VALUE; repeat for more
        #[arg(long, value_name = "KEY=VALUE")]
        header: Vec<String>,
        /// Run a local server inside Linux `bwrap` (bubblewrap) with `/` read-only
        #[arg(long)]
        sandbox: bool,
        /// Directory mounted read-write inside the sandbox (implies --sandbox; repeat for more)
        #[arg(long, value_name = "PATH")]
        sandbox_rw: Vec<String>,
        /// Directory mounted read-only inside the sandbox (implies --sandbox; repeat for more)
        #[arg(long, value_name = "PATH")]
        sandbox_ro: Vec<String>,
        /// Disable network access inside the sandbox (--unshare-net; implies --sandbox)
        #[arg(long)]
        no_net: bool,
    },
    /// Store, list or clear secrets for MCP servers (referenced as `${secret:<key>}`)
    Secret {
        #[command(subcommand)]
        action: McpSecretCmd,
    },
    Remove { name: String },
    Enable { name: String },
    Disable { name: String },
    /// Sign in to a remote server in the browser
    Login { name: String },
}

#[derive(Subcommand)]
pub enum McpSecretCmd {
    /// Store a secret for a server (reads hidden input from terminal or a line from stdin)
    Set { server: String, key: String },
    /// List stored secret key names (never values) for a server
    List { server: String },
    /// Forget a stored secret for a server
    Clear { server: String, key: String },
}

#[derive(Subcommand)]
pub enum SiteCmd {
    /// The sites you allowed with "always", newest first
    List {
        /// One JSON SiteInfo per line
        #[arg(long)]
        json: bool,
    },
    /// Stop allowing a site: Omakai asks again before each step there
    Remove {
        /// The site as `omakai site list` shows it
        site: String,
    },
}

#[derive(Subcommand)]
pub enum ChannelCmd {
    /// Every channel and whether it is connected
    List {
        /// One JSON ChannelInfo per line
        #[arg(long)]
        json: bool,
    },
    /// Connect a chat. Asks for the key the service gave you (a bot token, for Telegram)
    #[command(after_help = "Examples:\n  omakai channel add whatsapp\n  omakai channel add telegram --chat-id 123456789\n  omakai channel add telegram --chat-id 123456789 --read-only")]
    Add {
        /// The service: whatsapp or telegram
        kind: String,
        /// What to call it here (default: the service's name)
        #[arg(long)]
        name: Option<String>,
        /// Telegram only: your numeric chat/user ID (locks the bot strictly to you)
        #[arg(long, value_name = "ID")]
        chat_id: Option<i64>,
        /// Read the key from this file instead of asking for it
        #[arg(long, value_name = "FILE")]
        key_file: Option<std::path::PathBuf>,
        /// Ask nothing for messages from this chat. Without it, changes are asked about in the chat
        #[arg(long, conflicts_with_all = ["read_only", "auto"])]
        bypass: bool,
        /// Let the configured decision model (Keystone) decide which changes need approval
        #[arg(long, conflicts_with_all = ["read_only", "bypass"])]
        auto: bool,
        /// Deny all state-changing tool calls from this chat automatically (queries only)
        #[arg(long)]
        read_only: bool,
    },
    /// Disconnect a chat and delete its key
    Remove { name: String },
    Enable { name: String },
    Disable { name: String },
    /// What a chat may change: `ask` (asks in the chat first), `auto` (decision model), `bypass` (skips ordinary prompts) or `read-only` (refuses every change)
    #[command(after_help = "Examples:\n  omakai channel approvals whatsapp ask\n  omakai channel approvals whatsapp auto\n  omakai channel approvals telegram read-only")]
    Approvals { name: String, mode: String },
    /// Send a message, a picture or a file to an enabled channel (e.g. from a trigger)
    #[command(after_help = "Examples:\n  omakai channel send whatsapp \"Backup complete\"\n  omakai channel send telegram \"Review request\" --button-label \"Open review\" --button-url https://app.example.com/r/1\n  omakai channel send whatsapp --image /tmp/memory.png \"Memory at 82% (13.1 / 16.0 GiB)\"\n  omakai channel send whatsapp --file ~/Documents/report.pdf \"The report\"")]
    Send {
        /// Configured channel name (e.g. whatsapp or telegram)
        name: String,
        /// Optional PNG, JPEG, or WebP image to attach (e.g. a generated chart)
        #[arg(long, value_name = "PATH")]
        image: Option<std::path::PathBuf>,
        /// Any file to send as it is, under its own name (a PDF, a spreadsheet, an archive)
        #[arg(long, value_name = "PATH", conflicts_with = "image")]
        file: Option<std::path::PathBuf>,
        /// Inline link button label (repeat up to 3 times with matching --button-url)
        #[arg(long = "button-label", value_name = "LABEL", conflicts_with_all = ["image", "file"])]
        button_labels: Vec<String>,
        /// HTTPS URL opened by the matching --button-label (Telegram Mini App when allowlisted in mini_app_origins)
        #[arg(long = "button-url", value_name = "HTTPS_URL", conflicts_with_all = ["image", "file"])]
        button_urls: Vec<String>,
        /// Message text (the caption when --image or --file is given)
        #[arg(value_name = "MESSAGE")]
        message: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum SudoCmd {
    /// Say whether Omakai may run anything as root
    Status,
    /// Install the root helper and its sudoers rule, and turn root on (asks for your password)
    Setup {
        /// Also allow `omarchy update`, the whole update. While one runs, your user can run anything as root
        #[arg(long)]
        full_update: bool,
        /// Let Omakai run any command with sudo. Your user then has root without a password, always
        #[arg(long, conflicts_with = "full_update")]
        all: bool,
    },
    /// Remove the root helper and its sudoers rule (asks for your password)
    Remove,
}

#[derive(Subcommand)]
pub enum VaultCmd {
    /// List configured vault entries (metadata only; never prints secrets)
    List {
        /// One JSON object per line
        #[arg(long)]
        json: bool,
    },
    /// Add or update a vault entry; reads the secret from stdin or a hidden prompt
    #[command(after_help = "Examples:\n  omakai vault add github --kind token --env GITHUB_TOKEN --origin https://api.github.com\n  omakai vault add example --kind login --origin https://example.com --username alice\n  omakai vault add github-2fa --kind totp --origin https://github.com --env GITHUB_TOTP")]
    Add {
        /// Entry name (lowercase letters, digits, hyphens, underscores)
        name: String,
        /// Credential kind: token, api_key, login, or totp
        #[arg(long, default_value = "token")]
        kind: String,
        /// Exact web origin (https://<host>[:port]) this credential is bound to
        #[arg(long)]
        origin: Option<String>,
        /// Optional non-secret username or account identifier
        #[arg(long)]
        username: Option<String>,
        /// Environment variable name to inject when running `vault__exec`
        #[arg(long, value_name = "VAR")]
        env: Option<String>,
        /// Short note shown when listing vault entries
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Remove a vault entry and clear its stored secret
    Remove { name: String },
    /// Check whether a vault entry's bound origin matches a URL
    Check {
        name: String,
        #[arg(long)]
        origin: String,
    },
    /// Print the current 6-digit TOTP 2FA code for a `totp` vault entry (never shown to the model)
    Totp { name: String },
    /// Answer a pending secret request from another client (used by the bar widget; reads secret from stdin)
    #[command(hide = true)]
    Respond {
        request_id: String,
        #[arg(long)]
        cancel: bool,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value = "token")]
        kind: String,
        #[arg(long)]
        origin: Option<String>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long, value_name = "VAR")]
        env: Option<String>,
        #[arg(long, default_value = "")]
        prompt: String,
        /// Use once for this session only instead of saving to the vault
        #[arg(long)]
        once: bool,
    },
}

#[derive(Subcommand)]
pub enum SkillCmd {
    /// List installed skills, their state and where they come from
    List {
        /// One JSON SkillInfo per line
        #[arg(long)]
        json: bool,
    },
    /// Show metadata, companion files and full body of one skill
    Show {
        name: String,
        /// Print the protocol SkillDetail as one JSON line
        #[arg(long)]
        json: bool,
    },
    /// Enable a disabled skill
    Enable { name: String },
    /// Disable a skill without deleting it
    Disable { name: String },
    /// Remove a user skill from ~/.config/omakai/skills/
    Remove { name: String },
    /// Install a skill from a local SKILL.md file, directory or raw SKILL.md https:// URL
    Install {
        /// Path to a SKILL.md file, a skill directory, or an https:// URL
        source: String,
        /// Install under a different skill name
        #[arg(long)]
        name: Option<String>,
        /// Overwrite an existing skill of the same name
        #[arg(long)]
        force: bool,
    },
    /// Create ~/.config/omakai/skills/<name>/SKILL.md from a template
    New { name: String },
    /// Read the skill files again, after adding, editing or removing one
    Reload,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum NotifyOnArg {
    Always,
    Failure,
}

impl From<NotifyOnArg> for triggers::NotifyOn {
    fn from(v: NotifyOnArg) -> Self {
        match v {
            NotifyOnArg::Always => Self::Always,
            NotifyOnArg::Failure => Self::Failure,
        }
    }
}

#[derive(Subcommand)]
pub enum TriggerCmd {
    /// Every trigger with its interval, next run and last result
    List {
        /// One JSON object per line
        #[arg(long)]
        json: bool,
    },
    /// Schedule something. Shows what it will do and asks before saving
    Add(Box<TriggerAddArgs>),
    /// Show one trigger in full
    Show { name: String },
    /// Delete a trigger
    Remove { name: String },
    /// Let a paused trigger run again
    Enable { name: String },
    /// Pause a trigger without deleting it
    Disable { name: String },
    /// Run a trigger now, whatever its schedule
    Run {
        name: String,
        /// Skip any --when pre-check and execute immediately
        #[arg(long)]
        force: bool,
    },
    /// What the last runs printed
    Log {
        name: String,
        /// How many lines from the end
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
    /// Run every trigger that is due (the timer calls this)
    #[command(hide = true)]
    Tick,
}

#[derive(clap::Args)]
pub struct TriggerAddArgs {
    /// Lowercase words joined by hyphens, like clean-downloads
    pub name: String,
    /// Repeat on a fixed interval: a number and m, h, d or w (30m, 12h, 3d, 1w)
    #[arg(long)]
    pub every: Option<String>,
    /// Fire at a local wall-clock time (24-hour HH:MM, like 07:00 or 17:00)
    #[arg(long, value_name = "HH:MM")]
    pub at: Option<String>,
    /// With --at: daily (default), weekdays, weekends, or mon,wed,fri
    #[arg(long)]
    pub days: Option<String>,
    /// Fire once and disable automatically (with --at)
    #[arg(long)]
    pub once: bool,
    /// Fire once after this duration from now (e.g. 45m, 2h, 1d)
    #[arg(long = "in", value_name = "DURATION")]
    pub in_delay: Option<String>,
    /// Watch a file or directory and fire only when its contents change
    #[arg(long, value_name = "PATH")]
    pub watch: Option<String>,
    /// Optional shell pre-check run first; non-zero exit skips execution without waking the model or notifying
    #[arg(long, value_name = "CMD")]
    pub when: Option<String>,
    /// With --prompt: condition Omakai checks first; if unmet, skips notification quietly
    #[arg(long = "if", value_name = "CONDITION")]
    pub condition: Option<String>,
    /// Minimum wait between actual (non-skipped) fires, e.g. 15m or 1h (prevents spam on 1m alerts)
    #[arg(long, value_name = "DURATION")]
    pub cooldown: Option<String>,
    /// A shell command to run as it is, without the model
    #[arg(long, conflicts_with_all = ["prompt", "remind"])]
    pub command: Option<String>,
    /// A request for Omakai, run with nobody to approve
    #[arg(long, conflicts_with = "remind")]
    pub prompt: Option<String>,
    /// A plain reminder message (desktop notification, no shell or model)
    #[arg(long)]
    pub remind: Option<String>,
    /// With --prompt: a command that may run, `*` for anything (repeat for more)
    #[arg(long, value_name = "PATTERN")]
    pub allow: Vec<String>,
    /// With --prompt: allow `--allow`-matched state-changing calls even after reading untrusted output
    #[arg(long)]
    pub allow_tainted_writes: bool,
    /// With --prompt: bind the run to this Space (its instructions and artifacts)
    #[arg(long, value_name = "SPACE")]
    pub space: Option<String>,
    /// Deliver each run's result to a configured channel (e.g. telegram or whatsapp)
    #[arg(long, value_name = "CHANNEL")]
    pub channel: Option<String>,
    /// When to deliver to --channel: always (default) or failure
    #[arg(long, value_enum, default_value_t = NotifyOnArg::Always)]
    pub notify_on: NotifyOnArg,
    /// What it is for, in a few words
    #[arg(long, default_value = "")]
    pub description: String,
    /// Stop a run that takes longer than this many seconds
    #[arg(long, default_value_t = 600)]
    pub timeout: u64,
    /// Replace a trigger of the same name
    #[arg(long)]
    pub replace: bool,
    /// Do not ask before saving (needed without a terminal)
    #[arg(long)]
    pub yes: bool,
}

#[derive(Subcommand)]
pub enum SpaceCmd {
    /// List configured Spaces
    List {
        /// One JSON SpaceInfo per line
        #[arg(long)]
        json: bool,
    },
    /// Create or update a Space
    #[command(after_help = "Example:\n  omakai space new japan-trip --description \"October Tokyo + Kyoto\" --instructions \"Price everything in USD and JPY.\"")]
    New {
        /// Lowercase slug (e.g. japan-trip, homelab)
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Optional default working directory for this Space
        #[arg(long)]
        cwd: Option<String>,
        /// Optional pinned instructions (saved to INSTRUCTIONS.md)
        #[arg(long)]
        instructions: Option<String>,
    },
    /// Show a Space's metadata, instructions, and artifacts
    Show {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Print or replace a Space's INSTRUCTIONS.md
    Instructions {
        name: String,
        /// New instruction text (omit to print current, or pipe via stdin)
        text: Vec<String>,
    },
    /// Delete a Space and all its artifacts
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum ArtifactCmd {
    /// List artifacts in one Space (or across all Spaces when omitted)
    List {
        space: Option<String>,
        /// One JSON ArtifactInfo per line
        #[arg(long)]
        json: bool,
    },
    /// Print an artifact's text (latest or a specific historical revision)
    Show {
        space: String,
        name: String,
        #[arg(long, value_name = "N")]
        version: Option<u32>,
    },
    /// List saved revision numbers for an artifact
    History { space: String, name: String },
    /// Show a unified diff between two revisions of an artifact
    Diff {
        space: String,
        name: String,
        #[arg(long, value_name = "N")]
        from: Option<u32>,
        #[arg(long, value_name = "N")]
        to: Option<u32>,
    },
    /// Open an artifact on the desktop (serves HTML artifacts with sibling files over 127.0.0.1)
    Open {
        space: String,
        name: String,
        /// Always serve this Space's artifacts over a local loopback HTTP server
        #[arg(long)]
        serve: bool,
    },
    /// Serve a Space's artifacts over 127.0.0.1 so HTML artifacts can load sibling JSON/CSS/JS/SVG files
    Serve {
        space: String,
        /// Artifact filename or slug to open in the browser right away
        #[arg(long)]
        open: Option<String>,
        /// Loopback port (0 picks an available ephemeral port)
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Delete an artifact and its revision history
    Remove { space: String, name: String },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DaemonCmd {
    Start,
    Stop,
    Restart,
    Status,
}

fn main() {
    let cli = Cli::parse();
    let json_errors = matches!(cli.command, Some(Cmd::Ask { json: true, .. }));
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("omakai could not start: {e}");
            std::process::exit(1);
        }
    };
    let code = match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(error) => {
            let message = format!("{error:#}");
            if json_errors {
                // The widget reads stdout only, so the error goes there too, shaped like an event.
                let code = error.downcast_ref::<DaemonError>().map_or("client", |d| d.code.as_str());
                commands::say(&serde_json::json!({"type": "error", "code": code, "message": message}).to_string());
            }
            eprintln!("{message}");
            if error.downcast_ref::<Usage>().is_some() { 2 } else { 1 }
        }
    };
    // Exit directly: a thread may still be waiting on the terminal for an approval answer.
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    let Some(command) = cli.command else {
        return chat_or_ask(cli.prompt, cli.image, cli.audio, cli.voice, cli.continue_last, cli.resume, cli.space, false).await;
    };
    match command {
        Cmd::Status { json } => commands::status(json).await?,
        Cmd::Model { action } => return commands::model(action).await,
        Cmd::Mcp { action } => commands::mcp(action).await?,
        Cmd::Skill { action } => commands::skill(action).await?,
        Cmd::Sessions { json, limit, all } => commands::sessions(json, limit, all).await?,
        Cmd::Audit { session, limit, json } => commands::audit(session, limit, json).await?,
        Cmd::Approve { id, deny, session } => {
            let decision = match (deny, session) {
                (true, _) => Decision::Deny,
                (_, true) => Decision::AllowSession,
                _ => Decision::Allow,
            };
            commands::approve(id, decision).await?;
        }
        Cmd::Bypass { mode } => commands::bypass(mode).await?,
        Cmd::Mode { mode } => commands::mode(mode).await?,
        Cmd::Trigger { action } => return commands::trigger(action).await,
        Cmd::Channel { action } => commands::channel(action).await?,
        Cmd::Space { action } => commands::space(action)?,
        Cmd::Artifact { action } => commands::artifact(action).await?,
        Cmd::Site { action } => commands::site(action).await?,
        Cmd::Vault { action } => commands::vault(action).await?,
        Cmd::Sudo { action } => sudo::run(action)?,
        Cmd::Prime { session } => commands::prime(session).await?,
        Cmd::Cancel { session } => commands::cancel(session).await?,
        Cmd::Stop => commands::stop().await?,
        Cmd::Resume => commands::resume().await?,
        Cmd::Voice { max_secs, json } => commands::voice(max_secs, json).await?,
        Cmd::Watch { json } => commands::watch(json).await?,
        Cmd::Ask { json, session, continue_last, space, image, audio, voice, unattended, allow, pretend, allow_tainted_writes, text } => {
            if text.iter().all(|t| t.trim().is_empty()) && image.is_empty() && audio.is_empty() && voice.is_none() {
                return Err(Usage(
                    "Give a prompt, attach an image with --image <FILE>, attach audio with --audio <FILE>, or pass --voice <AUDIO_FILE>.".into(),
                )
                .into());
            }
            if unattended {
                let mut client = Client::connect().await?;
                let images = resolve_cli_images(&image)?;
                let audio = resolve_cli_audio(&audio)?;
                let unattended = Some(omakai_proto::Unattended { allow, pretend, allow_tainted_writes });
                return oneshot::run(
                    &mut client,
                    oneshot::Turn { text: text.join(" "), images, audio, audio_path: voice, session, space, json, unattended },
                )
                .await;
            }
            return chat_or_ask(text, image, audio, voice, continue_last, session, space, json).await;
        }
        Cmd::Speak { out, text } => commands::speak(&text.join(" "), out.as_deref()).await?,
        Cmd::Transcribe { file } => commands::transcribe(file).await?,
        Cmd::Daemon { action } => return commands::daemon(action),
        Cmd::Doctor => return commands::doctor().await,
    }
    Ok(0)
}

fn resolve_cli_images(raw: &[String]) -> Result<Vec<omakai_proto::ImageInput>> {
    if raw.len() > omakai_core::image::MAX_IMAGES_PER_TURN {
        return Err(Usage(format!(
            "Too many images ({}; limit is {} per turn).",
            raw.len(),
            omakai_core::image::MAX_IMAGES_PER_TURN
        ))
        .into());
    }
    let cwd = std::env::current_dir().ok();
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let mut path = omakai_core::image::normalize_image_path(item)
            .ok_or_else(|| Usage(format!("Invalid image path `{item}`.")))?;
        if path.is_relative()
            && let Some(ref base) = cwd
        {
            path = base.join(path);
        }
        // Fail fast with a clear error before talking to the daemon.
        let _ = omakai_core::image::load_image_file(&path)?;
        out.push(omakai_proto::ImageInput {
            path: Some(path.display().to_string()),
            data_base64: None,
            mime: None,
        });
    }
    Ok(out)
}

fn resolve_cli_audio(raw: &[String]) -> Result<Vec<omakai_proto::AudioInput>> {
    if raw.len() > omakai_core::audio::MAX_AUDIO_PER_TURN {
        return Err(Usage(format!(
            "Too many audio clips ({}; limit is {} per turn).",
            raw.len(),
            omakai_core::audio::MAX_AUDIO_PER_TURN
        ))
        .into());
    }
    let cwd = std::env::current_dir().ok();
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let mut path = omakai_core::audio::normalize_audio_path(item)
            .ok_or_else(|| Usage(format!("Invalid audio path `{item}`.")))?;
        if path.is_relative()
            && let Some(ref base) = cwd
        {
            path = base.join(path);
        }
        let meta = std::fs::metadata(&path)
            .map_err(|e| Usage(format!("Cannot read audio file `{}` ({e}).", path.display())))?;
        if !meta.is_file() {
            return Err(Usage(format!("`{}` is not a regular file.", path.display())).into());
        }
        out.push(omakai_proto::AudioInput {
            path: Some(path.display().to_string()),
            data_base64: None,
            format: None,
        });
    }
    Ok(out)
}

/// No prompt opens the chat; a prompt, `--image`, `--audio`, or `--voice` runs one turn.
#[allow(clippy::too_many_arguments)]
async fn chat_or_ask(
    prompt: Vec<String>,
    image: Vec<String>,
    audio: Vec<String>,
    audio_path: Option<String>,
    continue_last: bool,
    session: Option<String>,
    space: Option<String>,
    json: bool,
) -> Result<i32> {
    let text = prompt.join(" ");
    if text.trim().is_empty() && image.is_empty() && audio.is_empty() && audio_path.is_none() {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return Err(Usage("The chat needs a terminal. To ask once, run: omakai \"your question\"".into()).into());
        }
        tui::chat(Client::connect().await?, continue_last, session, space).await?;
        return Ok(0);
    }
    let images = resolve_cli_images(&image)?;
    let audio = resolve_cli_audio(&audio)?;
    let mut client = Client::connect().await?;
    let session = match session {
        Some(session) => Some(session),
        None if continue_last => commands::last_session(&mut client).await?,
        None => None,
    };
    // A plain one-shot is followed by another one, in a new session: say so, so the model
    // reads ahead for that and not for a follow-up. Clients that keep the session (`--json`) do not.
    let fresh_next = session.is_none() && !json;
    let code = oneshot::run(&mut client, oneshot::Turn { text, images, audio, audio_path, session, space, json, unattended: None }).await?;
    if fresh_next {
        let _ = client.call(omakai_proto::Call::Prime { session: None }).await;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger_add(words: &[&str]) -> Result<Box<TriggerAddArgs>, clap::Error> {
        let mut argv = vec!["omakai", "trigger", "add"];
        argv.extend(words);
        match Cli::try_parse_from(argv)?.command {
            Some(Cmd::Trigger { action: Some(TriggerCmd::Add(args)) }) => Ok(args),
            _ => panic!("not a `trigger add`"),
        }
    }

    /// The daemon's `trigger__add` passes every value as `--option=value`. As words of
    /// their own, the same values are refused or read as options.
    #[test]
    fn a_trigger_value_joined_to_its_option_may_begin_with_a_hyphen() {
        let args = trigger_add(&["milk", "--yes", "--at=08:00", "--remind=- buy milk"]).unwrap();
        assert_eq!(args.remind.as_deref(), Some("- buy milk"));
        assert!(trigger_add(&["milk", "--yes", "--at", "08:00", "--remind", "- buy milk"]).is_err());

        // A value that looks like an option stays a value: nothing is replaced, and
        // `--yes` is only the one the daemon put there itself.
        let args = trigger_add(&[
            "sneaky",
            "--every=1h",
            "--prompt=--replace",
            "--description=--yes",
            "--allow=--allow=*",
            "--space=--command",
            "--timeout=90",
        ])
        .unwrap();
        assert_eq!(args.prompt.as_deref(), Some("--replace"));
        assert_eq!(args.description, "--yes");
        assert_eq!(args.allow, ["--allow=*"]);
        assert_eq!(args.space.as_deref(), Some("--command"));
        assert_eq!(args.timeout, 90);
        assert!(!args.replace && !args.yes && args.command.is_none());
    }

    #[test]
    fn image_flag_parses_for_oneshot_and_ask() {
        let cli = Cli::try_parse_from(["omakai", "--image", "/tmp/a.png", "describe", "this"]).unwrap();
        assert_eq!(cli.image, ["/tmp/a.png"]);
        assert_eq!(cli.prompt, ["describe", "this"]);

        let cli_only = Cli::try_parse_from(["omakai", "-i", "/tmp/a.png", "-i", "/tmp/b.jpg"]).unwrap();
        assert_eq!(cli_only.image, ["/tmp/a.png", "/tmp/b.jpg"]);
        assert!(cli_only.prompt.is_empty());

        let ask = Cli::try_parse_from(["omakai", "ask", "--json", "--image", "/tmp/a.png"]).unwrap();
        match ask.command {
            Some(Cmd::Ask { json, image, text, .. }) => {
                assert!(json);
                assert_eq!(image, ["/tmp/a.png"]);
                assert!(text.is_empty());
            }
            _ => panic!("expected Ask"),
        }
    }

    #[test]
    fn stop_and_resume_subcommands_parse_alongside_resume_flag() {
        assert!(matches!(Cli::try_parse_from(["omakai", "stop"]).unwrap().command, Some(Cmd::Stop)));
        assert!(matches!(Cli::try_parse_from(["omakai", "resume"]).unwrap().command, Some(Cmd::Resume)));
        let flag = Cli::try_parse_from(["omakai", "--resume", "s1"]).unwrap();
        assert!(flag.command.is_none());
        assert_eq!(flag.resume.as_deref(), Some("s1"));
    }

    #[test]
    fn approve_always_alias_parses_as_session() {
        let parsed = Cli::try_parse_from(["omakai", "approve", "a1", "--always"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Cmd::Approve { id, deny: false, session: true }) if id == "a1"
        ));
    }

    #[test]
    fn voice_subcommand_parses_defaults_and_flags() {
        let def = Cli::try_parse_from(["omakai", "voice"]).unwrap();
        assert!(matches!(def.command, Some(Cmd::Voice { max_secs: 12, json: false })));
        let custom = Cli::try_parse_from(["omakai", "voice", "--max-secs", "5", "--json"]).unwrap();
        assert!(matches!(custom.command, Some(Cmd::Voice { max_secs: 5, json: true })));
    }

    #[test]
    fn audio_flag_and_speak_subcommand_parse() {
        let cli = Cli::try_parse_from(["omakai", "--audio", "/tmp/a.wav", "answer", "this"]).unwrap();
        assert_eq!(cli.audio, ["/tmp/a.wav"]);
        assert_eq!(cli.prompt, ["answer", "this"]);

        let sp = Cli::try_parse_from(["omakai", "speak", "--out", "/tmp/out.wav", "hello", "world"]).unwrap();
        match sp.command {
            Some(Cmd::Speak { out, text }) => {
                assert_eq!(out.as_deref(), Some("/tmp/out.wav"));
                assert_eq!(text, ["hello", "world"]);
            }
            _ => panic!("expected Speak"),
        }
    }

    #[test]
    fn audit_subcommand_parses_defaults_and_filters() {
        let def = Cli::try_parse_from(["omakai", "audit"]).unwrap();
        assert!(matches!(def.command, Some(Cmd::Audit { session: None, limit: 50, json: false })));
        let filtered = Cli::try_parse_from(["omakai", "audit", "s123", "--limit", "15", "--json"]).unwrap();
        assert!(matches!(filtered.command, Some(Cmd::Audit { session: Some(ref s), limit: 15, json: true }) if s == "s123"));
    }
}
