//! Running child processes: where programs are found, which environment they get, and
//! how their output is bounded.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Where Omarchy keeps its commands when they are not on `PATH` (a systemd user service
/// starts with a short `PATH`).
const OMARCHY_BIN_FALLBACKS: &[&str] = &["/usr/share/omarchy/bin", "~/.local/share/omarchy/bin"];

/// Standard directories appended to `PATH` when missing so non-login shells
/// (`bash --noprofile --norc -c`) still find user-local and system binaries without
/// sourcing `~/.bash_profile` or `~/.profile`.
const SHELL_PATH_FALLBACKS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];

/// The machine as the tools see it. Tests replace the directories; nothing here reads
/// the graphical environment from the process, because the daemon is a systemd service.
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// When set, programs are looked up *only* here (tests put stub scripts in it).
    /// Children still get these directories in front of the inherited `PATH`.
    pub bin_dirs: Option<Vec<PathBuf>>,
    /// Replaces `$XDG_RUNTIME_DIR` when looking for the Hyprland and Wayland sockets.
    /// When set, `HYPRLAND_INSTANCE_SIGNATURE` from the process environment is ignored.
    pub runtime_dir: Option<PathBuf>,
    /// How long a launched program is watched for an immediate failure before it is
    /// reported as launched. Default 1.5 s.
    pub launch_grace: Option<Duration>,
}

impl Env {
    pub fn launch_grace(&self) -> Duration {
        self.launch_grace.unwrap_or(Duration::from_millis(1500))
    }

    fn home() -> Option<PathBuf> {
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
    }

    fn search_dirs(&self) -> Vec<PathBuf> {
        if let Some(dirs) = &self.bin_dirs {
            return dirs.clone();
        }
        let mut dirs: Vec<PathBuf> =
            std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        for fallback in OMARCHY_BIN_FALLBACKS {
            let dir = match fallback.strip_prefix("~/") {
                Some(rest) => match Self::home() {
                    Some(home) => home.join(rest),
                    None => continue,
                },
                None => PathBuf::from(fallback),
            };
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// Full path of an executable called `program`, or `None` when it is not installed.
    pub fn find(&self, program: &str) -> Option<PathBuf> {
        if program.contains('/') {
            return None;
        }
        self.search_dirs().into_iter().map(|dir| dir.join(program)).find(|path| is_executable(path))
    }

    fn xdg_runtime_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.runtime_dir {
            return Some(dir.clone());
        }
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir));
        }
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = PathBuf::from(format!("/run/user/{uid}"));
        dir.is_dir().then_some(dir)
    }

    /// The running Hyprland instance. Taken from the environment when present; otherwise
    /// from the directory name inside `$XDG_RUNTIME_DIR/hypr` (the newest one that has a
    /// control socket, because crashed instances leave their directory behind).
    pub fn hyprland_signature(&self) -> Option<String> {
        if self.runtime_dir.is_none() {
            if let Some(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().filter(|s| !s.is_empty()) {
                return Some(sig);
            }
        }
        let hypr = self.xdg_runtime_dir()?.join("hypr");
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

    fn wayland_display(&self) -> Option<String> {
        if self.runtime_dir.is_none() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return None; // already inherited
        }
        let dir = self.xdg_runtime_dir()?;
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
            .collect();
        names.sort();
        names.into_iter().next()
    }

    /// A command for `program` with the desktop environment filled in: stub/Omarchy
    /// directories on `PATH`, the Hyprland instance, the Wayland display and
    /// `OMARCHY_PATH` when the process does not have them.
    pub fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        let mut path: Vec<PathBuf> = self.bin_dirs.clone().unwrap_or_default();
        if let Some(dir) = program.parent().filter(|d| !d.as_os_str().is_empty()) {
            if !path.contains(&dir.to_path_buf()) {
                path.push(dir.to_path_buf());
            }
        }
        let inherited: Vec<PathBuf> =
            std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        for dir in inherited {
            if !path.contains(&dir) {
                path.push(dir);
            }
        }
        if let Some(home) = Self::home() {
            let local_bin = home.join(".local/bin");
            if local_bin.is_dir() && !path.contains(&local_bin) {
                path.push(local_bin);
            }
        }
        for fallback in SHELL_PATH_FALLBACKS {
            let dir = PathBuf::from(fallback);
            if !path.contains(&dir) {
                path.push(dir);
            }
        }
        if let Ok(joined) = std::env::join_paths(path) {
            cmd.env("PATH", joined);
        }
        if let Some(sig) = self.hyprland_signature() {
            cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
        }
        if let Some(display) = self.wayland_display() {
            cmd.env("WAYLAND_DISPLAY", display);
        }
        if let Some(dir) = &self.runtime_dir {
            cmd.env("XDG_RUNTIME_DIR", dir);
        } else if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            if let Some(dir) = self.xdg_runtime_dir() {
                cmd.env("XDG_RUNTIME_DIR", dir);
            }
        }
        if std::env::var_os("OMARCHY_PATH").is_none() {
            if let Some(root) = omarchy_root(program) {
                cmd.env("OMARCHY_PATH", root);
            }
        }
        cmd
    }
}

/// Omarchy's scripts read `$OMARCHY_PATH`. The packaged install is `/usr/share/omarchy`;
/// a checkout is the parent of the `bin` directory the program was found in, when that
/// parent holds Omarchy's `default` directory.
fn omarchy_root(program: &Path) -> Option<OsString> {
    let bin = program.parent()?;
    if bin.file_name().is_some_and(|n| n == "bin") {
        // `/usr/bin/omarchy` also sits in a `bin`, so ask for the `default` directory that only
        // an Omarchy tree has; otherwise `/usr` would be taken for the root.
        if let Some(root) = bin.parent().filter(|r| r.join("bin").join("omarchy").exists() && r.join("default").is_dir()) {
            return Some(root.as_os_str().to_owned());
        }
    }
    let packaged = Path::new("/usr/share/omarchy");
    packaged.is_dir().then(|| packaged.as_os_str().to_owned())
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

// ---------------------------------------------------------------------------------------
// Bounded output
// ---------------------------------------------------------------------------------------

/// Room kept for the "N bytes cut" line inside the cap.
const MARKER_ROOM: usize = 64;

/// Keeps the first and the last bytes of a stream and counts the rest, so a command
/// that prints gigabytes costs a few kilobytes of memory.
#[derive(Debug)]
pub struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
    head_cap: usize,
    tail_cap: usize,
}

impl Capture {
    /// `cap` is the largest rendered size in bytes.
    pub fn new(cap: usize) -> Self {
        let usable = cap.saturating_sub(MARKER_ROOM).max(2);
        let head_cap = usable / 2;
        Self { head: Vec::new(), tail: VecDeque::new(), total: 0, head_cap, tail_cap: usable - head_cap }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len();
        let room = self.head_cap - self.head.len();
        let (to_head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(to_head);
        // Only the last `tail_cap` bytes of `rest` can survive.
        let rest = &rest[rest.len().saturating_sub(self.tail_cap)..];
        let overflow = (self.tail.len() + rest.len()).saturating_sub(self.tail_cap);
        self.tail.drain(..overflow.min(self.tail.len()));
        self.tail.extend(rest);
    }

    /// Head, a line saying how much was cut, tail. Whole when nothing was cut.
    pub fn render(&self) -> String {
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        let cut = self.total - self.head.len() - tail.len();
        if cut == 0 {
            let mut all = self.head.clone();
            all.extend_from_slice(&tail);
            return String::from_utf8_lossy(&all).into_owned();
        }
        // Do not start or end in the middle of a UTF-8 character.
        let mut head = &self.head[..];
        while !head.is_empty() && std::str::from_utf8(head).is_err_and(|e| e.error_len().is_none()) {
            head = &head[..head.len() - 1];
        }
        let mut tail = &tail[..];
        while !tail.is_empty() && (tail[0] & 0xC0) == 0x80 {
            tail = &tail[1..];
        }
        let cut = self.total - head.len() - tail.len();
        format!(
            "{}\n[... {cut} bytes of output cut ...]\n{}",
            String::from_utf8_lossy(head).trim_end_matches('\n'),
            String::from_utf8_lossy(tail)
        )
    }
}

/// Cap a finished text: keep the head and the tail, say how much was cut.
pub fn cap_output(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut capture = Capture::new(cap);
    capture.push(text.as_bytes());
    capture.render()
}

// ---------------------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Exited(i32),
    /// Killed by a signal that was not ours.
    Signaled,
    TimedOut(Duration),
    Cancelled,
    /// The program could not be started.
    NotStarted(String),
    /// Started and left running (see [`launch`]).
    Launched,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub outcome: Outcome,
    /// stdout and stderr in arrival order, capped.
    pub output: String,
}

