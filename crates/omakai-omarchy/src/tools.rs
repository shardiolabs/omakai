//! The three fixed tools: `omarchy`, `hyprctl`, `shell`.

use crate::catalog::{Catalog, CommandEntry};
use crate::policy::{self, Verdict};
use crate::run::{self, Env};
use crate::words;
use async_trait::async_trait;
use omakai_core::{Risk, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// How long one command may run before it is stopped.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

fn decision(verdict: Verdict, summary: String) -> RiskDecision {
    RiskDecision { risk: verdict.risk, summary, reason: verdict.reason }
}

/// The string argument `key`, or a message the model can act on.
fn string_arg<'a>(args: &'a Value, key: &str, example: &str) -> Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(format!("`{key}` must be a string, e.g. {{\"{key}\": \"{example}\"}}")),
        None => Err(format!("missing `{key}`. Call this tool with {{\"{key}\": \"{example}\"}}")),
    }
}

fn cwd_of(ctx: &ToolCtx) -> Option<&std::path::Path> {
    ctx.cwd.is_dir().then_some(ctx.cwd.as_path())
}

fn finish(finished: run::Finished) -> ToolOutput {
    let (content, is_error) = finished.into_text();
    ToolOutput { content, is_error }
}

// ---------------------------------------------------------------------------------------
// omarchy
// ---------------------------------------------------------------------------------------

/// Routes whose arguments are a command to run.
struct Wrapper {
    route: &'static str,
    /// The command runs in a terminal window the user sees (and can type a password in).
    visible_terminal: bool,
    /// Leading arguments that are not part of the command (`launch or focus <pattern>`).
    skip: usize,
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper { route: "launch floating terminal with presentation", visible_terminal: true, skip: 0 },
    Wrapper { route: "launch tui", visible_terminal: true, skip: 0 },
    Wrapper { route: "launch or focus tui", visible_terminal: true, skip: 0 },
    Wrapper { route: "launch terminal", visible_terminal: true, skip: 0 },
    Wrapper { route: "launch or focus", visible_terminal: false, skip: 1 },
];

fn bare_route(entry: &CommandEntry) -> &str {
    entry.route.strip_prefix("omarchy ").unwrap_or(&entry.route)
}

fn stricter(a: Verdict, b: Verdict) -> Verdict {
    // On a tie the later, more specific reason wins.
    if b.risk >= a.risk { b } else { a }
}

/// The tier of running `entry` with `args`: the route's own tier, raised by what the
/// arguments would run.
fn run_verdict(catalog: &Catalog, entry: &CommandEntry, args: &[String], depth: usize) -> Verdict {
    let verdict = entry.risk();
    if verdict.risk == Risk::Deny {
        return verdict;
    }
    match WRAPPERS.iter().find(|w| w.route == bare_route(entry)) {
        Some(wrapper) => stricter(verdict, inner_verdict(catalog, wrapper, args, depth)),
        // Other commands may still run what an argument says (`notification send --exec
        // <program>`, `restart app <name>`, `tui install ...`): screen both shell rules
        // and any denied Omarchy commands hidden inside the arguments.
        None => {
            let line = args.join(" ");
            if let Some(why) = policy::shell_deny_reason(&line) {
                return Verdict { risk: Risk::Deny, reason: format!("blocked: {why}") };
            }
            if let Some(inner) = screen_omarchy_commands(catalog, &line, false, depth) {
                return stricter(verdict, inner);
            }
            verdict
        }
    }
}

