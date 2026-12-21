//! Omakai's hands on an Omarchy desktop: the `omarchy`, `hyprctl` and `shell` tools, the
//! risk policy that decides what runs without asking, and the desktop context.
//!
//! Nothing here assumes a graphical environment in the process: the daemon is a systemd
//! user service, so the Hyprland instance and the Wayland display are looked up in
//! `$XDG_RUNTIME_DIR`.

pub mod catalog;
mod desktop;
pub mod landlock;
pub mod policy;
pub mod run;
mod tools;
pub mod words;

pub use catalog::{Catalog, CommandEntry};
pub use run::{Env, cap_output};

use omakai_core::{Config, Tool};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Replace parts of the machine. `Options::default()` is the real machine; tests inject a
/// catalog, a directory of stub programs and a fake runtime directory.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Use this catalog instead of running `omarchy commands --json`.
    pub catalog: Option<Catalog>,
    /// Look programs up only in these directories (see [`Env::bin_dirs`]).
    pub bin_dirs: Option<Vec<PathBuf>>,
    /// Use this instead of `$XDG_RUNTIME_DIR` (see [`Env::runtime_dir`]). Approval answer
    /// files go in `<runtime_dir>/omakai`.
    pub runtime_dir: Option<PathBuf>,
    /// How long a launched program is watched for an immediate failure (see [`Env::launch_grace`]).
    pub launch_grace: Option<Duration>,
}

impl Options {
    fn env(&self) -> Env {
        Env { bin_dirs: self.bin_dirs.clone(), runtime_dir: self.runtime_dir.clone(), launch_grace: self.launch_grace }
    }

    fn omakai_runtime_dir(&self) -> PathBuf {
        match &self.runtime_dir {
            Some(dir) => dir.join("omakai"),
            None => omakai_proto::paths::runtime_dir(),
        }
    }
}

/// Read the command catalog from the installed Omarchy.
pub async fn load_catalog(env: &Env) -> anyhow::Result<Catalog> {
    let Some(omarchy) = env.find("omarchy") else {
        anyhow::bail!("Omarchy is not installed (no `omarchy` command found)");
    };
    let mut cmd = env.command(&omarchy);
    cmd.args(["commands", "--json"]);
    // The catalog is about 300 kB of JSON; leave generous room.
    // Only stdout is parsed. In a shared capture a warning on stderr can land after the JSON
    // or inside it, because the two pipes are read independently.
    let finished = run::run_stdout(cmd, Duration::from_secs(20), 8 << 20, &CancellationToken::new()).await;
    if !finished.success() {
        let (text, _) = finished.into_text();
        anyhow::bail!("`omarchy commands --json` failed: {}", cap_output(&text, 400));
    }
    // Skip anything printed before the document, which starts at the first brace.
    let json = finished.output.find('{').map(|at| &finished.output[at..]).unwrap_or(&finished.output);
    Catalog::from_json(json)
}

/// The three core tools, in prompt order: `omarchy`, `hyprctl`, `shell`.
///
/// Never fails: without Omarchy the `omarchy` tool still exists and every call explains
/// that it is unavailable.
pub async fn core_tools(config: &Config) -> Vec<Arc<dyn Tool>> {
    core_tools_with(config, Options::default()).await
}

/// Given a request in plain words, the Omarchy commands that may fit it, one per line
/// (empty when none fits well).
pub type Hints = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// [`core_tools`] on a machine described by `options`.
pub async fn core_tools_with(config: &Config, options: Options) -> Vec<Arc<dyn Tool>> {
    core_tools_and_hints_with(config, options).await.0
}

/// The core tools and, from the same command catalog, the command suggester.
pub async fn core_tools_and_hints(config: &Config) -> (Vec<Arc<dyn Tool>>, Hints) {
    core_tools_and_hints_with(config, Options::default()).await
}

/// [`core_tools_and_hints`] on a machine described by `options`.
pub async fn core_tools_and_hints_with(config: &Config, options: Options) -> (Vec<Arc<dyn Tool>>, Hints) {
    let env = Arc::new(options.env());
    let cap = config.agent.tool_output_bytes;
    let catalog = match options.catalog {
        Some(catalog) => Ok(Arc::new(catalog)),
        None => match load_catalog(&env).await {
            Ok(catalog) => {
                tracing::info!(commands = catalog.len(), "loaded the Omarchy command catalog");
                Ok(Arc::new(catalog))
            }
            Err(e) => {
                tracing::warn!("omarchy tool disabled: {e:#}");
                Err(format!("{e:#}"))
            }
        },
    };
    let for_hints = catalog.clone().ok();
    let hints: Hints = Arc::new(move |request: &str| match &for_hints {
        Some(catalog) => catalog.suggest(request, 4).into_iter().map(Catalog::hint_line).collect::<Vec<_>>().join("\n"),
        None => String::new(),
    });
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(tools::OmarchyTool::new(catalog, env.clone(), cap, config.sudo.clone())),
        Arc::new(tools::HyprctlTool::new(env.clone(), cap)),
        Arc::new(tools::ShellTool::new(env, cap, config.sandbox.clone(), config.sudo.clone())),
    ];
    (tools, hints)
}

/// Take away a root window left open by a daemon that was killed during a full update.
/// Does nothing unless `[sudo] enabled` and `full_update` are on. Best effort: the window
/// also expires by itself. The daemon runs this in a task at start, never waiting for it.
pub async fn close_stale_update_window(config: &Config) {
    close_stale_update_window_with(config, &Options::default()).await
}

/// [`close_stale_update_window`] on a machine described by `options`.
pub async fn close_stale_update_window_with(config: &Config, options: &Options) {
    if config.sudo.enabled && config.sudo.full_update {
        tools::close_stale_update_window(&options.env()).await;
    }
}

/// Late, uncached context for the user message: date and time, active window and
/// workspace, current theme. Every part is optional; without a desktop it is the date.
pub async fn desktop_context() -> String {
    desktop::desktop_context_in(&Env::default()).await
}

/// [`desktop_context`] on a machine described by `options`.
pub async fn desktop_context_with(options: &Options) -> String {
    desktop::desktop_context_in(&options.env()).await
}

/// Raise a desktop notification with Allow / Allow for session / Deny buttons and wait
/// for the click. `None` when notifications are unavailable or nobody answers. Dropping
/// the future (another client answered) removes the notification.
pub async fn notify_approval(approval: &omakai_proto::Approval) -> Option<omakai_proto::Decision> {
    desktop::notify_approval_default(approval).await
}

/// [`notify_approval`] on a machine described by `options`, giving up after `wait`.
pub async fn notify_approval_with(
    approval: &omakai_proto::Approval,
    options: &Options,
    wait: Duration,
) -> Option<omakai_proto::Decision> {
    desktop::notify_approval_in(&options.env(), &options.omakai_runtime_dir(), approval, wait).await
}

/// Open a terminal the user can watch, with app id `org.omakai.<task>`, running
/// `command` through `bash -lc`.
pub async fn open_work_window(task: &str, command: &str) -> anyhow::Result<()> {
    desktop::open_work_window_in(&Env::default(), task, command).await
}

/// [`open_work_window`] on a machine described by `options`.
pub async fn open_work_window_with(task: &str, command: &str, options: &Options) -> anyhow::Result<()> {
    desktop::open_work_window_in(&options.env(), task, command).await
}