impl Finished {
    pub fn success(&self) -> bool {
        self.outcome == Outcome::Exited(0)
    }

    /// The text for the model: output, then what went wrong if anything did.
    pub fn into_text(self) -> (String, bool) {
        let output = self.output.trim_end().to_string();
        let note = match &self.outcome {
            Outcome::Exited(0) => {
                return (if output.is_empty() { "(no output)".to_string() } else { output }, false);
            }
            Outcome::Launched => {
                let note = "launched (still running)";
                return (if output.is_empty() { note.to_string() } else { format!("{output}\n[{note}]") }, false);
            }
            Outcome::Exited(code) => format!("[exit code {code}]"),
            Outcome::Signaled => "[killed by a signal]".to_string(),
            Outcome::TimedOut(limit) => {
                format!("[stopped: still running after {} seconds. Start long jobs in the background or in a terminal window]", limit.as_secs())
            }
            Outcome::Cancelled => "[cancelled by the user]".to_string(),
            Outcome::NotStarted(why) => why.clone(),
        };
        (if output.is_empty() { note } else { format!("{output}\n{note}") }, true)
    }
}

async fn pump(mut reader: impl AsyncRead + Unpin, capture: Arc<Mutex<Capture>>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut capture) = capture.lock() {
                    capture.push(&buf[..n]);
                }
            }
        }
    }
}

/// The tasks reading a child's output. Dropping them closes the pipes, which is right for
/// a command that was killed: whatever it left behind stops at its next write. A command
/// that may run as root cannot be killed, and a `pacman` that dies of a closed pipe in the
/// middle of a transaction leaves the system half updated. Its readers are left to run
/// until it ends by itself, also when the call that started it is stopped or dropped.
struct Pumps {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    outlive_the_call: bool,
}

impl Pumps {
    async fn finish(&mut self) {
        for task in &mut self.tasks {
            let _ = task.await;
        }
    }
}

impl Drop for Pumps {
    fn drop(&mut self) {
        if !self.outlive_the_call {
            for task in &self.tasks {
                task.abort();
            }
        }
    }
}

/// Ensures the spawned child's process group is killed even if the caller drops
/// `run()` mid-flight (e.g., inside an outer `tokio::select!` on cancellation).
struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.pid = None;
    }

    fn kill_now(&mut self) {
        if let Some(pid) = self.pid.take() {
            // SAFETY: plain syscall on a process group we created (process_group(0) makes
            // the child's pid the group id). Failure only means it is already gone.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Build a `bwrap` (bubblewrap) wrapper around `program` and `args`: read-only `/`,
/// private `/tmp`, writable `sandbox.rw_paths` and non-home `cwd`, optional `--unshare-net`,
/// `--die-with-parent`, and `--tmpfs` masks applied last so parent binds never uncover them.
pub fn wrap_bwrap(
    env: &Env,
    sandbox: &omakai_core::config::SandboxConfig,
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
) -> Result<Command, String> {
    let bwrap = match sandbox.bwrap_binary.as_deref() {
        Some(path) if is_executable(path) => path.to_path_buf(),
        Some(path) => {
            return Err(format!(
                "Sandbox enabled, but configured bwrap binary `{}` is missing or not executable.",
                path.display()
            ));
        }
        None => env.find("bwrap").ok_or_else(|| {
            "Sandbox enabled, but `bwrap` (bubblewrap) was not found on PATH. Install bubblewrap (`sudo pacman -S bubblewrap`) or set `[sandbox] shell = false`.".to_string()
        })?,
    };
    let masks = sensitive_sandbox_masks();
    let mut cmd = env.command(&bwrap);
    cmd.args([
        "--die-with-parent",
        "--unshare-pid",
        "--new-session",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]);
    if sandbox.unshare_net {
        cmd.arg("--unshare-net");
    }
    for path in &sandbox.ro_paths {
        if !path.is_absolute() {
            return Err(format!(
                "Sandbox `ro_paths` entry `{}` must be an absolute path.",
                path.display()
            ));
        }
        if !path.exists() {
            return Err(format!(
                "Sandbox `ro_paths` entry `{}` does not exist.",
                path.display()
            ));
        }
        cmd.arg("--ro-bind").arg(path).arg(path);
    }
    for path in &sandbox.rw_paths {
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
            return Err("Sandbox `rw_paths` cannot include `/` (it would make the whole filesystem writable).".to_string());
        }
        cmd.arg("--bind").arg(path).arg(path);
    }
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        if should_bind_cwd_rw(dir, &masks) {
            cmd.arg("--bind").arg(dir).arg(dir);
        }
        cmd.arg("--chdir").arg(dir);
    }
    // Apply masks AFTER all binds: bwrap processes mounts in order, so a parent `--bind`
    // (e.g. `rw_paths = ["/home/user"]`) must never uncover masked credential or runtime dirs.
    for mask in &masks {
        cmd.arg("--tmpfs").arg(mask);
    }
    cmd.arg("--").arg(program).args(args);
    Ok(cmd)
}

/// Build a non-login, non-interactive `bash --noprofile --norc -c <command>` invocation,
/// clearing `BASH_ENV` so profile and startup scripts never run implicitly, keeping an
/// explicit usable `PATH`, and wrapping with `bwrap` when `sandbox.shell` is enabled.
pub fn bash_command(
    env: &Env,
    sandbox: &omakai_core::config::SandboxConfig,
    command: &str,
    cwd: Option<&Path>,
) -> Result<Command, String> {
    let bash = env.find("bash").unwrap_or_else(|| PathBuf::from("/bin/bash"));
    let cwd = cwd.filter(|d| d.is_dir());
    let mut cmd = if sandbox.shell {
        wrap_bwrap(env, sandbox, &bash, &["--noprofile", "--norc", "-c", command], cwd)?
    } else {
        let mut cmd = env.command(&bash);
        cmd.args(["--noprofile", "--norc", "-c", command]);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd
    };
    // Non-interactive `bash -c` sources `$BASH_ENV` even with `--noprofile --norc`.
    cmd.env_remove("BASH_ENV");
    Ok(cmd)
}

pub(crate) fn should_bind_cwd_rw(dir: &Path, masks: &[PathBuf]) -> bool {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if dir == Path::new("/") || canon_dir == Path::new("/") {
        return false;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let canon_home = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        if dir == home || canon_dir == canon_home {
            return false;
        }
    }
    !masks.iter().any(|mask| {
        let canon_mask = std::fs::canonicalize(mask).unwrap_or_else(|_| mask.clone());
        mask.starts_with(dir) || canon_mask.starts_with(&canon_dir)
    })
}

fn push_mask_if_dir(masks: &mut Vec<PathBuf>, p: PathBuf) {
    if !p.is_absolute() || !p.is_dir() {
        return;
    }
    if !masks.contains(&p) {
        masks.push(p.clone());
    }
    if let Ok(canon) = std::fs::canonicalize(&p)
        && canon != p
        && canon.is_dir()
        && !masks.contains(&canon)
    {
        masks.push(canon);
    }
}

pub(crate) fn sensitive_sandbox_masks() -> Vec<PathBuf> {
    let mut masks = Vec::new();
    let run_user = PathBuf::from("/run/user");
    push_mask_if_dir(&mut masks, run_user.clone());
    if let Some(xdg_rt) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && !xdg_rt.starts_with(&run_user)
    {
        push_mask_if_dir(&mut masks, xdg_rt);
    }
    push_mask_if_dir(&mut masks, omakai_core::paths::config_dir());
    push_mask_if_dir(&mut masks, omakai_core::paths::state_dir());
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for rel in [".ssh", ".gnupg", ".aws", ".config/omakai", ".local/state/omakai"] {
            push_mask_if_dir(&mut masks, home.join(rel));
        }
    }
    masks
}

