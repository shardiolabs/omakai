//! Launch Space artifacts in a chromeless desktop window (no browser tabs or URL bar).
//!
//! Resolution order for web/viewer URLs:
//! 1. `omarchy-launch-webapp` (native Hyprland tiled chromeless web-app window on Omarchy)
//! 2. Chromium-family `--app=<url>` (`chromium`, `google-chrome`, `brave`, etc.)
//! 3. Firefox with a dedicated chromeless profile (`userChrome.css` hides `#navigator-toolbox`)
//! 4. Platform default opener (`open` on macOS, `xdg-open` on Linux)

use anyhow::{Context, Result, anyhow};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CHROMIUM_BINS: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "brave",
    "brave-browser",
];

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    find_in_path_env(name, std::env::var_os("PATH").as_deref())
}

fn find_in_path_env(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn has_daemon_token_path(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed.strip_prefix("http://").or_else(|| trimmed.strip_prefix("https://"));
    let Some(rest) = rest else { return false };
    let Some((_, path)) = rest.split_once('/') else { return false };
    path.starts_with("t/")
}

/// Open `url` inside a chromeless desktop app window (no address bar, tabs, or browser nav).
/// Refuses URLs carrying a long-lived `/t/<token>/...` path so daemon tokens never appear in
/// browser command-line arguments (`/proc/<pid>/cmdline`).
pub fn open_webapp(url: &str) -> Result<&'static str> {
    open_webapp_with_path(url, std::env::var_os("PATH").as_deref())
}

/// Same as [`open_webapp`], searching `path_env` instead of the process `PATH`.
pub fn open_webapp_with_path(url: &str, path_env: Option<&OsStr>) -> Result<&'static str> {
    if has_daemon_token_path(url) {
        return Err(anyhow!(
            "refusing to pass a tokened artifact URL on the browser command line; issue a single-use /open/<ticket> URL instead"
        ));
    }
    if let Some(bin) = find_in_path_env("omarchy-launch-webapp", path_env) {
        spawn_detached(&bin, &[url])?;
        return Ok("omarchy-launch-webapp");
    }
    for name in CHROMIUM_BINS {
        if let Some(bin) = find_in_path_env(name, path_env) {
            let app_arg = format!("--app={url}");
            spawn_detached(&bin, &[&app_arg])?;
            return Ok(name);
        }
    }
    if !cfg!(target_os = "macos")
        && let Some(bin) = find_in_path_env("firefox", path_env)
        && let Ok(profile) = ensure_chromeless_firefox_profile()
    {
        let prof_str = profile.display().to_string();
        spawn_detached(&bin, &["--new-instance", "--profile", &prof_str, "--new-window", url])?;
        return Ok("firefox (chromeless)");
    }
    open_default_with_path(url, path_env)
}

/// Open a local file or fallback URL with the system default handler.
pub fn open_default(target: &str) -> Result<&'static str> {
    open_default_with_path(target, std::env::var_os("PATH").as_deref())
}

fn open_default_with_path(target: &str, path_env: Option<&OsStr>) -> Result<&'static str> {
    if has_daemon_token_path(target) {
        return Err(anyhow!(
            "refusing to pass a tokened artifact URL on the browser command line; issue a single-use /open/<ticket> URL instead"
        ));
    }
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let bin = find_in_path_env(opener, path_env).ok_or_else(|| anyhow!("`{opener}` was not found on PATH"))?;
    spawn_detached(&bin, &[target])?;
    Ok(opener)
}

/// Open a local artifact file in an external editor (`omarchy-launch-editor`, graphical `$VISUAL`,
/// or platform default opener).
pub fn open_editor(path: &str) -> Result<&'static str> {
    if let Some(bin) = find_in_path("omarchy-launch-editor") {
        spawn_detached(&bin, &[path])?;
        return Ok("omarchy-launch-editor");
    }
    for env_key in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            // Only spawn GUI/standalone editors directly; terminal editors need a TTY launcher.
            if matches!(trimmed, "code" | "cursor" | "zed" | "subl" | "kate" | "gedit" | "gnome-text-editor")
                && let Some(bin) = find_in_path(trimmed)
            {
                spawn_detached(&bin, &[path])?;
                return Ok("editor");
            }
        }
    }
    open_default(path)
}

/// Best-effort close of an open Omakai Preview Panel window on Hyprland.
///
/// Works alongside script-driven `window.close()` so collapsing via `Ctrl+O` or the `×` button
/// succeeds even when a browser restricts `window.close()` for top-level windows.
pub fn close_preview_window() -> bool {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none_or(|v| v.is_empty()) {
        return false;
    }
    let Some(bin) = find_in_path("hyprctl") else {
        return false;
    };
    Command::new(bin)
        .args(["dispatch", "closewindow", "title:^Omakai · "])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn spawn_detached(bin: &Path, args: &[&str]) -> Result<()> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not launch {}", bin.display()))?;
    Ok(())
}

/// Prepare a tiny Firefox profile with `userChrome.css` collapsing all browser navigation chrome
/// (tabs, address bar, bookmarks bar) so Space artifacts open as a clean native pane.
pub fn ensure_chromeless_firefox_profile() -> Result<PathBuf> {
    // Snap-packaged Firefox on Ubuntu can only access profiles under `~/snap/firefox/common/`.
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.join("snap/firefox/common").is_dir())
        .map(|h| h.join("snap/firefox/common/omakai-artifact-viewer"))
        .unwrap_or_else(|| omakai_proto::paths::state_dir().join("artifact-viewer-profile"));
    let chrome_dir = base.join("chrome");
    std::fs::create_dir_all(&chrome_dir)
        .with_context(|| format!("cannot create viewer profile {}", chrome_dir.display()))?;
    let user_js = base.join("user.js");
    const CLOSE_PREF: &str = "user_pref(\"dom.allow_scripts_to_close_windows\", true);\n";
    if !user_js.exists() {
        std::fs::write(
            &user_js,
            concat!(
                "user_pref(\"toolkit.legacyUserProfileCustomizations.stylesheets\", true);\n",
                "user_pref(\"browser.shell.checkDefaultBrowser\", false);\n",
                "user_pref(\"browser.startup.homepage_override.mstone\", \"ignore\");\n",
                "user_pref(\"browser.aboutwelcome.enabled\", false);\n",
                "user_pref(\"datareporting.policy.dataSubmissionEnabled\", false);\n",
                "user_pref(\"toolkit.telemetry.reportingpolicy.firstRun\", false);\n",
                "user_pref(\"browser.tabs.warnOnClose\", false);\n",
                "user_pref(\"dom.allow_scripts_to_close_windows\", true);\n",
                "user_pref(\"ui.systemUsesDarkTheme\", 1);\n",
            ),
        )?;
    } else if let Ok(existing) = std::fs::read_to_string(&user_js)
        && !existing.contains("dom.allow_scripts_to_close_windows")
    {
        let mut updated = existing;
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(CLOSE_PREF);
        let _ = std::fs::write(&user_js, updated);
    }
    let css = chrome_dir.join("userChrome.css");
    if !css.exists() {
        std::fs::write(
            &css,
            concat!(
                "#navigator-toolbox, #TabsToolbar, #nav-bar, #PersonalToolbar {\n",
                "  visibility: collapse !important;\n",
                "  max-height: 0 !important;\n",
                "  min-height: 0 !important;\n",
                "  overflow: hidden !important;\n",
                "}\n",
            ),
        )?;
    }
    Ok(base)
}
