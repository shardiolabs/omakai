//! The Omarchy desktop tools: `omarchy`, `hyprctl`, and the Omarchy-configured `shell` tool
//! (`OmarchyRootHook` plugging `omakai-root`, `pacman`, and `omarchy update` into `omakai_shell::ShellTool`).

use crate::catalog::{Catalog, CommandEntry};
use crate::policy::{self, Verdict};
use crate::run::{self, Env};
use crate::words;
use async_trait::async_trait;
use omakai_core::config::SudoConfig;
use omakai_core::{Config, Risk, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use omakai_shell::{COMMAND_TIMEOUT, ShellRootHook, ShellTool, finish_root, no_root_here};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Byte-identical `shell` tool description for the `omarchy` profile.
pub const OMARCHY_SHELL_DESCRIPTION: &str =
    "Run a bash command on the user's computer and return its output. Use it for files, git, \
     system information and anything the other tools do not cover. For this desktop's settings, \
     hardware, network, sound or apps, search the omarchy tool first (`help <word>`): there is \
     usually a command, and `omarchy help` does not exist in the shell. Every command is shown \
     to the user for approval first. No sudo. Stops after 60 seconds.";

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

struct Wrapper {
    route: &'static str,
    visible_terminal: bool,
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

const OWN_OMAKAI_REASON: &str =
    "it names Omakai's own command, settings or files, which only you may change";

fn mentions_omakai_word(text: &str) -> bool {
    text.chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect::<String>()
        .to_ascii_lowercase()
        .contains("omakai")
}

fn run_verdict(catalog: &Catalog, entry: &CommandEntry, args: &[String], depth: usize, all_root: bool) -> Verdict {
    let verdict = entry.risk();
    if verdict.risk == Risk::Deny {
        return verdict;
    }
    let route = bare_route(entry);
    let joined = args.join(" ");
    if let Some(why) = screened(&joined, all_root) {
        return Verdict { risk: Risk::Deny, reason: format!("blocked: {why}"), auto_judgeable: false, always_ask: false };
    }
    match WRAPPERS.iter().find(|w| w.route == route) {
        Some(wrapper) => {
            let verdict = stricter(verdict, inner_verdict(catalog, wrapper, args, depth, all_root));
            if all_root { verdict.without_auto() } else { verdict }
        }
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
                let always_why = policy::always_ask_reason(&joined)
                    .or_else(|| mentions_omakai_word(&joined).then_some(OWN_OMAKAI_REASON));
                let verdict = if let Some(why) = always_why {
                    stricter(verdict, Verdict::ask_always(why))
                } else {
                    verdict
                };
                kept_for_the_person(verdict, &joined)
            }
        }
    }
}

fn screened(line: &str, all_root: bool) -> Option<String> {
    policy::shell_deny_reason(line).or_else(|| if all_root { policy::window_deny_reason(line) } else { None })
}

fn kept_for_the_person(verdict: Verdict, text: &str) -> Verdict {
    if verdict.risk == Risk::Ask && policy::never_auto_reason(text).is_some() { verdict.without_auto() } else { verdict }
}

fn inner_verdict(catalog: &Catalog, wrapper: &Wrapper, args: &[String], depth: usize, all_root: bool) -> Verdict {
    let ask = Verdict { risk: Risk::Ask, reason: "it runs a command in a new window".into(), auto_judgeable: true, always_ask: false };
    let inner = strip_wrapper_flags(wrapper, args);
    if inner.is_empty() {
        return ask;
    }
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
    catalog: Result<Arc<Catalog>, String>,
    env: Arc<Env>,
    cap: usize,
    timeout: Duration,
    sudo: SudoConfig,
}

enum Plan<'a> {
    Help(Vec<String>),
    Describe(&'a CommandEntry),
    Run { entry: &'a CommandEntry, args: Vec<String>, verdict: Verdict, root: bool },
}

impl OmarchyTool {
    pub(crate) fn new(catalog: Result<Arc<Catalog>, String>, env: Arc<Env>, cap: usize, sudo: SudoConfig) -> Self {
        Self { catalog, env, cap, timeout: COMMAND_TIMEOUT, sudo }
    }

    fn update_verdict(&self, command: &str) -> Option<Verdict> {
        (self.sudo.enabled && policy::is_full_update_command(command)).then(|| policy::full_update_risk(self.sudo.full_update || self.sudo.all))
    }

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
            Ok(Plan::Run { entry, args, verdict, .. }) if verdict.risk == Risk::Deny => {
                return ToolOutput::error(format!("{} was not run: {}", Self::summary(entry, &args), verdict.reason));
            }
            Ok(Plan::Run { entry, args, root, .. }) => (entry, args, root),
        };
        if root && let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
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
        if bare_route(entry) == "launch" || bare_route(entry).starts_with("launch ") {
            return finish(run::launch(cmd, self.env.launch_grace(), self.cap).await);
        }
        if root {
            return finish_root(run::run_sudo(cmd, Duration::from_secs(self.sudo.timeout_secs), self.cap, &ctx.cancel).await);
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
                decision(kept_for_the_person(policy::hyprctl_risk(&tokens), text), summary)
            }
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
        if crate::hyprland_signature(&self.env).is_none() {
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
// Omarchy root helper hook for `omakai_shell::ShellTool`
// ---------------------------------------------------------------------------------------

const FULL_UPDATE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const WINDOW_TIMEOUT: Duration = Duration::from_secs(30);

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
        let mut cmd = env.command(&omarchy);
        cmd.args(["update", "-y"]);
        return finish_root(run::run_sudo(cmd, FULL_UPDATE_TIMEOUT, cap, &ctx.cancel).await);
    }
    let task = tokio::spawn(update_in_window(env, sudo, omarchy, cap, ctx.cancel.clone()));
    task.await.unwrap_or_else(|_| {
        ToolOutput::error(
            "The update stopped in a way Omakai did not expect. Root may still be open for this user; it closes by itself within two and a half hours. \
             Tell the user to close it now, in a terminal: sudo rm /etc/sudoers.d/zz-omakai-update-window",
        )
    })
}