/// Run `cmd` to the end, to `timeout`, or until `cancel`, whichever comes first. The
/// child gets its own process group so stopping it also stops what it started.
/// On Linux, sets `PR_SET_NO_NEW_PRIVS` so background tool calls cannot escalate via setuid,
/// and supervises non-`bwrap` commands under a dedicated `PR_SET_CHILD_SUBREAPER` child so
/// detached `setsid()`/`setpgid()` grandchildren are reaped on timeout or cancellation.
pub async fn run(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, true, false, None).await
}

/// Like [`run`], additionally enforcing a Linux Landlock ABI 3+ filesystem write guard on
/// the child process. Fails closed with [`Outcome::NotStarted`] on non-Linux or kernels
/// below Landlock ABI 3.
pub async fn run_with_write_guard(
    cmd: Command,
    timeout: Duration,
    cap: usize,
    cancel: &CancellationToken,
    scope: &crate::landlock::WriteScope,
) -> Finished {
    run_inner(cmd, timeout, cap, cancel, true, false, Some(scope)).await
}

/// Like [`run`], for `sudo` and nothing else: the child may gain privileges, which every
/// other command started here is barred from. A root process cannot be killed from here,
/// so after a timeout or a stop this returns without waiting for it to end.
pub async fn run_sudo(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, true, true, None).await
}

/// Like [`run`], but captures only stdout on success (stderr is kept only when the
/// process fails) so stderr warnings cannot corrupt machine-parsed JSON output.
pub async fn run_stdout(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, false, false, None).await
}

async fn run_inner(
    mut cmd: Command,
    timeout: Duration,
    cap: usize,
    cancel: &CancellationToken,
    merge_stderr: bool,
    may_gain_privileges: bool,
    write_scope: Option<&crate::landlock::WriteScope>,
) -> Finished {
    let ruleset = match write_scope {
        Some(scope) => {
            let cwd = cmd.as_std().get_current_dir();
            match crate::landlock::PreparedRuleset::build(scope, cwd) {
                Ok(ruleset) => Some(ruleset),
                Err(why) => return Finished { outcome: Outcome::NotStarted(why), output: String::new() },
            }
        }
        None => None,
    };

    #[cfg(target_os = "linux")]
    if !may_gain_privileges && !is_bwrap_unshared_pid(&cmd) {
        return linux_subreaper::run_supervised(cmd, timeout, cap, cancel, merge_stderr, ruleset).await;
    }

    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
    #[cfg(target_os = "linux")]
    if !may_gain_privileges {
        // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, ...)` and `landlock_restrict_self` are raw
        // async-signal-safe syscalls; `ruleset` stays alive until `cmd` is dropped.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(ref rs) = ruleset
                    && let Err(errno) = crate::landlock::restrict_self_raw(rs.raw_fd())
                {
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = ruleset;
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = cmd.as_std().get_program().to_string_lossy().into_owned();
            return Finished { outcome: Outcome::NotStarted(format!("could not start {program}: {e}")), output: String::new() };
        }
    };
    let stdout_cap = Arc::new(Mutex::new(Capture::new(cap)));
    let stderr_cap = if merge_stderr { stdout_cap.clone() } else { Arc::new(Mutex::new(Capture::new(cap))) };
    // The readers of a command that may be root are not tied to this call: see `Pumps`.
    let mut pumps = Pumps { tasks: Vec::new(), outlive_the_call: may_gain_privileges };
    if let Some(out) = child.stdout.take() {
        pumps.tasks.push(tokio::spawn(pump(out, stdout_cap.clone())));
    }
    if let Some(err) = child.stderr.take() {
        pumps.tasks.push(tokio::spawn(pump(err, stderr_cap.clone())));
    }
    let mut pg_guard = ProcessGroupGuard { pid: child.id() };
    let outcome = tokio::select! {
        status = child.wait() => {
            pg_guard.disarm();
            match status {
                Ok(status) => status.code().map(Outcome::Exited).unwrap_or(Outcome::Signaled),
                Err(e) => Outcome::NotStarted(format!("lost track of the process: {e}")),
            }
        }
        _ = tokio::time::sleep(timeout) => Outcome::TimedOut(timeout),
        _ = cancel.cancelled() => Outcome::Cancelled,
    };
    if matches!(outcome, Outcome::TimedOut(_) | Outcome::Cancelled) {
        pg_guard.kill_now();
        if may_gain_privileges {
            // The kill does not reach a root process: do not wait for one that goes on.
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        } else {
            let _ = child.wait().await;
        }
    }
    // A background grandchild can keep the pipes open; do not wait for it.
    let _ = tokio::time::timeout(Duration::from_millis(300), pumps.finish()).await;
    drop(pumps);
    let mut output = stdout_cap.lock().map(|c| c.render()).unwrap_or_default();
    if !merge_stderr && !matches!(outcome, Outcome::Exited(0)) {
        let err = stderr_cap.lock().map(|c| c.render()).unwrap_or_default();
        if !err.is_empty() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&err);
        }
    }
    Finished { outcome, output }
}

/// Returns true when `cmd` is already wrapped by `wrap_bwrap` with PID-namespace isolation
/// (`--unshare-pid` and `--die-with-parent`), which reaps descendants in the kernel without
/// needing a separate subreaper supervisor.
#[cfg(target_os = "linux")]
fn is_bwrap_unshared_pid(cmd: &Command) -> bool {
    let mut unshare_pid = false;
    let mut die_with_parent = false;
    let mut ro_bind = false;
    for arg in cmd.as_std().get_args() {
        if arg == "--" {
            break;
        }
        if arg == "--unshare-pid" {
            unshare_pid = true;
        } else if arg == "--die-with-parent" {
            die_with_parent = true;
        } else if arg == "--ro-bind" {
            ro_bind = true;
        }
    }
    unshare_pid && die_with_parent && ro_bind
}

/// Lightweight Linux `PR_SET_CHILD_SUBREAPER` supervisor for non-root, non-`bwrap` commands.
///
/// A dedicated forked supervisor child enables `PR_SET_CHILD_SUBREAPER` on *itself* (never on
/// `omakaid` or the test runner) and spawns the actual worker command. On timeout, cancellation,
/// dropped future, or parent crash, closing the control pipe signals the supervisor to SIGKILL
/// and reap the worker and every surviving descendant — including `setsid()` / `setpgid()`
/// grandchildren and double-forked orphans — using only async-signal-safe syscalls.
#[cfg(target_os = "linux")]
mod linux_subreaper {
    use super::{Capture, Finished, Outcome, Pumps, is_executable, pump};
    use crate::landlock::PreparedRuleset;
    use std::collections::BTreeMap;
    use std::ffi::{CString, OsStr, OsString};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::unix::pipe::Receiver;
    use tokio::process::Command;
    use tokio_util::sync::CancellationToken;

    struct SupervisorGuard {
        supervisor_pid: Option<libc::pid_t>,
        ctrl_write: Option<OwnedFd>,
    }

    impl SupervisorGuard {
        fn disarm(&mut self) -> Option<libc::pid_t> {
            let _ = self.ctrl_write.take();
            self.supervisor_pid.take()
        }

        fn signal_teardown(&mut self) {
            if let Some(fd) = self.ctrl_write.take() {
                // Write a wake byte before closing so the supervisor's `poll()` gets `POLLIN`
                // immediately even if another concurrent fork hasn't closed inherited fds yet.
                // SAFETY: non-blocking 1-byte write to an owned pipe fd.
                let _ = unsafe { libc::write(fd.as_raw_fd(), b"K".as_ptr() as *const libc::c_void, 1) };
            }
        }

        fn take_pid(&mut self) -> Option<libc::pid_t> {
            self.supervisor_pid.take()
        }
    }

