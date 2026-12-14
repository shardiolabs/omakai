//! Where Omakai keeps its files. One place, so the daemon, CLI and installer agree.
//! Follows XDG; every directory can be overridden with its `OMAKAI_*` variable (tests use this).

use std::env;
use std::path::PathBuf;

/// The user's home directory. The one place that reads `HOME`, so a `~` in a setting and
/// the default directories below always agree.
pub fn home_dir() -> PathBuf {
    PathBuf::from(env::var_os("HOME").filter(|p| !p.is_empty()).unwrap_or_else(|| "/".into()))
}

fn dir(override_var: &str, xdg_var: &str, home_default: &str) -> PathBuf {
    if let Some(p) = env::var_os(override_var).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    match env::var_os(xdg_var).filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p).join("omakai"),
        None => home_dir().join(home_default).join("omakai"),
    }
}

/// `~/.config/omakai`: config.toml, mcp.toml, model.toml, skills/, agents/, recipes/.
pub fn config_dir() -> PathBuf {
    dir("OMAKAI_CONFIG_DIR", "XDG_CONFIG_HOME", ".config")
}

/// `~/.local/share/omakai`: shipped and downloaded recipes, community repos.
pub fn data_dir() -> PathBuf {
    dir("OMAKAI_DATA_DIR", "XDG_DATA_HOME", ".local/share")
}

/// `~/.cache/omakai`: copies Omakai can fetch again, such as a recipe repository being
/// looked at. Nothing here is a recipe in use; deleting the directory loses nothing.
pub fn cache_dir() -> PathBuf {
    dir("OMAKAI_CACHE_DIR", "XDG_CACHE_HOME", ".cache")
}

/// `~/.local/state/omakai`: the SQLite database and logs.
pub fn state_dir() -> PathBuf {
    dir("OMAKAI_STATE_DIR", "XDG_STATE_HOME", ".local/state")
}

/// `$XDG_RUNTIME_DIR/omakai`, falling back to the state directory.
pub fn runtime_dir() -> PathBuf {
    if let Some(p) = env::var_os("OMAKAI_RUNTIME_DIR").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    match env::var_os("XDG_RUNTIME_DIR").filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p).join("omakai"),
        None => state_dir().join("run"),
    }
}

pub fn socket() -> PathBuf {
    runtime_dir().join("omakaid.sock")
}

/// Read-only files installed with Omakai: bundled skills and recipes. The installer puts
/// them under the data directory and tells the daemon so in its unit; a command typed in
/// a terminal has no such setting and must find the same place by itself, or it does not
/// see the recipes the daemon lists. A package installs them system-wide instead.
pub fn system_share_dir() -> PathBuf {
    if let Some(named) = env::var_os("OMAKAI_SHARE_DIR").filter(|p| !p.is_empty()) {
        return PathBuf::from(named);
    }
    let beside_data = data_dir().join("share");
    if beside_data.is_dir() { beside_data } else { PathBuf::from("/usr/share/omakai") }
}
