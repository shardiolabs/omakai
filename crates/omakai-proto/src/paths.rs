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

/// Read-only files installed by the package: bundled skills and recipes.
pub fn system_share_dir() -> PathBuf {
    env::var_os("OMAKAI_SHARE_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/share/omakai"))
}