    impl Drop for SupervisorGuard {
        fn drop(&mut self) {
            self.signal_teardown();
            if let Some(pid) = self.supervisor_pid.take() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || reap_pid(pid));
                } else {
                    reap_pid(pid);
                }
            }
        }
    }

    fn reap_pid(pid: libc::pid_t) {
        loop {
            let mut st: libc::c_int = 0;
            // SAFETY: plain waitpid on a child pid we forked.
            let rc = unsafe { libc::waitpid(pid, &mut st, 0) };
            if rc < 0 && last_errno() == libc::EINTR {
                continue;
            }
            break;
        }
    }

    #[inline]
    fn last_errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn ensure_fd_ge_3(fd: OwnedFd) -> std::io::Result<OwnedFd> {
        if fd.as_raw_fd() >= 3 {
            return Ok(fd);
        }
        // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open fd to the lowest available slot >= 3.
        let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `dup >= 3` is a fresh fd owned here; `fd` drops and closes the old slot.
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe2` initializes both elements of `fds` on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both descriptors are freshly created and uniquely owned here.
        let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((ensure_fd_ge_3(r)?, ensure_fd_ge_3(w)?))
    }

    fn open_devnull_ro() -> std::io::Result<OwnedFd> {
        // SAFETY: static NUL-terminated path for `/dev/null`.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd >= 0` is a freshly opened descriptor owned here.
        ensure_fd_ge_3(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
        // SAFETY: `F_GETFL` / `F_SETFL` on a valid open fd.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn build_env_map(cmd: &std::process::Command) -> BTreeMap<OsString, OsString> {
        let mut map: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
        for (k, v) in cmd.get_envs() {
            match v {
                Some(val) => {
                    map.insert(k.to_os_string(), val.to_os_string());
                }
                None => {
                    map.remove(k);
                }
            }
        }
        map
    }

    fn resolve_program(program: &OsStr, env_map: &BTreeMap<OsString, OsString>) -> Result<CString, String> {
        let lossy = program.to_string_lossy();
        if program.as_bytes().contains(&b'/') {
            return CString::new(program.as_bytes())
                .map_err(|_| format!("could not start {lossy}: program path contains NUL byte"));
        }
        let default_path = OsString::from("/usr/bin:/bin");
        let path_var = env_map.get(OsStr::new("PATH")).unwrap_or(&default_path);
        for dir in std::env::split_paths(path_var) {
            let candidate = if dir.as_os_str().is_empty() {
                PathBuf::from(program)
            } else {
                dir.join(program)
            };
            if is_executable(&candidate) {
                return CString::new(candidate.as_os_str().as_bytes())
                    .map_err(|_| format!("could not start {lossy}: resolved path contains NUL byte"));
            }
        }
        Err(format!(
            "could not start {lossy}: {}",
            std::io::Error::from_raw_os_error(libc::ENOENT)
        ))
    }

    fn cstring_from_os(s: &OsStr, label: &str) -> Result<CString, String> {
        CString::new(s.as_bytes()).map_err(|_| format!("could not start command: {label} contains NUL byte"))
    }

    struct SpawnedSupervisor {
        guard: SupervisorGuard,
        exec_r: OwnedFd,
        status_r: OwnedFd,
        out_r: OwnedFd,
        err_r: OwnedFd,
    }

    /// Build exec arguments/env and `fork()` the supervisor synchronously so no raw
    /// `*const c_char` pointers ever live across an `.await` point.
    fn spawn_supervised_sync(
        cmd: &Command,
        ruleset: Option<PreparedRuleset>,
    ) -> Result<SpawnedSupervisor, String> {
        let std_cmd = cmd.as_std();
        let program_os = std_cmd.get_program();
        let program_lossy = program_os.to_string_lossy().into_owned();

        let env_map = build_env_map(std_cmd);
        let prog_cstr = resolve_program(program_os, &env_map)?;

        let mut argv_cstrs = Vec::new();
        argv_cstrs.push(cstring_from_os(program_os, "program")?);
        for arg in std_cmd.get_args() {
            argv_cstrs.push(cstring_from_os(arg, "argument")?);
        }
        let mut argv_ptrs: Vec<*const libc::c_char> = argv_cstrs.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let mut envp_cstrs = Vec::with_capacity(env_map.len());
        for (k, v) in &env_map {
            let mut bytes = Vec::with_capacity(k.as_bytes().len() + 1 + v.as_bytes().len());
            bytes.extend_from_slice(k.as_bytes());
            bytes.push(b'=');
            bytes.extend_from_slice(v.as_bytes());
            if let Ok(c) = CString::new(bytes) {
                envp_cstrs.push(c);
            }
        }
        let mut envp_ptrs: Vec<*const libc::c_char> = envp_cstrs.iter().map(|s| s.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());

        let cwd_cstr = match std_cmd.get_current_dir() {
            Some(dir) => Some(cstring_from_os(dir.as_os_str(), "working directory")?),
            None => None,
        };
        let cwd_ptr = cwd_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());

        let setup_pipes = || -> std::io::Result<_> {
            let (out_r, out_w) = pipe_cloexec()?;
            let (err_r, err_w) = pipe_cloexec()?;
            let (ctrl_r, ctrl_w) = pipe_cloexec()?;
            let (exec_r, exec_w) = pipe_cloexec()?;
            let (status_r, status_w) = pipe_cloexec()?;
            let devnull = open_devnull_ro()?;
            Ok((out_r, out_w, err_r, err_w, ctrl_r, ctrl_w, exec_r, exec_w, status_r, status_w, devnull))
        };
        let (out_r, out_w, err_r, err_w, ctrl_r, ctrl_w, exec_r, exec_w, status_r, status_w, devnull) =
            setup_pipes().map_err(|e| format!("could not start {program_lossy}: {e}"))?;
        set_nonblocking(ctrl_w.as_raw_fd())
            .map_err(|e| format!("could not start {program_lossy}: {e}"))?;

        let ruleset_fd: RawFd = ruleset.as_ref().map_or(-1, PreparedRuleset::raw_fd);
        // SAFETY: `getpgrp` has no preconditions and cannot fail.
        let parent_pgid = unsafe { libc::getpgrp() };

        // SAFETY: after `fork()`, the child (`supervisor_main`) invokes only raw async-signal-safe
        // syscalls and never touches Rust allocators, locks, or Tokio state before `execve`/`_exit`.
        let supervisor_pid = unsafe { libc::fork() };
        if supervisor_pid < 0 {
            let e = std::io::Error::last_os_error();
            return Err(format!("could not start {program_lossy}: {e}"));
        }
        if supervisor_pid == 0 {
            // Child process: close all unrelated inherited fds so this long-lived supervisor
            // never pins parent sockets, files, or sibling supervisors' control pipes open.
            unsafe {
                close_unneeded_fds(&[
                    devnull.as_raw_fd(),
                    out_w.as_raw_fd(),
                    err_w.as_raw_fd(),
                    ctrl_r.as_raw_fd(),
                    exec_w.as_raw_fd(),
                    status_w.as_raw_fd(),
                    ruleset_fd,
                ]);
                supervisor_main(
                    parent_pgid,
                    devnull.as_raw_fd(),
                    out_w.as_raw_fd(),
                    err_w.as_raw_fd(),
                    ctrl_r.as_raw_fd(),
                    exec_w.as_raw_fd(),
                    status_w.as_raw_fd(),
                    ruleset_fd,
                    prog_cstr.as_ptr(),
                    argv_ptrs.as_ptr(),
                    envp_ptrs.as_ptr(),
                    cwd_ptr,
                );
            }
        }

        // Parent process: close child-only fds immediately and arm guard before returning.
        drop(out_w);
        drop(err_w);
        drop(ctrl_r);
        drop(exec_w);
        drop(status_w);
        drop(devnull);
        drop(ruleset);

        Ok(SpawnedSupervisor {
            guard: SupervisorGuard {
                supervisor_pid: Some(supervisor_pid),
                ctrl_write: Some(ctrl_w),
            },
            exec_r,
            status_r,
            out_r,
            err_r,
        })
    }

    pub(super) async fn run_supervised(
        cmd: Command,
        timeout: Duration,
        cap: usize,
        cancel: &CancellationToken,
        merge_stderr: bool,
        ruleset: Option<PreparedRuleset>,
    ) -> Finished {
        let program_lossy = cmd.as_std().get_program().to_string_lossy().into_owned();
        let SpawnedSupervisor {
            mut guard,
            exec_r,
            status_r,
            out_r,
            err_r,
        } = match spawn_supervised_sync(&cmd, ruleset) {
            Ok(s) => s,
            Err(why) => return Finished { outcome: Outcome::NotStarted(why), output: String::new() },
        };

        let into_rx = |fd: OwnedFd| -> std::io::Result<Receiver> {
            set_nonblocking(fd.as_raw_fd())?;
            Receiver::from_owned_fd(fd)
        };
        let (mut exec_rx, mut status_rx, out_rx, err_rx) = match (
            into_rx(exec_r),
            into_rx(status_r),
            into_rx(out_r),
            into_rx(err_r),
        ) {
            (Ok(er), Ok(sr), Ok(or), Ok(err)) => (er, sr, or, err),
            (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => {
                guard.signal_teardown();
                return Finished {
                    outcome: Outcome::NotStarted(format!("could not start {program_lossy}: {e}")),
                    output: String::new(),
                };
            }
        };

        // Check whether the worker's `chdir` / `prctl` / `landlock` / `execve` succeeded.
        let mut exec_buf = [0u8; 4];
        let mut exec_n = 0usize;
        while exec_n < exec_buf.len() {
            match exec_rx.read(&mut exec_buf[exec_n..]).await {
                Ok(0) => break,
                Ok(n) => exec_n += n,
                Err(_) => break,
            }
        }
        if exec_n == 4 {
            let errno = i32::from_ne_bytes(exec_buf);
            guard.signal_teardown();
            if let Some(pid) = guard.take_pid() {
                let _ = tokio::time::timeout(Duration::from_secs(2), tokio::task::spawn_blocking(move || reap_pid(pid))).await;
            }
            let err = std::io::Error::from_raw_os_error(errno);
            return Finished {
                outcome: Outcome::NotStarted(format!("could not start {program_lossy}: {err}")),
                output: String::new(),
            };
        }

        let stdout_cap = Arc::new(Mutex::new(Capture::new(cap)));
        let stderr_cap = if merge_stderr { stdout_cap.clone() } else { Arc::new(Mutex::new(Capture::new(cap))) };
        let mut pumps = Pumps {
            tasks: vec![
                tokio::spawn(pump(out_rx, stdout_cap.clone())),
                tokio::spawn(pump(err_rx, stderr_cap.clone())),
            ],
            outlive_the_call: false,
        };

        let read_status = async {
            let mut buf = [0u8; 4];
            let mut got = 0usize;
            while got < buf.len() {
                match status_rx.read(&mut buf[got..]).await {
                    Ok(0) => return None,
                    Ok(n) => got += n,
                    Err(_) => return None,
                }
            }
            Some(i32::from_ne_bytes(buf))
        };

        let outcome = tokio::select! {
            status = read_status => {
                if let Some(pid) = guard.disarm() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::task::spawn_blocking(move || reap_pid(pid)),
                    ).await;
                }
                match status {
                    Some(wstatus) if libc::WIFEXITED(wstatus) => Outcome::Exited(libc::WEXITSTATUS(wstatus)),
                    Some(_) => Outcome::Signaled,
                    None => Outcome::Signaled,
                }
            }
            _ = tokio::time::sleep(timeout) => Outcome::TimedOut(timeout),
            _ = cancel.cancelled() => Outcome::Cancelled,
        };

        if matches!(outcome, Outcome::TimedOut(_) | Outcome::Cancelled) {
            guard.signal_teardown();
            if let Some(pid) = guard.take_pid() {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || reap_pid(pid)),
                )
                .await;
            }
        }

        let _ = tokio::time::timeout(Duration::from_millis(300), pumps.finish()).await;
        drop(pumps);

        let mut output = stdout_cap.lock().map(|c| c.render()).unwrap_or_default();
        if !merge_stderr && !matches!(outcome, Outcome::Exited(0)) {
            let err = stderr_cap.lock().map(|c| c.render()).unwrap_or_default();
            if !err.is_empty() {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&err);
            }
        }
        Finished { outcome, output }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn supervisor_main(
        parent_pgid: libc::pid_t,
        devnull_fd: RawFd,
        out_w: RawFd,
        err_w: RawFd,
        ctrl_r: RawFd,
        exec_w: RawFd,
        status_w: RawFd,
        ruleset_fd: RawFd,
        prog_ptr: *const libc::c_char,
        argv_ptr: *const *const libc::c_char,
        envp_ptr: *const *const libc::c_char,
        cwd_ptr: *const libc::c_char,
    ) -> ! {
        unsafe {
            let _ = libc::setpgid(0, 0);
            let _ = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);

            let worker_pid = libc::fork();
            if worker_pid < 0 {
                write_i32_raw(exec_w, last_errno());
                libc::_exit(127);
            }

            if worker_pid == 0 {
                // Worker process: wire stdio, apply NO_NEW_PRIVS + optional Landlock, then execve.
                libc::close(ctrl_r);
                libc::close(status_w);
                let _ = libc::setpgid(0, 0);
                // Restore default SIGPIPE (Rust's runtime ignores it in the parent).
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);

                if libc::dup2(devnull_fd, 0) < 0 || libc::dup2(out_w, 1) < 0 || libc::dup2(err_w, 2) < 0 {
                    write_i32_raw(exec_w, last_errno());
                    libc::_exit(127);
                }
                libc::close(devnull_fd);
                libc::close(out_w);
                libc::close(err_w);

                if !cwd_ptr.is_null() && libc::chdir(cwd_ptr) != 0 {
                    write_i32_raw(exec_w, last_errno());
                    libc::_exit(127);
                }
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    write_i32_raw(exec_w, last_errno());
                    libc::_exit(127);
                }
                if ruleset_fd >= 0
                    && let Err(errno) = crate::landlock::restrict_self_raw(ruleset_fd)
                {
                    write_i32_raw(exec_w, errno);
                    libc::_exit(127);
                }
                libc::execve(prog_ptr, argv_ptr, envp_ptr);
                write_i32_raw(exec_w, last_errno());
                libc::_exit(127);
            }

            // Supervisor process: release worker-only write fds so EOF propagates on worker exit.
            libc::close(devnull_fd);
            libc::close(out_w);
            libc::close(err_w);
            libc::close(exec_w);
            if ruleset_fd >= 0 {
                libc::close(ruleset_fd);
            }

            let self_pid = libc::getpid();
            let pidfd = libc::syscall(libc::SYS_pidfd_open, worker_pid, 0u32) as libc::c_int;

            loop {
                // Reap any already-exited child; deliver worker exit status immediately.
                loop {
                    let mut st: libc::c_int = 0;
                    let reaped = libc::waitpid(-1, &mut st, libc::WNOHANG);
                    if reaped == worker_pid {
                        if pidfd >= 0 {
                            libc::close(pidfd);
                        }
                        write_i32_raw(status_w, st);
                        libc::close(status_w);
                        while libc::waitpid(-1, &mut st, libc::WNOHANG) > 0 {}
                        libc::_exit(0);
                    } else if reaped <= 0 {
                        break;
                    }
                }

                let mut fds = [
                    libc::pollfd { fd: ctrl_r, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 },
                ];
                let (nfds, timeout_ms) = if pidfd >= 0 { (2, -1) } else { (1, 15) };
                let rc = libc::poll(fds.as_mut_ptr(), nfds, timeout_ms);
                if rc < 0 && last_errno() == libc::EINTR {
                    continue;
                }

                if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    if pidfd >= 0 {
                        libc::close(pidfd);
                    }
                    kill_and_reap_descendants(self_pid, parent_pgid, worker_pid);
                    libc::close(status_w);
                    libc::_exit(0);
                }
            }
        }
    }

    /// Close every inherited fd >= 3 not listed in `keep`, using only async-signal-safe
    /// syscalls and fixed stack buffers. Runs in batches after closing the directory fd so
    /// closing fds never perturbs an in-progress `/proc/self/fd` scan.
    unsafe fn close_unneeded_fds(keep: &[RawFd]) {
        let is_kept = |fd: RawFd| keep.contains(&fd);

        for _pass in 0..32 {
            let dir_fd = unsafe {
                libc::open(
                    c"/proc/self/fd".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if dir_fd < 0 {
                for fd in 3..1024 {
                    if !is_kept(fd) {
                        unsafe { libc::close(fd) };
                    }
                }
                return;
            }
            let mut to_close = [0 as RawFd; 256];
            let mut count = 0usize;
            let mut overflow = false;
            let mut dirent_buf = [0u8; 4096];
            'read: loop {
                let nread = unsafe {
                    libc::syscall(
                        libc::SYS_getdents64,
                        dir_fd,
                        dirent_buf.as_mut_ptr(),
                        dirent_buf.len(),
                    )
                };
                if nread <= 0 {
                    break;
                }
                let nread = nread as usize;
                let mut offset = 0usize;
                while offset + 20 <= nread {
                    let reclen =
                        u16::from_ne_bytes([dirent_buf[offset + 16], dirent_buf[offset + 17]]) as usize;
                    if reclen < 20 || offset + reclen > nread {
                        break;
                    }
                    let name_start = offset + 19;
                    let name_slice = &dirent_buf[name_start..offset + reclen];
                    let name_len = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                    if let Some(fd) = parse_ascii_pid(&name_slice[..name_len])
                        && fd >= 3
                        && fd != dir_fd
                        && !is_kept(fd)
                    {
                        if count < to_close.len() {
                            to_close[count] = fd;
                            count += 1;
                        } else {
                            overflow = true;
                            break 'read;
                        }
                    }
                    offset += reclen;
                }
            }
            unsafe { libc::close(dir_fd) };
            for &fd in &to_close[..count] {
                unsafe { libc::close(fd) };
            }
            if !overflow || count == 0 {
                return;
            }
        }
    }

    unsafe fn write_i32_raw(fd: RawFd, value: i32) {
        let bytes = value.to_ne_bytes();
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    fd,
                    bytes.as_ptr().add(written) as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            if n <= 0 {
                if n < 0 && last_errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            written += n as usize;
        }
    }

    unsafe fn kill_pid_and_group(pid: libc::pid_t, self_pid: libc::pid_t, parent_pgid: libc::pid_t) {
        if pid <= 1 || pid == self_pid {
            return;
        }
        unsafe {
            let pgid = libc::getpgid(pid);
            if pgid > 1 && pgid != self_pid && pgid != parent_pgid {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
            let _ = libc::kill(pid, libc::SIGKILL);
        }
    }

    unsafe fn reap_until_idle() -> bool {
        loop {
            let mut st: libc::c_int = 0;
            let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
            if r > 0 {
                continue;
            }
            return r == -1 && last_errno() == libc::ECHILD;
        }
    }

    unsafe fn kill_and_reap_descendants(
        self_pid: libc::pid_t,
        parent_pgid: libc::pid_t,
        worker_pid: libc::pid_t,
    ) {
        unsafe {
            kill_pid_and_group(worker_pid, self_pid, parent_pgid);

            // As a subreaper, every orphaned descendant (including `setsid()` / `setpgid()`
            // grandchildren and double-forked processes) is reparented to `self_pid` as its
            // parent exits. Killing direct children of `self_pid` and reaping in a loop walks
            // the entire subtree with O(1) stack memory until `waitpid` reports `ECHILD`.
            for _round in 0..100 {
                if reap_until_idle() {
                    return;
                }
                let found_fast = kill_children_from_proc_children(self_pid, parent_pgid);
                if !found_fast {
                    kill_direct_children_from_proc_scan(self_pid, parent_pgid);
                }
                if reap_until_idle() {
                    return;
                }
                libc::poll(std::ptr::null_mut(), 0, 5);
            }
        }
    }

    fn write_u32_ascii(buf: &mut [u8], mut n: u32) -> usize {
        let mut tmp = [0u8; 10];
        let mut len = 0usize;
        if n == 0 {
            if !buf.is_empty() {
                buf[0] = b'0';
                return 1;
            }
            return 0;
        }
        while n > 0 && len < tmp.len() {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
        let out = len.min(buf.len());
        for i in 0..out {
            buf[i] = tmp[len - 1 - i];
        }
        out
    }

    /// Fast path: read `/proc/<self_pid>/task/<self_pid>/children` (available when
    /// `CONFIG_PROC_CHILDREN=y`) and SIGKILL every direct child listed.
    unsafe fn kill_children_from_proc_children(self_pid: libc::pid_t, parent_pgid: libc::pid_t) -> bool {
        if self_pid <= 0 {
            return false;
        }
        let mut path = [0u8; 64];
        let prefix = b"/proc/";
        path[..prefix.len()].copy_from_slice(prefix);
        let mut pos = prefix.len();
        pos += write_u32_ascii(&mut path[pos..], self_pid as u32);
        let mid = b"/task/";
        path[pos..pos + mid.len()].copy_from_slice(mid);
        pos += mid.len();
        pos += write_u32_ascii(&mut path[pos..], self_pid as u32);
        let tail = b"/children\0";
        if pos + tail.len() > path.len() {
            return false;
        }
        path[pos..pos + tail.len()].copy_from_slice(tail);

        let fd = unsafe { libc::open(path.as_ptr() as *const libc::c_char, libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return false;
        }
        let mut buf = [0u8; 4096];
        let mut killed_any = false;
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let slice = &buf[..n as usize];
            let mut cur: i32 = 0;
            let mut in_num = false;
            for &b in slice {
                if b.is_ascii_digit() {
                    cur = cur.saturating_mul(10).saturating_add((b - b'0') as i32);
                    in_num = true;
                } else if in_num {
                    unsafe { kill_pid_and_group(cur, self_pid, parent_pgid) };
                    killed_any = true;
                    cur = 0;
                    in_num = false;
                }
            }
            if in_num {
                unsafe { kill_pid_and_group(cur, self_pid, parent_pgid) };
                killed_any = true;
            }
        }
        unsafe { libc::close(fd) };
        killed_any
    }

    /// Fallback path: stream `/proc` via `getdents64` with fixed stack buffers and SIGKILL
    /// every process whose `/proc/<pid>/stat` reports `ppid == self_pid`.
    unsafe fn kill_direct_children_from_proc_scan(self_pid: libc::pid_t, parent_pgid: libc::pid_t) {
        let dir_fd = unsafe {
            libc::open(
                c"/proc".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dir_fd < 0 {
            return;
        }
        let mut dirent_buf = [0u8; 4096];
        loop {
            let nread = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    dir_fd,
                    dirent_buf.as_mut_ptr(),
                    dirent_buf.len(),
                )
            };
            if nread <= 0 {
                break;
            }
            let nread = nread as usize;
            let mut offset = 0usize;
            while offset + 20 <= nread {
                let reclen = u16::from_ne_bytes([dirent_buf[offset + 16], dirent_buf[offset + 17]]) as usize;
                if reclen < 20 || offset + reclen > nread {
                    break;
                }
                let name_start = offset + 19;
                let name_slice = &dirent_buf[name_start..offset + reclen];
                let name_len = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                let name = &name_slice[..name_len];
                if let Some(pid) = parse_ascii_pid(name)
                    && pid != self_pid
                    && unsafe { read_proc_ppid(name) } == Some(self_pid)
                {
                    unsafe { kill_pid_and_group(pid, self_pid, parent_pgid) };
                }
                offset += reclen;
            }
        }
        unsafe { libc::close(dir_fd) };
    }

    fn parse_ascii_pid(bytes: &[u8]) -> Option<libc::pid_t> {
        if bytes.is_empty() || bytes.len() > 10 {
            return None;
        }
        let mut val: i32 = 0;
        for &b in bytes {
            if !b.is_ascii_digit() {
                return None;
            }
            val = val.checked_mul(10)?.checked_add((b - b'0') as i32)?;
        }
        (val > 0).then_some(val)
    }

    unsafe fn read_proc_ppid(pid_digits: &[u8]) -> Option<libc::pid_t> {
        let mut path = [0u8; 64];
        let prefix = b"/proc/";
        let suffix = b"/stat\0";
        if prefix.len() + pid_digits.len() + suffix.len() > path.len() {
            return None;
        }
        path[..prefix.len()].copy_from_slice(prefix);
        path[prefix.len()..prefix.len() + pid_digits.len()].copy_from_slice(pid_digits);
        let tail_start = prefix.len() + pid_digits.len();
        path[tail_start..tail_start + suffix.len()].copy_from_slice(suffix);

        let fd = unsafe { libc::open(path.as_ptr() as *const libc::c_char, libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let mut stat_buf = [0u8; 512];
        let n = unsafe { libc::read(fd, stat_buf.as_mut_ptr() as *mut libc::c_void, stat_buf.len()) };
        unsafe { libc::close(fd) };
        if n <= 0 {
            return None;
        }
        parse_stat_ppid(&stat_buf[..n as usize])
    }

    /// Parse the `ppid` field (field 4) from Linux `/proc/<pid>/stat` contents.
    /// Searches backwards for the last `)` so command names containing spaces or nested
    /// parentheses are parsed accurately.
    pub(super) fn parse_stat_ppid(stat: &[u8]) -> Option<libc::pid_t> {
        let rparen = stat.iter().rposition(|&b| b == b')')?;
        let rest = &stat[rparen + 1..];
        let mut i = 0usize;
        // Skip whitespace after `)`.
        while i < rest.len() && rest[i] == b' ' {
            i += 1;
        }
        // Skip single-token state field (e.g. 'S', 'R', 'Z').
        if i >= rest.len() {
            return None;
        }
        while i < rest.len() && rest[i] != b' ' {
            i += 1;
        }
        // Skip whitespace before ppid.
        while i < rest.len() && rest[i] == b' ' {
            i += 1;
        }
        let start = i;
        while i < rest.len() && rest[i].is_ascii_digit() {
            i += 1;
        }
        parse_ascii_pid(&rest[start..i])
    }
}

/// Start `cmd` and leave it running: for programs that open a window and only return
/// when it closes. Waits `grace` to catch an immediate failure; output written in that
/// time is returned. `Ok(None)` exit code means it is still running.
pub async fn launch(mut cmd: Command, grace: Duration, cap: usize) -> Finished {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Output goes to an unlinked file, not a pipe: a pipe would break the program the
    // moment nobody reads it any more.
    let path = std::env::temp_dir().join(format!("omakai-launch-{}-{n}.log", std::process::id()));
    let files = (|| -> std::io::Result<(std::fs::File, std::fs::File, std::fs::File)> {
        let out = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let err = out.try_clone()?;
        let read = std::fs::File::open(&path)?;
        Ok((out, err, read))
    })();
    let _ = std::fs::remove_file(&path);
    let mut log = None;
    match files {
        Ok((out, err, read)) => {
            cmd.stdout(out).stderr(err);
            log = Some(read);
        }
        Err(_) => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    cmd.stdin(Stdio::null()).process_group(0);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = cmd.as_std().get_program().to_string_lossy().into_owned();
            return Finished { outcome: Outcome::NotStarted(format!("could not start {program}: {e}")), output: String::new() };
        }
    };
    let outcome = match tokio::time::timeout(grace, child.wait()).await {
        Ok(Ok(status)) => status.code().map(Outcome::Exited).unwrap_or(Outcome::Signaled),
        Ok(Err(e)) => Outcome::NotStarted(format!("lost track of the process: {e}")),
        Err(_) => Outcome::Launched,
    };
    let output = if let Some(mut log) = log {
        // Bound the snapshot read and run it on a blocking thread so a chatty launched
        // process can neither hang `launch()` nor block a Tokio worker.
        let read_limit = cap.saturating_mul(4).clamp(64 * 1024, 2 * 1024 * 1024);
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek, SeekFrom};
            let mut capture = Capture::new(cap);
            let snapshot_len = log.metadata().map(|m| m.len() as usize).unwrap_or(read_limit).min(read_limit);
            let _ = log.seek(SeekFrom::Start(0));
            let mut remaining = snapshot_len;
            let mut buf = [0u8; 8192];
            while remaining > 0 {
                let want = remaining.min(buf.len());
                match log.read(&mut buf[..want]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        capture.push(&buf[..n]);
                        remaining -= n;
                    }
                }
            }
            capture.render()
        })
        .await
        .unwrap_or_default()
    } else {
        String::new()
    };
    Finished { outcome, output }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_untouched() {
        assert_eq!(cap_output("hello", 100), "hello");
        assert_eq!(cap_output("", 100), "");
    }

    #[test]
    fn long_text_keeps_head_and_tail_and_says_what_was_cut() {
        let text: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        let capped = cap_output(&text, 1000);
        assert!(capped.len() <= 1000, "{}", capped.len());
        assert!(capped.starts_with("line 0\nline 1\n"));
        assert!(capped.ends_with("line 1999\n"));
        let cut: usize = capped
            .split("[... ")
            .nth(1)
            .and_then(|s| s.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("a cut marker with a byte count");
        let kept: usize = capped.split("\n[... ").next().unwrap().len() + capped.split("...]\n").nth(1).unwrap().len();
        // The head loses its trailing newline to the marker line.
        assert!(cut + kept == text.len() || cut + kept + 1 == text.len(), "{cut} + {kept} vs {}", text.len());
    }

    #[test]
    fn capture_in_small_pushes_equals_one_big_push() {
        let text: Vec<u8> = (0..5000u32).flat_map(|i| i.to_string().into_bytes()).collect();
        let mut a = Capture::new(700);
        a.push(&text);
        let mut b = Capture::new(700);
        for chunk in text.chunks(7) {
            b.push(chunk);
        }
        assert_eq!(a.render(), b.render());
    }

    #[test]
    fn never_splits_a_character() {
        let text = "é".repeat(4000);
        let capped = cap_output(&text, 501);
        assert!(!capped.contains('\u{FFFD}'));
        assert!(capped.len() <= 501);
    }

    #[test]
    fn hyprland_signature_comes_from_the_runtime_directory() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env { bin_dirs: Some(vec![]), runtime_dir: Some(dir.path().to_path_buf()), launch_grace: None };
        assert_eq!(env.hyprland_signature(), None);
        let hypr = dir.path().join("hypr");
        std::fs::create_dir_all(hypr.join("stale_111")).unwrap();
        std::fs::create_dir_all(hypr.join("live_222")).unwrap();
        std::fs::write(hypr.join("live_222").join(".socket.sock"), "").unwrap();
        std::fs::write(hypr.join("a-file"), "").unwrap();
        assert_eq!(env.hyprland_signature().as_deref(), Some("live_222"));
    }

    #[tokio::test]
    async fn run_stdout_omits_stderr_on_success_and_keeps_it_on_failure() {
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf '{\"ok\":true}'; printf 'noisy warning' >&2"]);
        let ok = run_stdout(ok_cmd, Duration::from_secs(5), 4096, &CancellationToken::new()).await;
        assert!(ok.success());
        assert_eq!(ok.output, "{\"ok\":true}");

        let mut err_cmd = Command::new("sh");
        err_cmd.args(["-c", "printf 'out'; printf 'boom' >&2; exit 2"]);
        let err = run_stdout(err_cmd, Duration::from_secs(5), 4096, &CancellationToken::new()).await;
        assert!(!err.success());
        assert!(err.output.contains("out") && err.output.contains("boom"), "output was: {}", err.output);
    }

    /// A killed process whose new parent never waits for it stays in the process table, and
    /// `kill(pid, 0)` still finds it. That is the case in a container without an init, where the
    /// release is built.
    fn is_zombie(pid: libc::pid_t) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.trim_start().starts_with('Z')))
            .unwrap_or(false)
    }

    /// A root process cannot be killed, so it outlives a timeout. Stood in for here by a
    /// job in a process group of its own, which the kill does not reach either.
    #[tokio::test]
    async fn a_command_that_outlives_its_stop_keeps_its_output_pipe_only_when_it_may_be_root() {
        for (as_root, survives) in [(true, true), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("finished");
            // `set -m` gives the background job its own process group. It writes after the
            // stop: with the pipe closed that write kills it before it reaches the marker.
            let script = format!("set -m; (sleep 1; echo late; echo late; touch {}) & wait", marker.display());
            let mut cmd = Command::new("bash");
            cmd.args(["-c", &script]);
            let cancel = CancellationToken::new();
            let limit = Duration::from_millis(200);
            let finished = if as_root { run_sudo(cmd, limit, 4096, &cancel).await } else { run(cmd, limit, 4096, &cancel).await };
            assert_eq!(finished.outcome, Outcome::TimedOut(limit));
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while !marker.exists() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(marker.exists(), survives, "may gain privileges: {as_root}");
        }
    }

    #[tokio::test]
    async fn dropping_run_future_kills_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("sleep 30 & echo $! > {}; wait", pid_file.display())]);
        let cancel = CancellationToken::new();
        {
            let fut = run(cmd, Duration::from_secs(30), 4096, &cancel);
            tokio::pin!(fut);
            // Poll `fut` until the shell has written its grandchild pid, then drop `fut`.
            let wait_pid = async {
                loop {
                    if std::fs::read_to_string(&pid_file).ok().is_some_and(|s| !s.trim().is_empty()) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                _ = &mut fut => panic!("run() exited unexpectedly before grandchild pid was written"),
                _ = tokio::time::timeout(Duration::from_secs(5), wait_pid) => {}
            }
        }
        let pid_text = std::fs::read_to_string(&pid_file).expect("grandchild pid written");
        let pid: libc::pid_t = pid_text.trim().parse().expect("valid pid");
        // Give the kernel a short moment to reap the SIGKILLed process group.
        let mut dead = false;
        for _ in 0..20 {
            // SAFETY: kill(pid, 0) checks process existence without sending a signal.
            if unsafe { libc::kill(pid, 0) } != 0 || is_zombie(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(dead, "grandchild pid {pid} survived dropping run()");
    }

    #[test]
    fn bash_command_uses_nonlogin_flags_removes_bash_env_and_keeps_usable_path() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::default();
        let sandbox = omakai_core::config::SandboxConfig::default();
        let cmd = bash_command(&env, &sandbox, "echo hi", Some(dir.path())).unwrap();
        let std_cmd = cmd.as_std();
        let args: Vec<String> = std_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["--noprofile", "--norc", "-c", "echo hi"]);
        assert!(!args.iter().any(|a| a == "-lc"), "must not use login shell: {args:?}");

        let envs: Vec<(String, Option<String>)> = std_cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
            .collect();
        assert!(envs.iter().any(|(k, v)| k == "BASH_ENV" && v.is_none()), "BASH_ENV must be removed: {envs:?}");
        let path = envs
            .iter()
            .find_map(|(k, v)| (k == "PATH").then_some(v.as_deref()).flatten())
            .expect("PATH must be explicitly set");
        let parts: Vec<PathBuf> = std::env::split_paths(path).collect();
        assert!(parts.contains(&PathBuf::from("/usr/bin")), "PATH missing /usr/bin: {path}");
        assert!(parts.contains(&PathBuf::from("/bin")), "PATH missing /bin: {path}");
    }

    #[cfg(unix)]
    #[test]
    fn bash_command_with_sandbox_wraps_nonlogin_bash_in_bwrap() {
        let dir = tempfile::tempdir().unwrap();
        let fake_bwrap = dir.path().join("fake-bwrap");
        omakai_testkit::write_executable(&fake_bwrap, "#!/bin/sh\nexit 0\n");

        let env = Env::default();
        let mut sandbox = omakai_core::config::SandboxConfig {
            shell: true,
            bwrap_binary: Some(fake_bwrap.clone()),
            ..Default::default()
        };

        let cmd = bash_command(&env, &sandbox, "echo boxed", Some(dir.path())).unwrap();
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), fake_bwrap.as_os_str());
        let args: Vec<String> = std_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.iter().any(|a| a == "--die-with-parent"), "{args:?}");
        assert!(args.iter().any(|a| a == "--unshare-pid"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--unshare-net"), "network stays on by default: {args:?}");
        let sep = args.iter().position(|a| a == "--").expect("bwrap separator `--`");
        assert_eq!(&args[sep + 2..], ["--noprofile", "--norc", "-c", "echo boxed"]);
        assert!(
            std_cmd.get_envs().any(|(k, v)| k == "BASH_ENV" && v.is_none()),
            "BASH_ENV must be removed even when sandboxed"
        );

        sandbox.unshare_net = true;
        let cmd_no_net = bash_command(&env, &sandbox, "echo offline", Some(dir.path())).unwrap();
        let args_no_net: Vec<String> = cmd_no_net.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args_no_net.iter().any(|a| a == "--unshare-net"), "{args_no_net:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_stat_ppid_handles_spaces_and_nested_parentheses() {
        assert_eq!(linux_subreaper::parse_stat_ppid(b"1234 (sleep) S 42 1234 1234"), Some(42));
        assert_eq!(
            linux_subreaper::parse_stat_ppid(b"5678 (foo (bar) baz) Z 9001 5678 5678"),
            Some(9001)
        );
        assert_eq!(linux_subreaper::parse_stat_ppid(b"malformed"), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn subreaper_kills_setsid_grandchild_on_timeout_and_does_not_mark_parent() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("detached.pid");
        // Double-fork inside `setsid` so the grandchild has its own session, its own process
        // group, and an already-exited intermediate parent (forcing reparenting to our
        // supervisor subreaper rather than PID 1).
        let script = format!(
            "(setsid sh -c 'echo $$ > \"{}\"; exec sleep 30' </dev/null >/dev/null 2>&1 &); sleep 30",
            pid_file.display()
        );
        let mut cmd = Command::new("bash");
        cmd.args(["--noprofile", "--norc", "-c", &script]);

        let cancel = CancellationToken::new();
        let limit = Duration::from_millis(500);
        let finished = run(cmd, limit, 4096, &cancel).await;
        assert_eq!(finished.outcome, Outcome::TimedOut(limit));

        let pid_text = std::fs::read_to_string(&pid_file).expect("detached grandchild pid written");
        let pid: libc::pid_t = pid_text.trim().parse().expect("valid pid");
        let mut dead = false;
        for _ in 0..40 {
            // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
            if unsafe { libc::kill(pid, 0) } != 0 || is_zombie(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(dead, "setsid grandchild pid {pid} survived timeout");

        // Ensure `PR_SET_CHILD_SUBREAPER` was NOT set on the test runner / daemon process itself.
        let mut is_subreaper: libc::c_int = -1;
        // SAFETY: `PR_GET_CHILD_SUBREAPER` writes a c_int into the provided pointer.
        let rc = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut is_subreaper as *mut libc::c_int, 0, 0, 0) };
        assert_eq!(rc, 0);
        assert_eq!(is_subreaper, 0, "parent process must never be marked as a subreaper");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn subreaper_kills_setsid_grandchild_on_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("cancel-detached.pid");
        let script = format!(
            "(setsid sh -c 'echo $$ > \"{}\"; exec sleep 30' </dev/null >/dev/null 2>&1 &); sleep 30",
            pid_file.display()
        );
        let mut cmd = Command::new("bash");
        cmd.args(["--noprofile", "--norc", "-c", &script]);

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let pid_file_wait = pid_file.clone();
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if std::fs::read_to_string(&pid_file_wait).ok().is_some_and(|s| !s.trim().is_empty()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            trigger.cancel();
        });

        let finished = run(cmd, Duration::from_secs(30), 4096, &cancel).await;
        assert_eq!(finished.outcome, Outcome::Cancelled);

        let pid_text = std::fs::read_to_string(&pid_file).expect("detached grandchild pid written");
        let pid: libc::pid_t = pid_text.trim().parse().expect("valid pid");
        let mut dead = false;
        for _ in 0..40 {
            // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
            if unsafe { libc::kill(pid, 0) } != 0 || is_zombie(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(dead, "setsid grandchild pid {pid} survived cancellation");
    }
}
