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

fn should_bind_cwd_rw(dir: &Path, masks: &[PathBuf]) -> bool {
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

fn sensitive_sandbox_masks() -> Vec<PathBuf> {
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
/// On Linux, sets `PR_SET_NO_NEW_PRIVS` so background tool calls cannot escalate via setuid.
pub async fn run(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, true, false).await
}

/// Like [`run`], for `sudo` and nothing else: the child may gain privileges, which every
/// other command started here is barred from. A root process cannot be killed from here,
/// so after a timeout or a stop this returns without waiting for it to end.
pub async fn run_sudo(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, true, true).await
}

/// Like [`run`], but captures only stdout on success (stderr is kept only when the
/// process fails) so stderr warnings cannot corrupt machine-parsed JSON output.
pub async fn run_stdout(cmd: Command, timeout: Duration, cap: usize, cancel: &CancellationToken) -> Finished {
    run_inner(cmd, timeout, cap, cancel, false, false).await
}

async fn run_inner(
    mut cmd: Command,
    timeout: Duration,
    cap: usize,
    cancel: &CancellationToken,
    merge_stderr: bool,
    may_gain_privileges: bool,
) -> Finished {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
    #[cfg(target_os = "linux")]
    if !may_gain_privileges {
        // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` is async-signal-safe and takes no pointers.
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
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
}