fn update_window(env: &Env, sudo: &std::path::Path, word: &str) -> tokio::process::Command {
    let mut cmd = env.command(sudo);
    cmd.arg("-n").arg("--").arg(omakai_core::config::ROOT_HELPER).args(["update-window", word]);
    cmd
}

async fn update_in_window(env: Arc<Env>, sudo: std::path::PathBuf, omarchy: std::path::PathBuf, cap: usize, cancel: CancellationToken) -> ToolOutput {
    let opened = run::run_sudo(update_window(&env, &sudo, "open"), WINDOW_TIMEOUT, cap, &cancel).await;
    let update = if opened.success() {
        let mut cmd = env.command(&omarchy);
        cmd.args(["update", "-y"]);
        Some(run::run_sudo(cmd, FULL_UPDATE_TIMEOUT, cap, &cancel).await)
    } else {
        None
    };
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

pub(crate) async fn close_stale_update_window(env: &Env) {
    let Some(sudo) = env.find("sudo") else { return };
    let closed = run::run_sudo(update_window(env, &sudo, "close"), WINDOW_TIMEOUT, 4096, &CancellationToken::new()).await;
    if !closed.success() {
        tracing::debug!("no root window was closed at start");
    }
}

struct OmarchyRootHook {
    env: Arc<Env>,
    cap: usize,
}

impl OmarchyRootHook {
    async fn run_as_root(&self, action: &policy::RootAction, sudo_cfg: &SudoConfig, ctx: &ToolCtx) -> ToolOutput {
        if ctx.unattended {
            return ToolOutput::error(
                "The command was not run: nothing runs as root with nobody there. A trigger cannot install packages, update the system or restart services.",
            );
        }
        if ctx.read_only {
            return ToolOutput::error(
                "The command was not run: this chat is read-only, and nothing runs as root from it.",
            );
        }
        let Some(sudo) = self.env.find("sudo") else {
            return ToolOutput::error("The command was not run: `sudo` was not found on this machine.");
        };
        let mut cmd = self.env.command(&sudo);
        cmd.arg("-n").arg("--").arg(omakai_core::config::ROOT_HELPER).args(action.helper_args());
        let finished = run::run_sudo(cmd, Duration::from_secs(sudo_cfg.timeout_secs), self.cap, &ctx.cancel).await;
        let still_running = matches!(finished.outcome, run::Outcome::TimedOut(_) | run::Outcome::Cancelled);
        let not_set_up = !finished.success()
            && ["a password is required", "command not found", "is not allowed to", "is not in the sudoers"]
                .iter()
                .any(|s| finished.output.contains(s));
        let (mut content, is_error) = finished.into_text();
        if not_set_up {
            content.push_str(
                "\nRoot access for Omakai is not set up on this machine. The user sets it up once, in a terminal: omakai sudo setup",
            );
        } else if still_running {
            content.push_str(
                "\nA command run as root cannot be stopped from here: it may still be running. Do not start it again.",
            );
        }
        ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
    }
}

#[async_trait]
impl ShellRootHook for OmarchyRootHook {
    fn classify(&self, command: &str, sudo: &SudoConfig) -> Option<Verdict> {
        if sudo.enabled && sudo.all {
            if policy::is_full_update(command) {
                return Some(policy::full_update_risk(true));
            }
            return None;
        }
        if sudo.enabled {
            return Some(policy::shell_risk_with(command, true, sudo.full_update));
        }
        None
    }

    async fn execute(&self, command: &str, sudo: &SudoConfig, ctx: &ToolCtx) -> Option<ToolOutput> {
        let all = sudo.enabled && sudo.all;
        if sudo.enabled && (sudo.full_update || all) && policy::is_full_update(command) {
            return Some(run_full_update(self.env.clone(), self.cap, ctx, !all).await);
        }
        if sudo.enabled && !all && let Ok(action) = policy::root_action(command) {
            return Some(self.run_as_root(&action, sudo, ctx).await);
        }
        None
    }
}

pub(crate) fn omarchy_shell_tool(env: Arc<Env>, cap: usize, config: &Config) -> ShellTool {
    ShellTool::new(env.clone(), cap, config.sandbox.clone(), config.sudo.clone())
        .with_description(OMARCHY_SHELL_DESCRIPTION)
        .with_root_hook(Arc::new(OmarchyRootHook { env, cap }))
        .with_untrusted_prefixes(config.approvals.untrusted_shell_prefixes.clone())
        .with_read_only_prefixes(config.approvals.read_only_shell_prefixes.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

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