/// Classify the command a wrapper route would run. Never below `Ask`.
fn inner_verdict(catalog: &Catalog, wrapper: &Wrapper, args: &[String], depth: usize) -> Verdict {
    let ask = Verdict { risk: Risk::Ask, reason: "it runs a command in a new window".into() };
    // Options of the wrapper itself come first (`--app-id=...`, `--pid=...`, `--`).
    let inner: Vec<&String> = args.iter().skip(wrapper.skip).skip_while(|a| a.starts_with('-')).collect();
    if inner.is_empty() {
        return ask;
    }
    // One argument is a whole command line; several are a program and its arguments.
    let line = if inner.len() == 1 {
        inner[0].clone()
    } else {
        words::join(&inner.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    };
    if let Some(why) = policy::shell_deny_reason(&line) {
        return Verdict { risk: Risk::Deny, reason: format!("blocked: {why}") };
    }
    match screen_omarchy_commands(catalog, &line, wrapper.visible_terminal, depth) {
        Some(v) => stricter(ask, v),
        None => ask,
    }
}

/// Inspect every shell segment in `line` for embedded `omarchy` / `omarchy-*` routes,
/// skipping inline env assignments (`X=/omarchy`) and checking every occurrence.
fn screen_omarchy_commands(catalog: &Catalog, line: &str, visible_terminal: bool, depth: usize) -> Option<Verdict> {
    let mut worst: Option<Verdict> = None;
    for command in policy::shell_commands(line) {
        for (at, word) in command.iter().enumerate() {
            // Skip inline environment variable assignments such as `X=/omarchy`.
            if word.contains('=') && !word.starts_with(['-', '/']) {
                continue;
            }
            let name = word.rsplit('/').next().unwrap_or(word);
            if name != "omarchy" && !name.starts_with("omarchy-") {
                continue;
            }
            let mut route: Vec<String> = command[at..].to_vec();
            if name == "omarchy" {
                route.remove(0);
            } else {
                route[0] = name.to_string();
            }
            let Some((inner_entry, used)) = catalog.resolve(&route) else { continue };
            let own = if visible_terminal { inner_entry.risk_in_terminal() } else { inner_entry.risk() };
            if own.risk == Risk::Deny {
                return Some(Verdict {
                    risk: Risk::Deny,
                    reason: format!("{} inside the command is {}", inner_entry.route, own.reason),
                });
            }
            worst = Some(match worst {
                Some(prev) => stricter(prev, own),
                None => own,
            });
            // A wrapper inside a wrapper: look one level further, but not forever.
            if let Some(nested) = WRAPPERS.iter().find(|w| w.route == bare_route(inner_entry)) {
                if depth >= 3 {
                    return Some(Verdict { risk: Risk::Deny, reason: "blocked: too many nested launch commands".into() });
                }
                let nested_v = inner_verdict(catalog, nested, &route[used..], depth + 1);
                if nested_v.risk == Risk::Deny {
                    return Some(nested_v);
                }
                worst = Some(match worst {
                    Some(prev) => stricter(prev, nested_v),
                    None => nested_v,
                });
            }
        }
    }
    worst
}

/// `~` and `~/x` become the home directory: the command does not go through a shell.
fn expand_tilde(arg: &str) -> String {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return arg.to_string();
    };
    let home = home.to_string_lossy();
    if arg == "~" {
        home.into_owned()
    } else if let Some(rest) = arg.strip_prefix("~/") {
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else {
        arg.to_string()
    }
}

pub struct OmarchyTool {
    /// `Err` holds why the catalog could not be loaded (Omarchy not installed).
    catalog: Result<Arc<Catalog>, String>,
    env: Arc<Env>,
    cap: usize,
    timeout: Duration,
}

/// What one `command` string turns out to be.
enum Plan<'a> {
    /// `help <words>`.
    Help(Vec<String>),
    /// `<route> --help`: answered from the catalog; the binary is never run, because
    /// only the `omarchy` dispatcher understands `--help`, not every script.
    Describe(&'a CommandEntry),
    Run { entry: &'a CommandEntry, args: Vec<String>, verdict: Verdict },
}

impl OmarchyTool {
    pub(crate) fn new(catalog: Result<Arc<Catalog>, String>, env: Arc<Env>, cap: usize) -> Self {
        Self { catalog, env, cap, timeout: COMMAND_TIMEOUT }
    }

    fn plan(&self, command: &str) -> Result<Plan<'_>, String> {
        let catalog = self.catalog.as_ref().map_err(|why| {
            format!("The omarchy tool is unavailable: {why}. Use the shell tool instead, or tell the user Omarchy is not installed.")
        })?;
        let mut tokens = words::split(command).map_err(|e| format!("cannot read the command: {e}"))?;
        if tokens.first().is_some_and(|t| t == "omarchy") {
            tokens.remove(0);
        }
        match tokens.first().map(String::as_str) {
            None => return Err("empty command. Try {\"command\": \"help theme\"} to find commands.".into()),
            Some("help" | "--help" | "-h" | "commands") => return Ok(Plan::Help(tokens[1..].to_vec())),
            Some(_) => {}
        }
        let Some((entry, used)) = catalog.resolve(&tokens) else {
            let mut text = format!("Unknown Omarchy command: omarchy {}", words::join(&tokens));
            let close = catalog.closest(&tokens, 5);
            if close.is_empty() {
                text.push_str("\nFind commands with {\"command\": \"help <words>\"}.");
            } else {
                text.push_str("\nClosest commands:");
                for entry in close {
                    text.push_str(&format!("\n  {} {}", entry.route, entry.args));
                    text.truncate(text.trim_end().len());
                }
                text.push_str("\nSearch with {\"command\": \"help <words>\"}.");
            }
            return Err(text);
        };
        let args = tokens[used..].to_vec();
        let is_wrapper = WRAPPERS.iter().any(|w| w.route == bare_route(entry));
        if (!is_wrapper && args.iter().any(|a| a == "--help" || a == "-h"))
            || (is_wrapper && args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h"))
        {
            return Ok(Plan::Describe(entry));
        }
        let verdict = run_verdict(catalog, entry, &args, 0);
        Ok(Plan::Run { entry, args, verdict })
    }

    fn summary(entry: &CommandEntry, args: &[String]) -> String {
        if args.is_empty() { entry.route.clone() } else { format!("{} {}", entry.route, words::join(args)) }
    }
}

#[async_trait]
impl Tool for OmarchyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "omarchy".into(),
            description: "Run one Omarchy command to read or change this desktop. Omarchy has about 480 commands: \
                          themes, fonts, installing and removing apps, displays, audio, wifi, bluetooth, hardware, \
                          power, screenshots and recordings, updates, toggles, setup. `command` is the text after \
                          `omarchy`, e.g. `theme set nord`. Search them with `help <one or two words>`, e.g. \
                          `help bluetooth`, `help screenshot`: do this before reaching for a generic Linux command. \
                          Commands that change things ask the user; some are blocked."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The command without the leading `omarchy`, e.g. `theme current` or `help screenshot`."
                    }
                },
                "required": ["command"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let command = match string_arg(args, "command", "help theme") {
            Ok(command) => command,
            // Nothing will run: `call` returns the same message.
            Err(_) => return RiskDecision::read_only("omarchy (invalid arguments)"),
        };
        match self.plan(command) {
            Ok(Plan::Help(_)) | Ok(Plan::Describe(_)) | Err(_) => RiskDecision::read_only(format!("omarchy {command}")),
            Ok(Plan::Run { entry, args, verdict }) => decision(verdict, Self::summary(entry, &args)),
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match string_arg(&args, "command", "help theme") {
            Ok(command) => command,
            Err(e) => return ToolOutput::error(e),
        };
        let (entry, args) = match self.plan(command) {
            Err(e) => return ToolOutput::error(e),
            Ok(Plan::Help(words)) => {
                return match &self.catalog {
                    Ok(catalog) => ToolOutput::ok(run::cap_output(&catalog.help(&words), self.cap)),
                    Err(e) => ToolOutput::error(e.clone()),
                };
            }
            Ok(Plan::Describe(entry)) => {
                return match &self.catalog {
                    Ok(catalog) => ToolOutput::ok(catalog.describe(entry)),
                    Err(e) => ToolOutput::error(e.clone()),
                };
            }
            // The agent loop checks `risk` first; this is the second lock on the same door.
            Ok(Plan::Run { entry, args, verdict }) if verdict.risk == Risk::Deny => {
                return ToolOutput::error(format!("{} was not run: {}", Self::summary(entry, &args), verdict.reason));
            }
            Ok(Plan::Run { entry, args, .. }) => (entry, args),
        };
        let Some(binary) = self.env.find(&entry.binary) else {
            return ToolOutput::error(format!(
                "{} is listed by Omarchy but {} is not installed on this machine.",
                entry.route, entry.binary
            ));
        };
        let mut cmd = self.env.command(&binary);
        cmd.args(args.iter().map(|a| expand_tilde(a)));
        if let Some(cwd) = cwd_of(ctx) {
            cmd.current_dir(cwd);
        }
        // `launch ...` commands can stay alive as long as the window they open.
        if bare_route(entry) == "launch" || bare_route(entry).starts_with("launch ") {
            return finish(run::launch(cmd, self.env.launch_grace(), self.cap).await);
        }
        finish(run::run(cmd, self.timeout, self.cap, &ctx.cancel).await)
    }
}

