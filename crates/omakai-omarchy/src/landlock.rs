//! Pure-syscall Linux Landlock ABI 3+ filesystem write guard.
//!
//! Restricts filesystem writes, truncations, creations, removals and cross-directory renames
//! for non-root tool child processes without requiring root privileges, namespaces, or
//! external crates. Rulesets are built and validated in the parent process before `fork()`,
//! and enacted via a single async-signal-safe `landlock_restrict_self` syscall in the child
//! right after `PR_SET_NO_NEW_PRIVS`.

use std::path::{Path, PathBuf};

/// Minimum Landlock ABI version required for write guarding (ABI 3 adds
/// `LANDLOCK_ACCESS_FS_TRUNCATE`).
pub const MIN_ABI: i32 = 3;

/// Filesystem write restriction enforced via Linux Landlock ABI 3+.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteScope {
    /// Allow filesystem writes only to `/dev/null` and `/dev/shm`.
    ReadOnly,
    /// Allow filesystem writes only to `/dev/null`, `/dev/shm`, `/tmp`, `/var/tmp`,
    /// non-home `cwd` (excluding `/` and sensitive paths), and explicit `rw_paths`.
    Scoped { rw_paths: Vec<PathBuf> },
}

/// Probe the running kernel's supported Landlock ABI version.
///
/// Returns `Some(abi)` (`abi >= 1`) on Linux when Landlock is enabled in the kernel, or
/// `None` when Landlock is unavailable or on non-Linux platforms.
pub fn landlock_abi() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` is a
        // read-only kernel probe that returns the highest supported ABI version or -1.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                linux::LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if rc >= 1 { Some(rc as i32) } else { None }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Returns whether `dir` may automatically be granted write access as a `Scoped` `cwd`.
///
/// Reuses `run::should_bind_cwd_rw` (rejecting `/`, `$HOME`, and any parent of sensitive
/// directories) and additionally rejects `cwd` paths that sit inside sensitive directories
/// (since Landlock cannot subtract a subdirectory from an allowed parent).
pub(crate) fn can_allow_cwd_rw(dir: &Path) -> bool {
    let mut masks = crate::run::sensitive_sandbox_masks();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let hypr = home.join(".config/hypr");
        if hypr.is_dir() && !masks.contains(&hypr) {
            masks.push(hypr.clone());
            if let Ok(canon) = std::fs::canonicalize(&hypr)
                && canon != hypr
                && !masks.contains(&canon)
            {
                masks.push(canon);
            }
        }
    }
    if !crate::run::should_bind_cwd_rw(dir, &masks) {
        return false;
    }
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    !masks.iter().any(|mask| {
        let canon_mask = std::fs::canonicalize(mask).unwrap_or_else(|_| mask.clone());
        dir.starts_with(mask) || canon_dir.starts_with(&canon_mask)
    })
}

/// Validate `rw_paths` and resolve the exact list of paths allowed for writing under `scope`.
pub(crate) fn resolve_allowed_paths(scope: &WriteScope, cwd: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let dev_null = PathBuf::from("/dev/null");
    if !dev_null.exists() {
        return Err("Landlock write guard requires `/dev/null`, which does not exist on this system.".to_string());
    }
    paths.push(dev_null);

    let dev_shm = PathBuf::from("/dev/shm");
    if dev_shm.exists() {
        paths.push(dev_shm);
    }

    if let WriteScope::Scoped { rw_paths } = scope {
        for path in rw_paths {
            if !path.is_absolute() {
                return Err(format!(
                    "Sandbox `rw_paths` entry `{}` must be an absolute path.",
                    path.display()
                ));
            }
            if !path.exists() {
                return Err(format!(
                    "Sandbox `rw_paths` entry `{}` does not exist.",
                    path.display()
                ));
            }
            let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if path == Path::new("/") || canon == Path::new("/") {
                return Err(
                    "Sandbox `rw_paths` cannot include `/` (it would make the whole filesystem writable)."
                        .to_string(),
                );
            }
        }

        for sys_tmp in ["/tmp", "/var/tmp"] {
            let p = PathBuf::from(sys_tmp);
            if p.exists() && !paths.contains(&p) {
                paths.push(p);
            }
        }

        if let Some(dir) = cwd.filter(|d| d.is_dir()) {
            let abs = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                std::env::current_dir().map(|base| base.join(dir)).unwrap_or_else(|_| dir.to_path_buf())
            };
            if abs.is_absolute() && can_allow_cwd_rw(&abs) && !paths.contains(&abs) {
                paths.push(abs);
            }
        }

        for path in rw_paths {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }

    Ok(paths)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MIN_ABI, WriteScope, landlock_abi, resolve_allowed_paths};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub(super) const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
    const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    /// File-level write rights valid on both files/devices (e.g. `/dev/null`) and directories.
    const FILE_WRITE_ACCESS: u64 = LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE;

    /// Full ABI 3 filesystem write rights valid on directory inodes.
    const DIR_WRITE_ACCESS: u64 = FILE_WRITE_ACCESS
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM
        | LANDLOCK_ACCESS_FS_REFER;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// A validated Landlock ruleset file descriptor ready to be enacted in a forked child.
    ///
    /// Built in the parent process (which stays unrestricted) and closed automatically on
    /// `execve` via `FD_CLOEXEC` and in the parent on `Drop`.
    pub(crate) struct PreparedRuleset {
        fd: OwnedFd,
    }

    impl PreparedRuleset {
        pub(crate) fn build(scope: &WriteScope, cwd: Option<&Path>) -> Result<Self, String> {
            match landlock_abi() {
                Some(abi) if abi >= MIN_ABI => {}
                Some(abi) => {
                    return Err(format!(
                        "Landlock write guard is enabled (`[sandbox] write_guard = true`), but this kernel \
                         only supports Landlock ABI {abi} (ABI {MIN_ABI}+ is required for truncate protection). \
                         Upgrade the kernel (Linux 6.2+) or set `[sandbox] write_guard = false` in `~/.config/omakai/config.toml`."
                    ));
                }
                None => {
                    return Err(format!(
                        "Landlock write guard is enabled (`[sandbox] write_guard = true`), but this kernel \
                         does not support Landlock (requires Linux 6.2+ with Landlock ABI {MIN_ABI}+ enabled). \
                         Enable Landlock in the kernel or set `[sandbox] write_guard = false` in `~/.config/omakai/config.toml`."
                    ));
                }
            }

            let allowed = resolve_allowed_paths(scope, cwd)?;

            let attr = LandlockRulesetAttr { handled_access_fs: DIR_WRITE_ACCESS };
            // SAFETY: `attr` is a valid `repr(C)` `landlock_ruleset_attr` whose size is passed accurately.
            let raw_fd = unsafe {
                libc::syscall(
                    libc::SYS_landlock_create_ruleset,
                    &attr as *const LandlockRulesetAttr,
                    std::mem::size_of::<LandlockRulesetAttr>(),
                    0u32,
                )
            };
            if raw_fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "Landlock write guard could not create a kernel ruleset: {err}. \
                     Set `[sandbox] write_guard = false` in `~/.config/omakai/config.toml` to disable it."
                ));
            }
            // SAFETY: `raw_fd >= 0` is a newly created file descriptor owned by this process.
            let ruleset = unsafe { OwnedFd::from_raw_fd(raw_fd as RawFd) };
            // Ensure FD_CLOEXEC so the ruleset fd never leaks across execve.
            // SAFETY: setting FD_CLOEXEC on a valid owned fd has no safety preconditions.
            unsafe {
                libc::fcntl(ruleset.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }

            for path in &allowed {
                add_path_rule(ruleset.as_raw_fd(), path)?;
            }

            Ok(Self { fd: ruleset })
        }

        pub(crate) fn raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    fn add_path_rule(ruleset_fd: RawFd, path: &Path) -> Result<(), String> {
        let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            format!("Landlock write guard path `{}` contains a NUL byte.", path.display())
        })?;
        // SAFETY: `cpath` is a valid NUL-terminated path; `O_PATH | O_CLOEXEC` opens an inode
        // reference without requiring read/write permissions on the path itself.
        let raw_path_fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if raw_path_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "Landlock write guard could not open `{}`: {err}",
                path.display()
            ));
        }
        // SAFETY: `raw_path_fd >= 0` is a freshly opened fd owned here and closed on drop.
        let path_fd = unsafe { OwnedFd::from_raw_fd(raw_path_fd) };

        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` works on `O_PATH` descriptors on Linux 3.6+ and writes into `stat`.
        if unsafe { libc::fstat(path_fd.as_raw_fd(), &mut stat) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "Landlock write guard could not inspect `{}`: {err}",
                path.display()
            ));
        }
        let is_dir = (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let rule = LandlockPathBeneathAttr {
            allowed_access: if is_dir { DIR_WRITE_ACCESS } else { FILE_WRITE_ACCESS },
            parent_fd: path_fd.as_raw_fd(),
        };
        // SAFETY: `ruleset_fd` and `rule.parent_fd` are valid open descriptors and `rule` is
        // a valid packed `landlock_path_beneath_attr`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule as *const LandlockPathBeneathAttr,
                0u32,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "Landlock write guard could not add rule for `{}`: {err}",
                path.display()
            ));
        }
        Ok(())
    }

    /// Enact `ruleset_fd` on the calling thread.
    ///
    /// # Safety
    /// Async-signal-safe; safe to call between `fork()` and `execve()`. The caller must have
    /// already called `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` and `ruleset_fd` must be a
    /// valid Landlock ruleset descriptor.
    pub(crate) unsafe fn restrict_self_raw(ruleset_fd: RawFd) -> Result<(), i32> {
        let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EPERM))
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod non_linux {
    use super::{MIN_ABI, WriteScope};
    use std::path::Path;

    pub(crate) struct PreparedRuleset;

    impl PreparedRuleset {
        pub(crate) fn build(_scope: &WriteScope, _cwd: Option<&Path>) -> Result<Self, String> {
            Err(format!(
                "Landlock write guard is enabled (`[sandbox] write_guard = true`), but Landlock is only \
                 supported on Linux (ABI {MIN_ABI}+). Set `[sandbox] write_guard = false` in `~/.config/omakai/config.toml`."
            ))
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::{PreparedRuleset, restrict_self_raw};
#[cfg(not(target_os = "linux"))]
pub(crate) use non_linux::PreparedRuleset;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_allow_cwd_rw_rejects_root_home_and_sensitive_dirs() {
        assert!(!can_allow_cwd_rw(Path::new("/")));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert!(!can_allow_cwd_rw(&home), "HOME must never be auto-allowed writable");
            for rel in [".ssh", ".config/omakai", ".local/state/omakai", ".config/hypr"] {
                let p = home.join(rel);
                if p.is_dir() {
                    assert!(!can_allow_cwd_rw(&p), "{} must not be auto-allowed writable", p.display());
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(can_allow_cwd_rw(dir.path()));
    }

    #[test]
    fn resolve_allowed_paths_validates_rw_paths() {
        let rel = WriteScope::Scoped { rw_paths: vec![PathBuf::from("relative/path")] };
        assert!(resolve_allowed_paths(&rel, None).unwrap_err().contains("absolute path"));

        let missing = WriteScope::Scoped { rw_paths: vec![PathBuf::from("/nonexistent-omakai-landlock-test-dir")] };
        assert!(resolve_allowed_paths(&missing, None).unwrap_err().contains("does not exist"));

        let root = WriteScope::Scoped { rw_paths: vec![PathBuf::from("/")] };
        assert!(resolve_allowed_paths(&root, None).unwrap_err().contains("cannot include `/`"));
    }

    #[test]
    fn resolve_allowed_paths_readonly_only_permits_dev_null_and_shm() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = resolve_allowed_paths(&WriteScope::ReadOnly, Some(dir.path())).unwrap();
        assert!(allowed.contains(&PathBuf::from("/dev/null")));
        assert!(!allowed.contains(&dir.path().to_path_buf()));
        assert!(!allowed.contains(&PathBuf::from("/tmp")));
        assert!(!allowed.contains(&PathBuf::from("/var/tmp")));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_scoped_allows_cwd_and_tmp_and_blocks_outside_writes() {
        let Some(abi) = landlock_abi() else {
            return;
        };
        if abi < MIN_ABI {
            return;
        }

        // Create both `allowed_cwd` and `outside` inside the test binary's target directory
        // (guaranteed writable by the test runner and outside `/tmp`, `/var/tmp`, and `/dev/shm`).
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        let allowed_cwd = tempfile::tempdir_in(&exe_dir).unwrap();
        let outside = tempfile::tempdir_in(&exe_dir).unwrap();
        let extra_rw = tempfile::tempdir_in(&exe_dir).unwrap();
        let tmp_dir = tempfile::tempdir().unwrap();

        let existing_outside = outside.path().join("existing.txt");
        std::fs::write(&existing_outside, "keep-me").unwrap();

        let scope = WriteScope::Scoped { rw_paths: vec![extra_rw.path().to_path_buf()] };
        let cancel = tokio_util::sync::CancellationToken::new();

        // 1. Write inside allowed cwd, /tmp, and explicit rw_paths succeeds.
        let ok_script = format!(
            "printf 'cwd-ok' > cwd.txt && printf 'tmp-ok' > '{}' && printf 'rw-ok' > '{}'",
            tmp_dir.path().join("in-tmp.txt").display(),
            extra_rw.path().join("in-rw.txt").display(),
        );
        let mut ok_cmd = tokio::process::Command::new("/bin/bash");
        ok_cmd.args(["--noprofile", "--norc", "-c", &ok_script]).current_dir(allowed_cwd.path());
        let ok = crate::run::run_with_write_guard(ok_cmd, std::time::Duration::from_secs(10), 4096, &cancel, &scope).await;
        assert!(ok.success(), "expected allowed writes to succeed, got: {ok:?}");
        assert_eq!(std::fs::read_to_string(allowed_cwd.path().join("cwd.txt")).unwrap(), "cwd-ok");
        assert_eq!(std::fs::read_to_string(tmp_dir.path().join("in-tmp.txt")).unwrap(), "tmp-ok");
        assert_eq!(std::fs::read_to_string(extra_rw.path().join("in-rw.txt")).unwrap(), "rw-ok");

        // 2. Creating a new file in an outside directory fails with EACCES/EPERM.
        let blocked_new = outside.path().join("blocked.txt");
        let mut deny_create = tokio::process::Command::new("/bin/bash");
        deny_create
            .args(["--noprofile", "--norc", "-c", &format!("echo nope > '{}'", blocked_new.display())])
            .current_dir(allowed_cwd.path());
        let res = crate::run::run_with_write_guard(deny_create, std::time::Duration::from_secs(10), 4096, &cancel, &scope).await;
        assert!(!res.success(), "expected outside write to fail, got: {res:?}");
        assert!(!blocked_new.exists(), "blocked file must not have been created");
        let lower = res.output.to_ascii_lowercase();
        assert!(
            lower.contains("permission denied") || lower.contains("operation not permitted"),
            "expected EACCES/EPERM message, got: {}",
            res.output
        );

        // 3. Truncating an existing outside file also fails (requires Landlock ABI 3+).
        let mut deny_trunc = tokio::process::Command::new("/bin/bash");
        deny_trunc
            .args(["--noprofile", "--norc", "-c", &format!("truncate -s 0 '{}'", existing_outside.display())])
            .current_dir(allowed_cwd.path());
        let trunc = crate::run::run_with_write_guard(deny_trunc, std::time::Duration::from_secs(10), 4096, &cancel, &scope).await;
        assert!(!trunc.success(), "expected outside truncate to fail, got: {trunc:?}");
        assert_eq!(std::fs::read_to_string(&existing_outside).unwrap(), "keep-me");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn landlock_readonly_blocks_writes_outside_dev_null_and_dev_shm() {
        let Some(abi) = landlock_abi() else {
            return;
        };
        if abi < MIN_ABI {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();

        // Reading files and writing to /dev/null (and /dev/shm when present) succeed.
        let shm_probe = PathBuf::from(format!("/dev/shm/omakai-landlock-test-{}", std::process::id()));
        let ok_script = if Path::new("/dev/shm").is_dir() {
            format!(
                "echo ok > /dev/null && printf 'shm' > '{}' && rm -f '{}' && printf 'read-ok'",
                shm_probe.display(),
                shm_probe.display()
            )
        } else {
            "echo ok > /dev/null && printf 'read-ok'".to_string()
        };
        let mut ok_cmd = tokio::process::Command::new("/bin/bash");
        ok_cmd
            .args(["--noprofile", "--norc", "-c", &ok_script])
            .current_dir(dir.path());
        let ok = crate::run::run_with_write_guard(ok_cmd, std::time::Duration::from_secs(10), 4096, &cancel, &WriteScope::ReadOnly).await;
        let _ = std::fs::remove_file(&shm_probe);
        assert!(ok.success(), "expected ReadOnly /dev/null + /dev/shm writes to succeed, got: {ok:?}");
        assert_eq!(ok.output, "read-ok");

        // Writing inside cwd (/tmp/...) is blocked under ReadOnly.
        let blocked = dir.path().join("nope.txt");
        let mut deny_cmd = tokio::process::Command::new("/bin/bash");
        deny_cmd
            .args(["--noprofile", "--norc", "-c", &format!("echo bad > '{}'", blocked.display())])
            .current_dir(dir.path());
        let deny = crate::run::run_with_write_guard(deny_cmd, std::time::Duration::from_secs(10), 4096, &cancel, &WriteScope::ReadOnly).await;
        assert!(!deny.success(), "expected ReadOnly write to fail, got: {deny:?}");
        assert!(!blocked.exists());
        let lower = deny.output.to_ascii_lowercase();
        assert!(
            lower.contains("permission denied") || lower.contains("operation not permitted"),
            "expected EACCES/EPERM message, got: {}",
            deny.output
        );
    }
}
