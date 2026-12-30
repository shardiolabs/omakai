//! Omakai's hands on an Omarchy desktop: the `omarchy`, `hyprctl` and `shell` tools, the
//! Omarchy/Hyprland risk policy, profile auto-detection, and the desktop context.
//!
//! Nothing here assumes a graphical environment in the process: the daemon is a systemd
//! user service, so the Hyprland instance and the Wayland display are looked up in
//! `$XDG_RUNTIME_DIR`.

pub mod catalog;
mod desktop;
pub mod policy;
mod tools;

pub use catalog::{Catalog, CommandEntry};
pub use omakai_shell::{Env, cap_output, landlock, run, words};
pub use tools::OMARCHY_SHELL_DESCRIPTION;

use omakai_core::{Config, SystemProfile, SystemProfileSetting, Tool};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Where Omarchy keeps its commands when they are not on `PATH` (a systemd user service
/// starts with a short `PATH`).
const OMARCHY_BIN_FALLBACKS: &[&str] = &["/usr/share/omarchy/bin", "~/.local/share/omarchy/bin"];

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
    pub fn env(&self) -> Env {
        Env::new(self.bin_dirs.clone(), self.runtime_dir.clone(), self.launch_grace)
            .with_fallback_dirs(OMARCHY_BIN_FALLBACKS.iter().copied())
            .with_command_hook(|env, program, cmd| {
                if let Some(sig) = hyprland_signature(env) {
                    cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
                }
                if std::env::var_os("OMARCHY_PATH").is_none()
                    && let Some(root) = omarchy_root(program)
                {
                    cmd.env("OMARCHY_PATH", root);
                }
            })
    }

    fn omakai_runtime_dir(&self) -> PathBuf {
        match &self.runtime_dir {
            Some(dir) => dir.join("omakai"),
            None => omakai_proto::paths::runtime_dir(),
        }
    }
}

/// Default [`Env`] configured with Omarchy's fallback binary paths and Hyprland/Omarchy
/// environment hooks.
pub fn omarchy_env() -> Env {
    Options::default().env()
}

/// The running Hyprland instance. Taken from the environment when present; otherwise
/// from the directory name inside `$XDG_RUNTIME_DIR/hypr` (the newest one that has a
/// control socket, because crashed instances leave their directory behind).
pub fn hyprland_signature(env: &Env) -> Option<String> {
    if env.runtime_dir.is_none()
        && let Some(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().filter(|s| !s.is_empty())
    {
        return Some(sig);
    }
    let hypr = env.xdg_runtime_dir()?.join("hypr");
    let mut best: Option<(bool, std::time::SystemTime, String)> = None;
    for entry in std::fs::read_dir(hypr).ok()?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let has_socket = path.join(".socket.sock").exists();
        let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        let candidate = (has_socket, modified, name);
        if best.as_ref().is_none_or(|b| (candidate.0, candidate.1) > (b.0, b.1)) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, name)| name)
}

/// Omarchy's scripts read `$OMARCHY_PATH`. The packaged install is `/usr/share/omarchy`;
/// a checkout is the parent of the `bin` directory the program was found in, when that
/// parent holds Omarchy's `default` directory.
fn omarchy_root(program: &Path) -> Option<OsString> {
    let bin = program.parent()?;
    if bin.file_name().is_some_and(|n| n == "bin")
        && let Some(root) = bin.parent().filter(|r| r.join("bin").join("omarchy").exists() && r.join("default").is_dir())
    {
        return Some(root.as_os_str().to_owned());
    }
    let packaged = Path::new("/usr/share/omarchy");
    packaged.is_dir().then(|| packaged.as_os_str().to_owned())
}

/// Resolve `[system] profile` once at daemon startup.
///
/// `"auto"` resolves to [`SystemProfile::Omarchy`] when the `omarchy` binary is found in
/// [`omarchy_env`] or `~/.config/omarchy` exists, and [`SystemProfile::Generic`] otherwise.
pub fn resolve_profile(setting: SystemProfileSetting) -> SystemProfile {
    resolve_profile_with(setting, &Options::default(), Some(&omakai_proto::paths::home_dir()))
}