// ---------------------------------------------------------------------------------------
// hyprctl
// ---------------------------------------------------------------------------------------

pub struct HyprctlTool {
    env: Arc<Env>,
    cap: usize,
}

impl HyprctlTool {
    pub(crate) fn new(env: Arc<Env>, cap: usize) -> Self {
        Self { env, cap }
    }
}

#[async_trait]
impl Tool for HyprctlTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hyprctl".into(),
            description: "Query or control the Hyprland window manager: windows, workspaces, monitors. \
                          `args` is what follows `hyprctl`, e.g. `-j clients`, `-j activewindow`, `-j monitors`, \
                          or `dispatch 'hl.dsp.focus({ workspace = \"3\" })'`. Queries run freely; changes ask the user. \
                          To start a program use the shell tool."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "args": {
                        "type": "string",
                        "description": "The arguments without the leading `hyprctl`, e.g. `-j clients`."
                    }
                },
                "required": ["args"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let Ok(text) = string_arg(args, "args", "-j clients") else {
            return RiskDecision::read_only("hyprctl (invalid arguments)");
        };
        let summary = format!("hyprctl {text}");
        match words::split(text) {
            Ok(mut tokens) => {
                if tokens.first().is_some_and(|t| t == "hyprctl") {
                    tokens.remove(0);
                }
                decision(policy::hyprctl_risk(&tokens), summary)
            }
            // Nothing will run: `call` reports the quoting problem.
            Err(_) => RiskDecision::read_only(summary),
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let text = match string_arg(&args, "args", "-j clients") {
            Ok(text) => text,
            Err(e) => return ToolOutput::error(e),
        };
        let mut tokens = match words::split(text) {
            Ok(tokens) => tokens,
            Err(e) => return ToolOutput::error(format!("cannot read the arguments: {e}")),
        };
        if tokens.first().is_some_and(|t| t == "hyprctl") {
            tokens.remove(0);
        }
        let verdict = policy::hyprctl_risk(&tokens);
        if verdict.risk == Risk::Deny {
            return ToolOutput::error(format!("hyprctl {text} was not run: {}", verdict.reason));
        }
        let Some(binary) = self.env.find("hyprctl") else {
            return ToolOutput::error("hyprctl is not installed: this machine does not run Hyprland.");
        };
        if self.env.hyprland_signature().is_none() {
            return ToolOutput::error(
                "Hyprland is not running for this user (no instance in $XDG_RUNTIME_DIR/hypr). \
                 Window and workspace commands need a running desktop session.",
            );
        }
        let mut cmd = self.env.command(&binary);
        cmd.args(&tokens);
        finish(run::run(cmd, Duration::from_secs(10), self.cap, &ctx.cancel).await)
    }
}

