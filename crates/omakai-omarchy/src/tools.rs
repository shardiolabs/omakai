//! The three fixed tools: `omarchy`, `hyprctl`, `shell`.

use crate::catalog::{Catalog, CommandEntry};
use crate::policy::{self, Verdict};
use crate::run::{self, Env};
use crate::words;
use async_trait::async_trait;
use omakai_core::config::{SandboxConfig, SudoConfig};
use omakai_core::{Risk, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long one command may run before it is stopped.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

fn decision(verdict: Verdict, summary: String) -> RiskDecision {
    RiskDecision {
        risk: verdict.risk,
        summary,
        reason: verdict.reason,
        always_ask: verdict.always_ask,
        site: None,
        auto_judgeable: verdict.auto_judgeable && !verdict.always_ask,
    }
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
    ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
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
    // On a tie the later, more specific reason wins, `always_ask` stays sticky, and
    // `auto_judgeable` stays true only if both allow it.
    if b.risk > a.risk {
        b
    } else if a.risk > b.risk {
        a
    } else {
        let always_ask = a.always_ask || b.always_ask;
        Verdict {
            always_ask,
            auto_judgeable: !always_ask && a.auto_judgeable && b.auto_judgeable,
            ..b
        }
    }
}

/// The tier of running `entry` with `args`: the route's own tier, raised by what the
/// arguments would run.
///
/// `all_root` is `[sudo] all`: this user's `sudo` asks for no password, and what a launch
/// starts is outside the limits put on the shell tool. A line that hides the word, or a
/// script that calls it, would then run as root, so a launch is never for `auto` mode
/// there and its line is read the way a root line is.
/// Pure UI/URL navigation routes that may mention `"omakai"` as a plain app/menu label or
/// `http(s)://` URL without running `omakai` CLI or touching Omakai's config/state files.
/// All other `omarchy` routes fail closed and treat any `names_omakai` argument as `always_ask`.
const BENIGN_UI_ROUTES: &[&str] = &[
    "menu",
    "hyprland focus app",
    "launch browser",
    "launch webapp",
];

fn is_http_url(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    let has_scheme = lower.starts_with("http://") || lower.starts_with("https://");
    has_scheme
        && !arg.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\'' | '"' | '\\' | '`' | '$' | ';' | '|' | '&' | '<' | '>' | '(' | ')')
        })
}

/// True only when `route` is a pure UI/URL route and every argument is a safe label or
/// validated `http(s)://` URL (never a flag, local path, tilde path, or shell metachar).
fn is_benign_ui_call(route: &str, args: &[String]) -> bool {
    if !BENIGN_UI_ROUTES.contains(&route) {
        return false;
    }
    if args.iter().any(|a| a.starts_with('-')) {
        return false;
    }
    match route {
        "menu" | "hyprland focus app" => args.iter().all(|a| !a.contains(['/', '~', '$', '\\'])),
        "launch browser" | "launch webapp" => args.len() <= 1 && args.iter().all(|a| is_http_url(a)),
        _ => false,
    }
}

fn is_plain_app_id(val: &str) -> bool {
    !val.is_empty() && val.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_ascii_digits(val: &str) -> bool {
    !val.is_empty() && val.chars().all(|c| c.is_ascii_digit())
}

/// Strip only the wrapper's own documented leading options (`--app-id=...` on TUI wrappers,
/// `--pid=...` on `launch terminal`, and at most one `--`), never unknown flags such as
/// Ghostty's `--command=...` which can execute commands directly.
///
/// For `launch or focus`, upstream `omarchy-launch-or-focus` falls back to running `$1`
/// (`LAUNCH_COMMAND="${2:-"uwsm-app -- $WINDOW_PATTERN"}"`) whenever `$2` is omitted or
/// empty, so `args[0]` is skipped only when a non-empty `$2` is present AND `args[0]` is a
/// plain window/app pattern.
fn strip_wrapper_flags<'a>(wrapper: &Wrapper, args: &'a [String]) -> Vec<&'a String> {
    let mut i = if wrapper.route == "launch or focus" {
        if args.get(1).is_some_and(|s| !s.trim().is_empty())
            && args.first().is_some_and(|p| is_plain_app_id(p))
        {
            1
        } else {
            0
        }
    } else {
        wrapper.skip.min(args.len())
    };
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        let accepts_app_id = matches!(wrapper.route, "launch tui" | "launch or focus tui");
        let accepts_pid = wrapper.route == "launch terminal";
        if accepts_app_id {
            if let Some(val) = arg.strip_prefix("--app-id=")
                && is_plain_app_id(val)
            {
                i += 1;
                continue;
            }
            if arg == "--app-id" && args.get(i + 1).is_some_and(|v| is_plain_app_id(v)) {
                i += 2;
                continue;
            }
        }
        if accepts_pid {
            if let Some(val) = arg.strip_prefix("--pid=")
                && is_ascii_digits(val)
            {
                i += 1;
                continue;
            }
            if arg == "--pid" && args.get(i + 1).is_some_and(|v| is_ascii_digits(v)) {
                i += 2;
                continue;
            }
        }
        break;
    }
    args[i..].iter().collect()
}