/// [`resolve_profile`] on a machine described by `options` and `home`.
pub fn resolve_profile_with(
    setting: SystemProfileSetting,
    options: &Options,
    home: Option<&Path>,
) -> SystemProfile {
    match setting {
        SystemProfileSetting::Generic => SystemProfile::Generic,
        SystemProfileSetting::Omarchy => SystemProfile::Omarchy,
        SystemProfileSetting::Auto => {
            let env = options.env();
            let has_binary = env.find("omarchy").is_some();
            let has_config = home.is_some_and(|h| h.join(".config/omarchy").exists());
            if has_binary || has_config {
                SystemProfile::Omarchy
            } else {
                SystemProfile::Generic
            }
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
    let finished = run::run_stdout(cmd, Duration::from_secs(20), 8 << 20, &CancellationToken::new()).await;
    if !finished.success() {
        let (text, _) = finished.into_text();
        anyhow::bail!("`omarchy commands --json` failed: {}", cap_output(&text, 400));
    }
    let json = finished.output.find('{').map(|at| &finished.output[at..]).unwrap_or(&finished.output);
    Catalog::from_json(json)
}

/// The three core tools for the `omarchy` profile, in prompt order: `omarchy`, `hyprctl`, `shell`.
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
        Arc::new(tools::omarchy_shell_tool(env, cap, config)),
    ];
    (tools, hints)
}

/// Take away a root window left open by a daemon that was killed during a full update.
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
    desktop::desktop_context_in(&omarchy_env()).await
}

/// [`desktop_context`] on a machine described by `options`.
pub async fn desktop_context_with(options: &Options) -> String {
    desktop::desktop_context_in(&options.env()).await
}

/// Whether a desktop notification sender (`omarchy-notification-send` or `notify-send`) is
/// available for approval toasts.
pub fn has_approval_notifier() -> bool {
    desktop::has_approval_notifier_in(&omarchy_env())
}

/// [`has_approval_notifier`] on a machine described by `options`.
pub fn has_approval_notifier_with(options: &Options) -> bool {
    desktop::has_approval_notifier_in(&options.env())
}

/// Raise a desktop notification with Allow / Allow for session / Deny buttons and wait
/// for the click. `None` when notifications are unavailable or nobody answers.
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
    desktop::open_work_window_in(&omarchy_env(), task, command).await
}

/// [`open_work_window`] on a machine described by `options`.
pub async fn open_work_window_with(task: &str, command: &str, options: &Options) -> anyhow::Result<()> {
    desktop::open_work_window_in(&options.env(), task, command).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyprland_signature_comes_from_the_runtime_directory() {
        let dir = tempfile::tempdir().unwrap();
        let env = Options {
            bin_dirs: Some(vec![]),
            runtime_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        }
        .env();
        assert_eq!(hyprland_signature(&env), None);
        let hypr = dir.path().join("hypr");
        std::fs::create_dir_all(hypr.join("stale_111")).unwrap();
        std::fs::create_dir_all(hypr.join("live_222")).unwrap();
        std::fs::write(hypr.join("live_222").join(".socket.sock"), "").unwrap();
        std::fs::write(hypr.join("a-file"), "").unwrap();
        assert_eq!(hyprland_signature(&env).as_deref(), Some("live_222"));
    }

    #[test]
    fn resolve_profile_handles_explicit_and_auto_detection() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let opts = Options {
            bin_dirs: Some(vec![bin.clone()]),
            runtime_dir: Some(dir.path().join("run")),
            ..Default::default()
        };

        // Explicit settings always win regardless of host files.
        assert_eq!(resolve_profile_with(SystemProfileSetting::Generic, &opts, Some(&home)), SystemProfile::Generic);
        assert_eq!(resolve_profile_with(SystemProfileSetting::Omarchy, &opts, Some(&home)), SystemProfile::Omarchy);

        // Auto without `omarchy` binary or `~/.config/omarchy` resolves to Generic.
        assert_eq!(resolve_profile_with(SystemProfileSetting::Auto, &opts, Some(&home)), SystemProfile::Generic);

        // Auto with `~/.config/omarchy` resolves to Omarchy.
        std::fs::create_dir_all(home.join(".config/omarchy")).unwrap();
        assert_eq!(resolve_profile_with(SystemProfileSetting::Auto, &opts, Some(&home)), SystemProfile::Omarchy);
        std::fs::remove_dir_all(home.join(".config/omarchy")).unwrap();

        // Auto with `omarchy` binary in Env resolves to Omarchy.
        omakai_testkit::write_executable(&bin.join("omarchy"), "#!/bin/sh\nexit 0\n");
        assert_eq!(resolve_profile_with(SystemProfileSetting::Auto, &opts, Some(&home)), SystemProfile::Omarchy);

        // Explicit Generic still overrides detected Omarchy binary.
        assert_eq!(resolve_profile_with(SystemProfileSetting::Generic, &opts, Some(&home)), SystemProfile::Generic);
    }
}