// ---------------------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------------------

pub struct ShellTool {
    env: Arc<Env>,
    cap: usize,
    timeout: Duration,
}

impl ShellTool {
    pub(crate) fn new(env: Arc<Env>, cap: usize) -> Self {
        Self { env, cap, timeout: COMMAND_TIMEOUT }
    }

    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a bash command on the user's computer and return its output. Use it for files, git, \
                          system information and anything the other tools do not cover. For this desktop's settings, \
                          hardware, network, sound or apps, search the omarchy tool first (`help <word>`): there is \
                          usually a command, and `omarchy help` does not exist in the shell. Every command is shown \
                          to the user for approval first. No sudo. Stops after 60 seconds."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The bash command line, e.g. `ls -la ~/Downloads`." }
                },
                "required": ["command"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match string_arg(args, "command", "ls -la") {
            Ok(command) => decision(policy::shell_risk(command), command.to_string()),
            // Still Ask: the shell tool is never below it. `call` returns the error.
            Err(_) => RiskDecision::ask("shell (invalid arguments)", "the arguments could not be read"),
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match string_arg(&args, "command", "ls -la") {
            Ok(command) => command,
            Err(e) => return ToolOutput::error(e),
        };
        if command.trim().is_empty() {
            return ToolOutput::error("empty command. Pass the bash command line in `command`.");
        }
        let verdict = policy::shell_risk(command);
        if verdict.risk == Risk::Deny {
            return ToolOutput::error(format!("The command was not run: {}", verdict.reason));
        }
        let bash = self.env.find("bash").unwrap_or_else(|| "/bin/bash".into());
        let mut cmd = self.env.command(&bash);
        cmd.arg("-lc").arg(command);
        if let Some(cwd) = cwd_of(ctx) {
            cmd.current_dir(cwd);
        }
        finish(run::run(cmd, self.timeout, self.cap, &ctx.cancel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn shell_stops_a_command_at_the_timeout() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000).with_timeout(Duration::from_secs(3));
        let ctx = ToolCtx { session: "s".into(), cwd: std::env::temp_dir(), cancel: CancellationToken::new() };
        let started = std::time::Instant::now();
        let out = tool.call(json!({"command": "echo before; sleep 30; echo finished"}), &ctx).await;
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(out.is_error);
        assert!(out.content.contains("before") && !out.content.contains("finished"), "{}", out.content);
        assert!(out.content.contains("[stopped: still running after"), "{}", out.content);
    }

    #[test]
    fn tilde_expansion() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_tilde("~/Pictures/a.png"), format!("{}/Pictures/a.png", home.trim_end_matches('/')));
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("a~/b"), "a~/b");
        assert_eq!(expand_tilde("~user/x"), "~user/x");
        assert_eq!(expand_tilde("--file=~/x"), "--file=~/x");
    }
}