fn run_verdict(catalog: &Catalog, entry: &CommandEntry, args: &[String], depth: usize, all_root: bool) -> Verdict {
    let verdict = entry.risk();
    if verdict.risk == Risk::Deny {
        return verdict;
    }
    let route = bare_route(entry);
    let joined = args.join(" ");
    // Every argument list gets shell screening (including wrapper flags like `--command=...`).
    if let Some(why) = screened(&joined, all_root) {
        return Verdict { risk: Risk::Deny, reason: format!("blocked: {why}"), auto_judgeable: false, always_ask: false };
    }
    match WRAPPERS.iter().find(|w| w.route == route) {
        Some(wrapper) => {
            let verdict = stricter(verdict, inner_verdict(catalog, wrapper, args, depth, all_root));
            if all_root { verdict.without_auto() } else { verdict }
        }
        // Fail closed: every non-wrapper route enforces `always_ask_reason` and
        // `kept_for_the_person`, except the small explicit allowlist of pure UI/URL
        // routes with validated non-path, non-flag arguments (such as `omarchy menu apps omakai`).
        None => {
            if is_benign_ui_call(route, args) {
                let verdict = if let Some(why) = policy::always_ask_desktop_reason(&joined) {
                    stricter(verdict, Verdict::ask_always(why))
                } else {
                    verdict
                };
                if verdict.risk == Risk::Ask && policy::never_auto_non_omakai_reason(&joined).is_some() {
                    verdict.without_auto()
                } else {
                    verdict
                }
            } else {
                let verdict = if let Some(why) = policy::always_ask_reason(&joined) {
                    stricter(verdict, Verdict::ask_always(why))
                } else {
                    verdict
                };
                kept_for_the_person(verdict, &joined)
            }
        }
    }
}

/// The shell screening of a command line in an argument, and on a machine with
/// `[sudo] all` the screening of a line that can reach root as well.
fn screened(line: &str, all_root: bool) -> Option<String> {
    policy::shell_deny_reason(line).or_else(|| if all_root { policy::window_deny_reason(line) } else { None })
}

/// What the shell tool keeps from `auto` mode is kept from it here too: a command line in
/// an argument (a launch, an `--exec`) must not be a way around it.
fn kept_for_the_person(verdict: Verdict, text: &str) -> Verdict {
    if verdict.risk == Risk::Ask && policy::never_auto_reason(text).is_some() { verdict.without_auto() } else { verdict }
}

