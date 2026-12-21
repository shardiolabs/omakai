//! Where Omakai keeps its files. One place, so the daemon, CLI and installer agree.
//! Follows XDG; every directory can be overridden with its `OMAKAI_*` variable (tests use this).

use std::env;
use std::path::{Path, PathBuf};

/// The user's home directory. The one place that reads `HOME`, so a `~` in a setting and
/// the default directories below always agree.
pub fn home_dir() -> PathBuf {
    PathBuf::from(env::var_os("HOME").filter(|p| !p.is_empty()).unwrap_or_else(|| "/".into()))
}

/// Expand a leading `~/` against `home`. Anything else (`~other/...`, `/a/~/b`, bare `~`)
/// is returned unchanged.
pub fn expand_tilde_in(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if !rest.as_os_str().is_empty() => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Expand a leading `~/` against [`home_dir`].
pub fn expand_tilde(path: &Path) -> PathBuf {
    expand_tilde_in(path, &home_dir())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_tilde_only_expands_leading_home_prefix() {
        let home = Path::new("/srv/me");
        assert_eq!(expand_tilde_in(Path::new("~/.local/bin/keystone"), home), Path::new("/srv/me/.local/bin/keystone"));
        assert_eq!(expand_tilde_in(Path::new("~"), home), Path::new("~"));
        assert_eq!(expand_tilde_in(Path::new("~/"), home), Path::new("~/"));
        assert_eq!(expand_tilde_in(Path::new("~other/file"), home), Path::new("~other/file"));
        assert_eq!(expand_tilde_in(Path::new("/abs/~/file"), home), Path::new("/abs/~/file"));
        assert_eq!(expand_tilde_in(Path::new("relative/file"), home), Path::new("relative/file"));
    }
}