/// Classify the command a wrapper route would run. Never below `Ask`.
fn inner_verdict(catalog: &Catalog, wrapper: &Wrapper, args: &[String], depth: usize, all_root: bool) -> Verdict {
    let ask = Verdict { risk: Risk::Ask, reason: "it runs a command in a new window".into(), auto_judgeable: true, always_ask: false };
    let inner = strip_wrapper_flags(wrapper, args);
    if inner.is_empty() {
        return ask;
    }
    // One argument is a whole command line; several are a program and its arguments.
    let line = if inner.len() == 1 {
        inner[0].clone()
    } else {
        words::join(&inner.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    };
    if let Some(why) = screened(&line, all_root) {
        return Verdict { risk: Risk::Deny, reason: format!("blocked: {why}"), auto_judgeable: false, always_ask: false };
    }
    let mut verdict = ask;
    if let Some(why) = policy::always_ask_reason(&line) {
        verdict = stricter(verdict, Verdict::ask_always(why));
    }
    verdict = kept_for_the_person(verdict, &line);
    for command in policy::plain_shell_commands(&line) {
        // Inspect every normalized word position so `omarchy` / `omarchy-*` hidden inside
        // `--command=omarchy ...` or `bash -c'omarchy ...'` is still resolved against the catalog.
        for (at, raw) in command.iter().enumerate() {
            let token = raw.rsplit('=').next().unwrap_or(raw.as_str());
            let cand = policy::strip_attached_c_flag(token).unwrap_or(token);
            let name = cand.rsplit('/').next().unwrap_or(cand);
            if name != "omarchy" && !name.starts_with("omarchy-") {
                continue;
            }
            let route: Vec<String> = if name == "omarchy" {
                command[at + 1..].to_vec()
            } else {
                std::iter::once(name.to_string()).chain(command[at + 1..].iter().cloned()).collect()
            };
            // Evaluate both the raw route and, for `omarchy`, the hyphen-split form
            // (`omarchy agent account-copy`, `omarchy toggle hybrid-gpu`) so a shorter
            // 1-word prefix route (`omarchy agent`, `omarchy toggle`) never shadows a
            // stricter multi-word subcommand.
            let mut candidates: Vec<(Vec<String>, &CommandEntry, usize)> = Vec::new();
            if let Some((entry, used)) = catalog.resolve(&route) {
                candidates.push((route.clone(), entry, used));
            }
            if name == "omarchy" {
                let expanded: Vec<String> = route
                    .iter()
                    .flat_map(|w| {
                        if w.starts_with('-') {
                            vec![w.clone()]
                        } else {
                            w.split('-').filter(|p| !p.is_empty()).map(str::to_string).collect()
                        }
                    })
                    .collect();
                if expanded != route
                    && let Some((entry, used)) = catalog.resolve(&expanded)
                    && candidates.first().is_none_or(|(_, first, _)| first.route != entry.route)
                {
                    candidates.push((expanded, entry, used));
                }
            }
            for (resolved_route, inner_entry, used) in candidates {
                let own = if wrapper.visible_terminal { inner_entry.risk_in_terminal() } else { inner_entry.risk() };
                if own.risk == Risk::Deny {
                    return Verdict {
                        risk: Risk::Deny,
                        reason: format!("{} inside the window is {}", inner_entry.route, own.reason),
                        auto_judgeable: false,
                        always_ask: false,
                    };
                }
                verdict = stricter(verdict, own);
                // A wrapper inside a wrapper: look one level further, but not forever.
                if let Some(nested) = WRAPPERS.iter().find(|w| w.route == bare_route(inner_entry)) {
                    if depth >= 3 {
                        return Verdict {
                            risk: Risk::Deny,
                            reason: "blocked: too many nested launch commands".into(),
                            auto_judgeable: false,
                            always_ask: false,
                        };
                    }
                    verdict = stricter(verdict, inner_verdict(catalog, nested, &resolved_route[used..], depth + 1, all_root));
                }
            }
        }
    }
    verdict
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
    sudo: SudoConfig,
}

/// What one `command` string turns out to be.
enum Plan<'a> {
    /// `help <words>`.
    Help(Vec<String>),
    /// `<route> --help`: answered from the catalog; the binary is never run, because
    /// only the `omarchy` dispatcher understands `--help`, not every script.
    Describe(&'a CommandEntry),
    /// `root`: the command needs sudo, and runs because its owner turned on `[sudo] all`.
    Run { entry: &'a CommandEntry, args: Vec<String>, verdict: Verdict, root: bool },
}

impl OmarchyTool {
    pub(crate) fn new(catalog: Result<Arc<Catalog>, String>, env: Arc<Env>, cap: usize, sudo: SudoConfig) -> Self {
        Self { catalog, env, cap, timeout: COMMAND_TIMEOUT, sudo }
    }

    /// `update` on a machine with root turned on: asked about where its owner allowed
    /// the full update, refused with what works instead where they did not. With root
    /// off this is `None` and the catalog's verdict stands, in its old words.
    fn update_verdict(&self, command: &str) -> Option<Verdict> {
        (self.sudo.enabled && policy::is_full_update_command(command)).then(|| policy::full_update_risk(self.sudo.full_update || self.sudo.all))
    }

    /// True where the owner let every command use `sudo`.
    fn all_root(&self) -> bool {
        self.sudo.enabled && self.sudo.all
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
        if args.iter().any(|a| a == "--help" || a == "-h") {
            return Ok(Plan::Describe(entry));
        }
        let mut verdict = run_verdict(catalog, entry, &args, 0, self.all_root());
        let mut root = false;
        // Refused only for needing root, on a machine where root is open: it asks instead.
        // What is refused for what it does stays refused, and the arguments are still screened.
        if self.all_root() && entry.risk().risk == Risk::Deny {
            let as_root = policy::omarchy_route_risk_as_root(&entry.bare_routes(), entry.requires_sudo, entry.hidden);
            if as_root.risk == Risk::Ask {
                root = true;
                let joined = args.join(" ");
                verdict = match policy::shell_deny_reason_as_root(&joined) {
                    Some(why) => Verdict { risk: Risk::Deny, reason: format!("blocked: {why}"), auto_judgeable: false, always_ask: false },
                    None => match policy::always_ask_reason(&joined) {
                        Some(why) => {
                            let reason = if as_root.reason.contains("as root") {
                                format!("{}; {why}", as_root.reason)
                            } else {
                                why.to_string()
                            };
                            stricter(as_root, Verdict::ask_always(reason))
                        }
                        None => as_root,
                    },
                };
            }
        }
        Ok(Plan::Run { entry, args, verdict, root })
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
        if let Some(verdict) = self.update_verdict(command) {
            return decision(verdict, "omarchy update".to_string());
        }
        match self.plan(command) {
            Ok(Plan::Help(_)) | Ok(Plan::Describe(_)) | Err(_) => RiskDecision::read_only(format!("omarchy {command}")),
            Ok(Plan::Run { entry, args, verdict, .. }) => decision(verdict, Self::summary(entry, &args)),
        }
    }

    fn reports_after_stop(&self) -> bool {
        self.sudo.enabled
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match string_arg(&args, "command", "help theme") {
            Ok(command) => command,
            Err(e) => return ToolOutput::error(e),
        };
        match self.update_verdict(command) {
            Some(verdict) if verdict.risk == Risk::Deny => return ToolOutput::error(format!("omarchy update was not run: {}", verdict.reason)),
            Some(_) => return run_full_update(self.env.clone(), self.cap, ctx, !self.sudo.all).await,
            None => {}
        }
        let (entry, args, root) = match self.plan(command) {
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
            Ok(Plan::Run { entry, args, verdict, .. }) if verdict.risk == Risk::Deny => {
                return ToolOutput::error(format!("{} was not run: {}", Self::summary(entry, &args), verdict.reason));
            }
            Ok(Plan::Run { entry, args, root, .. }) => (entry, args, root),
        };
        if root && let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
        // What a launch starts could use `sudo` unseen here, so it is held to what a root command is.
        if self.all_root() && WRAPPERS.iter().any(|w| w.route == bare_route(entry)) && (ctx.unattended || ctx.read_only) {
            return ToolOutput::error(if ctx.unattended {
                "The command was not run: on this machine a command in a new window can use sudo without a password, and nothing that can reach root runs with nobody there."
            } else {
                "The command was not run: this chat is read-only, and on this machine a command in a new window can use sudo without a password."
            });
        }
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
        if root {
            return finish_root(run::run_sudo(cmd, Duration::from_secs(self.sudo.timeout_secs), self.cap, &ctx.cancel).await);
        }
        finish(run::run(cmd, self.timeout, self.cap, &ctx.cancel).await)
    }
}

/// Nothing runs as root for a trigger or from a read-only chat, whatever is turned on.
fn no_root_here(ctx: &ToolCtx) -> Option<ToolOutput> {
    if ctx.unattended {
        return Some(ToolOutput::error("The command was not run: nothing runs as root with nobody there. A trigger cannot use sudo."));
    }
    if ctx.read_only {
        return Some(ToolOutput::error("The command was not run: this chat is read-only, and nothing runs as root from it."));
    }
    None
}

/// The result of a command that used `sudo` as it was written, with what to do when sudo
/// would have had to ask for a password.
fn finish_root(finished: run::Finished) -> ToolOutput {
    let still_running = matches!(finished.outcome, run::Outcome::TimedOut(_) | run::Outcome::Cancelled);
    let asked = !finished.success() && ["a password is required", "a terminal is required", "is not in the sudoers", "is not allowed to"].iter().any(|s| finished.output.contains(s));
    let (mut content, is_error) = finished.into_text();
    if asked {
        content.push_str("\nsudo asked for a password, so root is not set up for Omakai on this machine. The user sets it up once, in a terminal: omakai sudo setup --all");
    } else if still_running {
        content.push_str("\nWhat was started as root cannot be stopped from here: it may still be running. Do not start it again.");
    }
    ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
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
                decision(kept_for_the_person(policy::hyprctl_risk(&tokens), text), summary)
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

/// How long the whole update may run. The helper keeps root open a little longer than
/// this (`update-window` in `omakai-root`), so the update never outlasts it.
const FULL_UPDATE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// Opening and closing root is one small file written or removed.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(30);

/// Run `omarchy update -y`, the whole update, as the user. The updater calls `sudo`
/// itself for many different things, so the root helper first lets this user run anything
/// as root, and takes that away again when the update ends, however it ends. The rule
/// the helper writes also expires by itself, should this process die in between.
async fn run_full_update(env: Arc<Env>, cap: usize, ctx: &ToolCtx, window: bool) -> ToolOutput {
    if ctx.unattended {
        return ToolOutput::error("The update was not run: nothing runs as root with nobody there. A trigger cannot update the system.");
    }
    if ctx.read_only {
        return ToolOutput::error("The update was not run: this chat is read-only, and nothing runs as root from it.");
    }
    let (Some(sudo), Some(omarchy)) = (env.find("sudo"), env.find("omarchy")) else {
        return ToolOutput::error("The update was not run: `sudo` or `omarchy` was not found on this machine.");
    };
    if !window {
        // Root is open to this user at all times here (`[sudo] all`): there is nothing to
        // open first and nothing to close after.
        let mut cmd = env.command(&omarchy);
        cmd.args(["update", "-y"]);
        return finish_root(run::run_sudo(cmd, FULL_UPDATE_TIMEOUT, cap, &ctx.cancel).await);
    }
    // In a task of its own: a stopped turn drops this call where it waits, and what was
    // opened must still be closed. The task stops the update on the turn's token and then
    // closes, whether or not anyone is left to read what it returns.
    let task = tokio::spawn(update_in_window(env, sudo, omarchy, cap, ctx.cancel.clone()));
    task.await.unwrap_or_else(|_| {
        ToolOutput::error(
            "The update stopped in a way Omakai did not expect. Root may still be open for this user; it closes by itself within two and a half hours. \
             Tell the user to close it now, in a terminal: sudo rm /etc/sudoers.d/zz-omakai-update-window",
        )
    })
}

/// The root helper's `update-window <word>`, through `sudo -n`.
fn update_window(env: &Env, sudo: &std::path::Path, word: &str) -> tokio::process::Command {
    let mut cmd = env.command(sudo);
    cmd.arg("-n").arg("--").arg(omakai_core::config::ROOT_HELPER).args(["update-window", word]);
    cmd
}

/// Open root, run the update, close root. Never dropped half way: see [`run_full_update`].
async fn update_in_window(env: Arc<Env>, sudo: std::path::PathBuf, omarchy: std::path::PathBuf, cap: usize, cancel: CancellationToken) -> ToolOutput {
    let opened = run::run_sudo(update_window(&env, &sudo, "open"), WINDOW_TIMEOUT, cap, &cancel).await;
    let update = if opened.success() {
        let mut cmd = env.command(&omarchy);
        cmd.args(["update", "-y"]);
        Some(run::run_sudo(cmd, FULL_UPDATE_TIMEOUT, cap, &cancel).await)
    } else {
        None
    };
    // Closed after every attempt to open, and with a token of its own: a stopped turn
    // must still take root away again.
    let closed = run::run_sudo(update_window(&env, &sudo, "close"), WINDOW_TIMEOUT, cap, &CancellationToken::new()).await.success();
    let Some(finished) = update else {
        let (mut content, _) = opened.into_text();
        content.push_str("\nThe update was not started: the full update is not set up on this machine. The user sets it up once, in a terminal: omakai sudo setup --full-update");
        return ToolOutput { content, is_error: true, untrusted: false, images: Vec::new() };
    };
    let stopped = matches!(finished.outcome, run::Outcome::TimedOut(_) | run::Outcome::Cancelled);
    let (mut content, is_error) = finished.into_text();
    if stopped {
        content.push_str("\nThe update was stopped before it finished, like closing its terminal: it may be half done. Do not start it again. Tell the user to run `omarchy update` in a terminal to finish it.");
    }
    if !closed {
        content.push_str("\nRoot could not be closed again for this user. It closes by itself within two and a half hours. Tell the user to close it now, in a terminal: sudo rm /etc/sudoers.d/zz-omakai-update-window");
    }
    ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
}

/// Close a root window that a daemon killed in the middle of an update left open. Called
/// when the daemon starts, where the full update is allowed. It only ever takes root away,
/// and a machine where it fails (no helper, a password asked for) has no window to close.
pub(crate) async fn close_stale_update_window(env: &Env) {
    let Some(sudo) = env.find("sudo") else { return };
    let closed = run::run_sudo(update_window(env, &sudo, "close"), WINDOW_TIMEOUT, 4096, &CancellationToken::new()).await;
    if !closed.success() {
        tracing::debug!("no root window was closed at start");
    }
}

pub struct ShellTool {
    env: Arc<Env>,
    cap: usize,
    timeout: Duration,
    sandbox: SandboxConfig,
    sudo: SudoConfig,
}

impl ShellTool {
    pub(crate) fn new(env: Arc<Env>, cap: usize, sandbox: SandboxConfig, sudo: SudoConfig) -> Self {
        Self { env, cap, timeout: COMMAND_TIMEOUT, sandbox, sudo }
    }

    /// Run one of the root actions through the helper. The words the model wrote are not
    /// passed on: `action` was read from them, and the helper gets its fixed form. No
    /// shell and no sandbox are involved; `sudo -n` fails at once where a password would
    /// be asked for.
    async fn run_as_root(&self, action: &policy::RootAction, ctx: &ToolCtx) -> ToolOutput {
        if ctx.unattended {
            return ToolOutput::error("The command was not run: nothing runs as root with nobody there. A trigger cannot install packages, update the system or restart services.");
        }
        if ctx.read_only {
            return ToolOutput::error("The command was not run: this chat is read-only, and nothing runs as root from it.");
        }
        let Some(sudo) = self.env.find("sudo") else {
            return ToolOutput::error("The command was not run: `sudo` was not found on this machine.");
        };
        let mut cmd = self.env.command(&sudo);
        cmd.arg("-n").arg("--").arg(omakai_core::config::ROOT_HELPER).args(action.helper_args());
        let finished = run::run_sudo(cmd, Duration::from_secs(self.sudo.timeout_secs), self.cap, &ctx.cancel).await;
        let still_running = matches!(finished.outcome, run::Outcome::TimedOut(_) | run::Outcome::Cancelled);
        // What sudo says when it would have to ask, or when the helper is not there.
        let not_set_up = !finished.success()
            && ["a password is required", "command not found", "is not allowed to", "is not in the sudoers"].iter().any(|s| finished.output.contains(s));
        let (mut content, is_error) = finished.into_text();
        if not_set_up {
            content.push_str("\nRoot access for Omakai is not set up on this machine. The user sets it up once, in a terminal: omakai sudo setup");
        } else if still_running {
            content.push_str("\nA command run as root cannot be stopped from here: it may still be running. Do not start it again.");
        }
        ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
    }

    /// The verdict on a command line, by what this machine's owner allowed as root.
    fn verdict(&self, command: &str) -> Verdict {
        if self.sudo.enabled && self.sudo.all {
            if policy::is_full_update(command) {
                return policy::full_update_risk(true);
            }
            return policy::shell_risk_all(command);
        }
        policy::shell_risk_with(command, self.sudo.enabled, self.sudo.full_update)
    }

    /// Run a line that uses `sudo` as it is written, where the owner turned on `[sudo] all`.
    /// It gets no sandbox and may gain privileges, which is the point; `sudo` finds no
    /// terminal, so it fails at once where it would have to ask for a password.
    async fn run_with_sudo(&self, command: &str, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
        let bash = self.env.find("bash").unwrap_or_else(|| "/bin/bash".into());
        let mut cmd = self.env.command(&bash);
        cmd.arg("-lc").arg(command);
        if let Some(cwd) = cwd_of(ctx) {
            cmd.current_dir(cwd);
        }
        finish_root(run::run_sudo(cmd, Duration::from_secs(self.sudo.timeout_secs), self.cap, &ctx.cancel).await)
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
            // The words every machine gets, with one sentence swapped where its owner opened
            // root: a model told "No sudo" does not try it.
            description: {
                let text = "Run a bash command on the user's computer and return its output. Use it for files, git, \
                            system information and anything the other tools do not cover. For this desktop's settings, \
                            hardware, network, sound or apps, search the omarchy tool first (`help <word>`): there is \
                            usually a command, and `omarchy help` does not exist in the shell. Every command is shown \
                            to the user for approval first. No sudo. Stops after 60 seconds.";
                if self.sudo.enabled && self.sudo.all {
                    text.replace("No sudo. Stops after 60 seconds.", "`sudo` works and needs no password. Stops after 60 seconds, later with sudo.")
                } else {
                    text.to_string()
                }
            },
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
            Ok(command) => policy::shell_verdict_decision(self.verdict(command), command),
            // Still Ask: the shell tool is never below it. `call` returns the error.
            Err(_) => RiskDecision::ask("shell (invalid arguments)", "the arguments could not be read"),
        }
    }

    fn reports_after_stop(&self) -> bool {
        self.sudo.enabled
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match string_arg(&args, "command", "ls -la") {
            Ok(command) => command,
            Err(e) => return ToolOutput::error(e),
        };
        if command.trim().is_empty() {
            return ToolOutput::error("empty command. Pass the bash command line in `command`.");
        }
        let verdict = self.verdict(command);
        if verdict.risk == Risk::Deny {
            return ToolOutput::error(format!("The command was not run: {}", verdict.reason));
        }
        let all = self.sudo.enabled && self.sudo.all;
        if self.sudo.enabled && (self.sudo.full_update || all) && policy::is_full_update(command) {
            return run_full_update(self.env.clone(), self.cap, ctx, !all).await;
        }
        // A line that only names `sudo` (`man sudo`) is asked about as a root line, and
        // refused where one is, but it runs like any other: inside the sandbox, for 60 seconds.
        let names_root = all && policy::names_root(command);
        if names_root && let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
        if names_root && policy::runs_sudo(command) {
            return self.run_with_sudo(command, ctx).await;
        }
        if self.sudo.enabled
            && let Ok(action) = policy::root_action(command)
        {
            return self.run_as_root(&action, ctx).await;
        }
        let cmd = match run::bash_command(&self.env, &self.sandbox, command, cwd_of(ctx)) {
            Ok(cmd) => cmd,
            Err(why) => return ToolOutput::error(why),
        };
        // Enforce the Landlock write guard for non-root shell commands when configured and
        // `bwrap` (`sandbox.shell = true`) is not already providing mount-namespace isolation.
        let finished = if self.sandbox.write_guard && !self.sandbox.shell {
            let scope = if verdict.risk == Risk::ReadOnly || ctx.read_only {
                crate::landlock::WriteScope::ReadOnly
            } else {
                crate::landlock::WriteScope::Scoped { rw_paths: self.sandbox.rw_paths.clone() }
            };
            run::run_with_write_guard(cmd, self.timeout, self.cap, &ctx.cancel, &scope).await
        } else {
            run::run(cmd, self.timeout, self.cap, &ctx.cancel).await
        };
        let mut out = finish(finished);
        if names_root && out.is_error && out.content.contains("no new privileges") {
            out.content.push_str("\nsudo works here only where it is the command itself. Write `sudo` in front of the command it should run, not inside another program's arguments.");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn shell_stops_a_command_at_the_timeout() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default()).with_timeout(Duration::from_secs(3));
        let ctx = ToolCtx::new("s", std::env::temp_dir(), CancellationToken::new());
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
