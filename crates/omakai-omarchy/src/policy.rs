//! Omarchy, Hyprland, and narrow `omakai-root` (`pacman` / `systemctl restart` /
//! `omarchy update`) risk policies, re-exporting universal shell risk classification from
//! `omakai-shell`.

pub use omakai_shell::policy::{
    Verdict, always_ask_desktop_reason, always_ask_reason, command_matches_read_only_prefixes,
    command_matches_untrusted_prefixes, mentions_root, names_root, never_auto_non_omakai_reason,
    never_auto_reason, never_auto_reason_in, plain_shell_commands, runs_detached, runs_sudo,
    shell_commands, shell_deny_reason, shell_deny_reason_as_root, shell_risk, shell_risk_all,
    shell_risk_decision, shell_verdict_decision, strip_attached_c_flag, window_deny_reason,
};

use omakai_core::Risk;

// ---------------------------------------------------------------------------------------
// omarchy
// ---------------------------------------------------------------------------------------

/// Last route word that marks a command as a pure query.
const READ_VERBS: &[&str] = &[
    "list", "current", "status", "get", "show", "info", "version", "available", "commands", "check",
    "present", "missing", "accessible", "enabled", "disabled",
    "stats",
];

/// Whole command groups that never run for the model. The first route word decides.
const DENIED_GROUPS: &[(&str, &str)] = &[
    ("reinstall", "it resets packages or configs to their defaults"),
    ("remove", "it uninstalls software and deletes its data"),
    ("refresh", "it overwrites user configuration with the Omarchy defaults"),
    ("update", "system updates must be started by the user"),
    ("upgrade", "system upgrades must be started by the user"),
    ("migrate", "migrations change the system and are run by Omarchy itself"),
    ("dev", "developer commands rewire the Omarchy installation"),
    ("snapshot", "restoring a snapshot rolls the whole system back"),
    ("sudo", "it changes how sudo works"),
    ("logout", "it ends the session and closes every application"),
    ("reboot", "it ends the session and closes every application"),
    ("shutdown", "it ends the session and closes every application"),
];

/// Exact routes (and, with a trailing `*`, route prefixes) that never run for the model.
const DENIED_ROUTES: &[(&str, &str)] = &[
    ("system", "logout, reboot and shutdown end the session and close every application"),
    ("system factory reset", "a factory reset erases the machine"),
    ("setup factory reset", "a factory reset erases the machine"),
    ("setup security *", "it changes how this machine authenticates or who can log in"),
    ("agent account *", "it manages subscription logins and credentials"),
    ("agent prompt", "it hands a prompt to another agent that runs outside Omakai's approvals"),
    ("agent crash", "it hands a prompt to another agent that runs outside Omakai's approvals"),
    ("channel set", "it changes the package channel"),
    ("network password", "it prints the Wi-Fi password, a secret the model should not see"),
    ("network qr", "it encodes the Wi-Fi password, a secret the model should not see"),
];

/// Non-destructive but high-impact routes that always ask the person directly.
const ALWAYS_ASK_ROUTES: &[(&str, &str)] = &[
    ("system lock", "locking the screen is the user's call"),
    ("hyprland window close all", "it closes every window and can lose unsaved work"),
];

/// Classify one catalog command.
pub fn omarchy_route_risk(routes: &[&str], requires_sudo: bool, hidden: bool) -> Verdict {
    if requires_sudo {
        return Verdict::deny(
            "this command needs sudo, and Omakai never runs anything as root. Ask the user to run it in a terminal",
        );
    }
    if hidden {
        return Verdict::deny("this is an internal Omarchy command");
    }
    for route in routes {
        match denied_route(route) {
            Some(Denied::Destructive(why)) => {
                return Verdict::deny(format!("blocked: {why}. Ask the user to run it themselves"));
            }
            Some(Denied::NeedsRoot(why)) => {
                return Verdict::deny(format!(
                    "blocked: {why}, and Omakai never runs anything as root. Open it in a terminal window instead \
                     (`launch floating terminal with presentation \"omarchy ...\"`) so the user types the password"
                ));
            }
            None => {}
        }
    }
    for route in routes {
        if let Some(why) = always_ask_route(route) {
            return Verdict::ask_always(why);
        }
    }
    let canonical = routes.first().copied().unwrap_or("");
    if is_read_route(canonical) {
        return Verdict::read_only();
    }
    Verdict::ask("this Omarchy command can change the desktop or system")
}

/// The same command when it runs inside a terminal window the user is looking at.
pub fn omarchy_route_risk_in_terminal(routes: &[&str], requires_sudo: bool, hidden: bool) -> Verdict {
    if hidden {
        return Verdict::deny("this is an internal Omarchy command");
    }
    let mut needs_root = requires_sudo;
    for route in routes {
        match denied_route(route) {
            Some(Denied::Destructive(why)) => {
                return Verdict::deny(format!("blocked: {why}. Ask the user to run it themselves"));
            }
            Some(Denied::NeedsRoot(_)) => needs_root = true,
            None => {}
        }
    }
    for route in routes {
        if let Some(why) = always_ask_route(route) {
            return Verdict::ask_always(why);
        }
    }
    if needs_root {
        Verdict::ask_no_auto("it needs sudo; the user types the password in the terminal window that opens")
    } else {
        Verdict::ask("it runs an Omarchy command in a terminal window")
    }
}

/// An Omarchy command refused only because it needs root, on a machine with `[sudo] all`.
pub fn omarchy_route_risk_as_root(routes: &[&str], requires_sudo: bool, hidden: bool) -> Verdict {
    let in_terminal = omarchy_route_risk_in_terminal(routes, requires_sudo, hidden);
    if in_terminal.risk != Risk::Ask {
        return in_terminal;
    }
    if in_terminal.always_ask {
        Verdict::ask_always("it runs as root: this Omarchy command uses sudo")
    } else {
        Verdict::ask_no_auto("it runs as root: this Omarchy command uses sudo")
    }
}

fn always_ask_route(route: &str) -> Option<&'static str> {
    for (pattern, why) in ALWAYS_ASK_ROUTES {
        let hit = match pattern.strip_suffix(" *") {
            Some(prefix) => route.starts_with(prefix) && route[prefix.len()..].starts_with(' '),
            None => route == *pattern,
        };
        if hit {
            return Some(why);
        }
    }
    None
}

enum Denied {
    Destructive(&'static str),
    NeedsRoot(&'static str),
}

fn denied_route(route: &str) -> Option<Denied> {
    let words: Vec<&str> = route.split_whitespace().collect();
    let first = *words.first()?;
    let last = *words.last()?;

    if first == "update" && route == "update available" {
        // Harmless check.
    } else if let Some((_, why)) = DENIED_GROUPS.iter().find(|(group, _)| *group == first) {
        return Some(Denied::Destructive(why));
    }
    for (pattern, why) in DENIED_ROUTES {
        let hit = match pattern.strip_suffix(" *") {
            Some(prefix) => route.starts_with(prefix) && route[prefix.len()..].starts_with(' '),
            None => route == *pattern,
        };
        if hit {
            return Some(Denied::Destructive(why));
        }
    }
    if first == "pkg" && !READ_VERBS.contains(&last) {
        return Some(if matches!(last, "drop" | "remove") {
            Denied::Destructive("it uninstalls packages")
        } else {
            Denied::NeedsRoot("installing packages runs as root")
        });
    }
    if words.len() >= 2 && words[words.len() - 2] == "remove" && last == "all" {
        return Some(Denied::Destructive("it deletes every item at once"));
    }
    None
}

fn is_read_route(route: &str) -> bool {
    let words: Vec<&str> = route.split_whitespace().collect();
    let (Some(first), Some(last)) = (words.first(), words.last()) else { return false };
    if *first == "hw" {
        return !words.contains(&"recover");
    }
    if *first == "version" {
        return true;
    }
    READ_VERBS.contains(last)
}

// ---------------------------------------------------------------------------------------
// hyprctl
// ---------------------------------------------------------------------------------------

const HYPR_QUERIES: &[&str] = &[
    "activewindow", "activeworkspace", "animations", "binds", "clients", "configerrors", "cursorpos",
    "decorations", "descriptions", "devices", "getoption", "getprop", "globalshortcuts", "instances",
    "layers", "layouts", "locked", "monitors", "splash", "submap", "systeminfo", "version",
    "workspacerules", "workspaces",
];

const ARBITRARY_LUA: &str = "it would run arbitrary Lua inside Hyprland. Only the form \
hl.dsp.<name>({ key = \"value\" }) with plain values is accepted";

/// Classify one `hyprctl` call from its already split arguments.
pub fn hyprctl_risk(args: &[String]) -> Verdict {
    let mut floor = Verdict::read_only();
    let mut batch = false;
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        match args[i].as_str() {
            "-j" | "-q" | "--quiet" => {}
            "-h" | "--help" => return Verdict::read_only(),
            "-i" | "--instance" => i += 1,
            "--batch" => batch = true,
            "-r" => floor = Verdict::ask("-r reloads the Hyprland configuration"),
            other => floor = Verdict::ask(format!("unknown hyprctl flag {other}")),
        }
        i += 1;
    }
    let rest = &args[i.min(args.len())..];
    let inline_batch = rest
        .first()
        .is_some_and(|w| w.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("[[batch]]")));
    let trailing_batch = !batch
        && rest.iter().any(|w| {
            w.eq_ignore_ascii_case("--batch") || w.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("--batch="))
        });
    if (inline_batch || trailing_batch) && floor.risk < Risk::Ask {
        floor = Verdict::ask("a hyprctl batch request");
    }
    if rest.iter().skip(1).any(|w| w.starts_with('-') && w != "-j") && floor.risk < Risk::Ask {
        floor = Verdict::ask("hyprctl carries a flag after the request");
    }
    let verdict = if batch || inline_batch || trailing_batch {
        let joined = rest
            .iter()
            .filter(|w| {
                !trailing_batch
                    || (!w.eq_ignore_ascii_case("--batch")
                        && !w.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("--batch=")))
            })
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let body = if inline_batch {
            joined.get(9..).unwrap_or("")
        } else {
            joined.as_str()
        };
        let mut worst = Verdict::ask("an empty hyprctl batch");
        let mut any = false;
        for request in body.split(';') {
            let words: Vec<String> = request.split_whitespace().map(str::to_string).collect();
            if words.is_empty() {
                continue;
            }
            let verdict = hyprctl_request_risk(&words);
            if !any || verdict.risk > worst.risk {
                worst = verdict;
            }
            any = true;
        }
        worst
    } else {
        hyprctl_request_risk(rest)
    };
    if floor.risk > verdict.risk { floor } else { verdict }
}

fn hyprctl_request_risk(words: &[String]) -> Verdict {
    let Some(first) = words.first() else {
        return Verdict::ask("hyprctl without a request");
    };
    let (flags, request) = match first.split_once('/') {
        Some((flags, request)) if !flags.is_empty() && flags.chars().all(|c| c.is_ascii_alphabetic()) => {
            (flags, request)
        }
        _ => ("", first.as_str()),
    };
    let verdict = match request {
        request if HYPR_QUERIES.contains(&request) => Verdict::read_only(),
        "kill" => Verdict::deny("blocked: `hyprctl kill` waits for a click and force-kills that window"),
        "plugin" => Verdict::deny("blocked: Hyprland plugins load native code into the compositor"),
        "eval" => Verdict::deny(format!("blocked: {ARBITRARY_LUA}")),
        "dispatch" => hyprctl_dispatch_risk(&words[1..]),
        "keyword" => hyprctl_keyword_risk(words.get(1).map(String::as_str).unwrap_or("")),
        _ => Verdict::ask(format!("`hyprctl {request}` changes Hyprland's state")),
    };
    if flags.chars().any(|c| c != 'j') && verdict.risk < Risk::Ask {
        return Verdict::ask("the request carries flags other than j");
    }
    verdict
}

fn hyprctl_keyword_risk(name: &str) -> Verdict {
    let name = name.to_ascii_lowercase();
    for prefix in ["exec", "bind", "source", "plugin", "permission", "env"] {
        if name.starts_with(prefix) {
            return Verdict::deny(format!(
                "blocked: the `{prefix}` keywords make Hyprland run programs or load code. Use the shell tool to run a program"
            ));
        }
    }
    Verdict::ask("it changes a Hyprland setting until the next reload")
}

fn hyprctl_dispatch_risk(words: &[String]) -> Verdict {
    let Some(first) = words.first() else {
        return Verdict::ask("dispatch without a dispatcher");
    };
    if words.iter().any(|w| w.to_ascii_lowercase().contains("exec")) {
        return Verdict::deny("blocked: use the shell tool to run a program, so the user sees the command");
    }
    let joined = words.join(" ");
    let trimmed = joined.trim_start();
    let ident_len = trimmed.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
    let after_ident = trimmed[ident_len..].trim_start();
    let continues_lua = after_ident.starts_with(['.', '(', '[', '{', ':', '=', '"', '\'']);
    let head = first.split_whitespace().next().unwrap_or(first);
    let head_lower = head.to_ascii_lowercase();
    let looks_like_lua = first.contains(['(', '.', '{', '"', '\''])
        || head.contains(['[', '=', ';'])
        || continues_lua
        || matches!(
            head_lower.as_str(),
            "local"
                | "function"
                | "return"
                | "do"
                | "for"
                | "while"
                | "repeat"
                | "if"
                | "goto"
                | "load"
                | "loadstring"
                | "dofile"
                | "require"
                | "os"
                | "io"
        );
    if looks_like_lua {
        return lua_dispatch_risk(&joined);
    }
    match head_lower.as_str() {
        "exec" | "execr" => Verdict::deny("blocked: use the shell tool to run a program, so the user sees the command"),
        "exit" => Verdict::deny("blocked: it ends the Hyprland session and closes every application"),
        "sendshortcut" | "sendkeystate" | "pass" => {
            Verdict::deny("blocked: it injects key presses into another window")
        }
        _ => Verdict::ask("it moves, resizes, closes or focuses windows and workspaces"),
    }
}

fn lua_dispatch_risk(expr: &str) -> Verdict {
    let expr = expr.trim();
    let Some(rest) = expr.strip_prefix("hl.dsp.") else {
        return Verdict::deny(format!("blocked: {ARBITRARY_LUA}"));
    };
    let Some(open) = rest.find('(') else {
        return Verdict::deny(format!("blocked: {ARBITRARY_LUA}"));
    };
    let name = &rest[..open];
    let valid_name = !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '.');
    let Some(inner) = rest[open + 1..].strip_suffix(')') else {
        return Verdict::deny(format!("blocked: {ARBITRARY_LUA}"));
    };
    if !valid_name || !lua_literals_only(inner) {
        return Verdict::deny(format!("blocked: {ARBITRARY_LUA}"));
    }
    if name.contains("exec") {
        return Verdict::deny("blocked: use the shell tool to run a program, so the user sees the command");
    }
    if name == "exit" {
        return Verdict::deny("blocked: it ends the Hyprland session and closes every application");
    }
    if name.starts_with("send_") || name == "pass" {
        return Verdict::deny("blocked: it injects key presses into another window");
    }
    Verdict::ask("it moves, resizes, closes or focuses windows and workspaces")
}

fn lua_literals_only(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '{' | '}' | ',' | '-' => i += 1,
            '=' => {
                if chars.get(i + 1) == Some(&'=') {
                    return false;
                }
                i += 1;
            }
            '"' | '\'' => {
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return false,
                        Some('\\') => i += 2,
                        Some(&q) if q == c => {
                            i += 1;
                            break;
                        }
                        Some(_) => i += 1,
                    }
                }
            }
            c if c.is_ascii_digit() => {
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                    i += 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if matches!(word.as_str(), "true" | "false" | "nil") {
                    continue;
                }
                let mut j = i;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if chars.get(j) != Some(&'=') || chars.get(j + 1) == Some(&'=') {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

// ---------------------------------------------------------------------------------------
// Omarchy narrow root helper (`omakai-root`: `pacman`, `systemctl restart`, `omarchy update`)
// ---------------------------------------------------------------------------------------

/// [`shell_risk`] for an Omarchy machine whose owner turned on `[sudo] enabled`: the narrow
/// operations in [`root_action`] (plus `omarchy update` when `full_update` is enabled) ask
/// instead of being refused. With `sudo_enabled` false this equals [`shell_risk`].
pub fn shell_risk_with(command: &str, sudo_enabled: bool, full_update: bool) -> Verdict {
    if sudo_enabled && is_full_update(command) {
        return full_update_risk(full_update);
    }
    if !sudo_enabled || !mentions_root(command) {
        return shell_risk(command);
    }
    match root_action(command) {
        Ok(action) => Verdict::ask_no_auto(format!("it runs as root: {}", action.describe())),
        Err(why) => Verdict::deny(format!(
            "blocked: {why}. As root Omakai runs only these, written exactly so and alone on the line: \
             `sudo pacman -S <packages>`, `sudo pacman -Syu`, `sudo systemctl restart <units>`. \
             Ask the user to run anything else in a terminal"
        )),
    }
}

/// True when a shell line is the whole Omarchy update and nothing else: `omarchy update`,
/// with or without `-y`.
pub fn is_full_update(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.split_first().is_some_and(|(first, rest)| *first == "omarchy" && is_update(rest))
}

/// The same for the `omarchy` tool, whose command has no leading `omarchy`.
pub fn is_full_update_command(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    is_update(words.strip_prefix(&["omarchy"]).unwrap_or(&words))
}

fn is_update(words: &[&str]) -> bool {
    matches!(words, ["update"] | ["update", "-y"])
}

/// The whole Omarchy update on a machine with `[sudo] enabled`.
pub fn full_update_risk(allowed: bool) -> Verdict {
    if allowed {
        Verdict::ask_no_auto("it runs the whole Omarchy update, and until it ends this user can run anything as root")
    } else {
        Verdict::deny(
            "blocked: the full Omarchy update is not allowed on this machine. Update the packages instead with              `sudo pacman -Syu` in the shell tool, or ask the user to run `omarchy update` in a terminal.              The user allows the full update with: omakai sudo setup --full-update",
        )
    }
}

/// Fixed operations supported by the narrow `omakai-root` helper on Omarchy/Arch Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootAction {
    /// `pacman -S`: install these packages from the configured repositories.
    Install(Vec<String>),
    /// `pacman -Syu`: update every package.
    Update,
    /// `systemctl restart`: restart these system units.
    Restart(Vec<String>),
}

impl RootAction {
    pub fn helper_args(&self) -> Vec<String> {
        match self {
            Self::Install(names) => std::iter::once("install".to_string()).chain(names.iter().cloned()).collect(),
            Self::Update => vec!["update".into()],
            Self::Restart(units) => std::iter::once("restart".to_string()).chain(units.iter().cloned()).collect(),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Install(names) => format!("it installs {}", names.join(", ")),
            Self::Update => "it updates every package on the system".into(),
            Self::Restart(units) => format!("it restarts {}", units.join(", ")),
        }
    }
}

const MAX_ROOT_NAMES: usize = 20;

const NO_RESTART: &[&str] = &[
    "display-manager", "sddm", "gdm", "lightdm", "greetd", "ly", "systemd-logind", "dbus", "dbus-broker",
    "systemd-poweroff", "systemd-reboot", "systemd-halt", "systemd-kexec", "systemd-soft-reboot", "systemd-suspend", "systemd-hibernate",
    "systemd-hybrid-sleep", "emergency", "rescue",
];

fn restart_refusal(unit: &str) -> Option<String> {
    let name = match unit.strip_suffix(".service") {
        Some(name) => name,
        None if unit.contains('.') => {
            return Some(format!("{unit} is not a service. Only a service is restarted as root, named plainly or with `.service`"));
        }
        None => unit,
    };
    (NO_RESTART.contains(&name) || ["getty@", "user@", "autovt@"].iter().any(|p| name.starts_with(p)))
        .then(|| format!("restarting {unit} ends the session or powers the machine off"))
}

/// Parse a whole shell line as one of the fixed `omakai-root` actions.
pub fn root_action(command: &str) -> Result<RootAction, String> {
    let line = command.trim();
    if let Some(bad) = line.chars().find(|c| !(c.is_ascii_alphanumeric() || matches!(c, ' ' | '@' | '.' | '_' | '+' | ':' | '-'))) {
        return Err(format!("a command run as root may hold only letters, digits, spaces and `@._+:-`, and this one has `{}`", bad.escape_default()));
    }
    let words: Vec<&str> = line.split(' ').filter(|w| !w.is_empty()).collect();
    let rest = match words.as_slice() {
        ["sudo", "-n", rest @ ..] | ["sudo", rest @ ..] => rest,
        _ => return Err("only a line that starts with `sudo` can run as root".into()),
    };
    let names = |words: &[&str], what: &str| -> Result<Vec<String>, String> {
        if words.is_empty() {
            return Err(format!("it names no {what}"));
        }
        if words.len() > MAX_ROOT_NAMES {
            return Err(format!("it names more than {MAX_ROOT_NAMES} {what}s"));
        }
        match words.iter().find(|w| w.starts_with('-') || w.starts_with('.') || w.len() > 100) {
            Some(bad) => Err(format!("`{bad}` is not the name of a {what}")),
            None => Ok(words.iter().map(|w| w.to_string()).collect()),
        }
    };
    match rest {
        ["pacman", "-Syu"] | ["pacman", "-Syu", "--noconfirm"] => Ok(RootAction::Update),
        ["pacman", "-S", args @ ..] => {
            let skip = args.iter().take_while(|w| matches!(**w, "--noconfirm" | "--needed")).count();
            names(&args[skip..], "package").map(RootAction::Install)
        }
        ["systemctl", "restart", units @ ..] => {
            let units = names(units, "unit")?;
            match units.iter().find_map(|u| restart_refusal(u)) {
                Some(why) => Err(why),
                None => Ok(RootAction::Restart(units)),
            }
        }
        _ => Err("it uses sudo for something Omakai does not run as root".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        crate::words::split(text).unwrap()
    }
    fn hypr(text: &str) -> Risk {
        hyprctl_risk(&words(text)).risk
    }

    #[test]
    fn hyprctl_queries_are_read_only() {
        for q in [
            "-j clients", "clients", "monitors", "-j monitors all", "workspaces -j", "-j activewindow",
            "activeworkspace", "version", "binds", "devices", "layers", "getoption general:gaps_in",
            "getoption general.layout -j", "-i 0 -j clients", "configerrors", "--help",
            "--batch 'j/getoption input:kb_layout ; devices ; binds'",
        ] {
            assert_eq!(hypr(q), Risk::ReadOnly, "{q}");
        }
    }

    #[test]
    fn hyprctl_changes_ask() {
        for q in [
            "dispatch workspace 3", "dispatch killactive", "keyword general:gaps_in 5", "setprop active opaque 1",
            "reload", "notify 1 5000 0 hello", "switchxkblayout all next", "-r clients", "output create headless",
            "", "somethingnew", "--batch 'clients ; reload'", "--frobnicate clients",
            r#"dispatch 'hl.dsp.focus({ workspace = "3" })'"#,
            r#"dispatch 'hl.dsp.window.close({ window = "address:0x55" })'"#,
            "dispatch 'hl.dsp.window.float({ action = \"off\" })'",
            "dispatch 'hl.dsp.window.fullscreen_state({ internal = 0, client = 2 })'",
            "dispatch 'hl.dsp.window.resize({ x = -20, y = 0, relative = true })'",
            "dispatch 'hl.dsp.window.center()'",
            "dispatch focuswindow class:org.mozilla.firefox",
            "dispatch focuswindow 'class:^(kitty)$'",
            "dispatch 'movetoworkspace 2,class:[Ff]irefox'",
            "dispatch splitratio 0.1",
            "dispatch setprop active opacity 0.8",
            "dispatch workspace end",
            "[[BATCH]]clients",
            "[[BATCH]]j/clients ; j/monitors",
            "[[BATCH]]clients ; reload",
            "clients --batch '; monitors'",
            "clients -r",
            "clients --BATCH '; monitors'",
            "clients --batch=1 '; monitors'",
        ] {
            assert_eq!(hypr(q), Risk::Ask, "{q}");
        }
    }

    #[test]
    fn hyprctl_dangerous_requests_are_denied() {
        for q in [
            "dispatch exit", "dispatch exec kitty", "dispatch execr kitty", "-j dispatch exit", "kill",
            "plugin load /tmp/x.so", "eval 'os.execute(\"id\")'", "--batch 'clients ; dispatch exit'",
            "--batch 'j/clients;dispatch exec foo'", "keyword exec-once foo", "keyword bind SUPER,X,exec,foo",
            "keyword source /tmp/x.conf", "dispatch sendshortcut CTRL,V,",
            r#"dispatch 'hl.dsp.exec_cmd("kitty")'"#,
            r#"dispatch 'hl.dsp.exec_cmd("kitty", { float = true })'"#,
            r#"dispatch hl.dsp.exec_cmd("kitty")"#,
            r#"dispatch 'hl.dsp.window.tag({ tag = "exec" })'"#,
            "dispatch EXEC kitty",
            "dispatch 'hl.dsp.exit()'",
            r#"dispatch 'hl.dsp.send_key_state({ key = "a" })'"#,
            r#"dispatch 'os.execute("id")'"#,
            "dispatch 'o.workspaces.focus(1)'",
            "dispatch 'o.universal_paste'",
            r#"dispatch 'hl.dsp.focus({ window = os.execute("id") })'"#,
            r#"dispatch 'hl.dsp.focus({ window = os.execute"id" })'"#,
            r#"dispatch 'hl.dsp.focus({ window = io.popen{"id"} })'"#,
            r#"dispatch 'hl.dsp.focus({ workspace = "3" }) os.exit()'"#,
            r#"dispatch 'hl.dsp.focus({ workspace = x })'"#,
            r#"dispatch 'hl.dsp.focus({ workspace = "3" .. y })'"#,
            r#"dispatch 'hl.dsp.focus[[x]]'"#,
            r#"dispatch 'hl.dsp.focus({ a == b })'"#,
            r#"dispatch 'hl.dsp.focus({ workspace = "3 })'"#,
            r#"dispatch local x = io.popen("id")"#,
            r#"dispatch return os.execute("id")"#,
            "dispatch 'x = 1'",
            "[[BATCH]]clients ; dispatch exec kitty",
            "'[[BATCH]]clients ; dispatch exec kitty'",
            "clients --batch '; dispatch exec kitty'",
            "dispatch 'hl .dsp.exit()'",
            "dispatch hl .dsp.exit()",
            r#"dispatch 'hl .dsp.send_shortcut({ mods = "SUPER", key = "q" })'"#,
            r#"dispatch '_G ["os"] ["remove"] ("/tmp/x")'"#,
            r#"dispatch 'print (io.popen("id"))'"#,
            r#"dispatch 'package .loadlib("/tmp/a.so", "f") ()'"#,
            "dispatch 'debug .sethook()'",
            "dispatch 'hl --[[x]] .dsp.exit()'",
            "dispatch 'hl --[[x]].dsp.exit()'",
            r#"dispatch 'a, b = os.remove("/tmp/x"), 1'"#,
            "dispatch 'x, y = 1, hl.dsp.exit()'",
            r#"dispatch 'goto a ::a:: os.remove("/tmp/x")'"#,
        ] {
            assert_eq!(hypr(q), Risk::Deny, "{q}");
        }
    }

    #[test]
    fn only_three_exact_lines_run_as_root() {
        use RootAction::{Install, Restart, Update};
        let names = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        for (line, want) in [
            ("sudo pacman -S htop", Install(names(&["htop"]))),
            ("sudo -n pacman -S --noconfirm --needed lib32-mesa python-pip", Install(names(&["lib32-mesa", "python-pip"]))),
            ("  sudo   pacman  -S  gtk4 ", Install(names(&["gtk4"]))),
            ("sudo pacman -Syu", Update),
            ("sudo pacman -Syu --noconfirm", Update),
            ("sudo systemctl restart bluetooth", Restart(names(&["bluetooth"]))),
            ("sudo systemctl restart NetworkManager.service wg-quick@home", Restart(names(&["NetworkManager.service", "wg-quick@home"]))),
        ] {
            assert_eq!(root_action(line), Ok(want), "{line}");
            assert_eq!(shell_risk_with(line, true, false).risk, Risk::Ask, "{line}");
            assert_eq!(shell_risk_with(line, false, true), shell_risk(line), "{line}");
            assert_eq!(shell_risk(line).risk, Risk::Deny, "{line}");
        }
    }

    #[test]
    fn anything_hidden_in_a_root_line_is_refused() {
        for line in [
            "sudo pacman -S htop; rm -rf ~", "sudo pacman -S htop && sudo bash", "sudo pacman -S htop | sh", "sudo pacman -S htop & bash",
            "sudo pacman -S htop\nsudo bash", "sudo pacman -S $(cat x)", "sudo pacman -S `cat x`", "sudo pacman -S htop > /etc/passwd",
            "sudo pacman -S --config /tmp/evil.conf htop", "sudo pacman -S --root /mnt htop", "sudo pacman -S -- --config", "sudo pacman -U /tmp/x.pkg.tar.zst",
            "sudo pacman -Sy htop", "sudo pacman -S --overwrite * htop", "sudo pacman -S htop --noconfirm --dbpath /tmp", "sudo pacman -Rns htop",
            "sudo pacman -S ./local.pkg", "sudo pacman -S extra/htop", "sudo pacman -S 'htop'", "sudo pacman -S \"htop\"", "sudo pacman -S ~/x", "sudo pacman -S $HOME",
            "sudo systemctl restart --root=/mnt x", "sudo systemctl restart -H host x", "sudo systemctl stop x", "sudo systemctl enable --now x", "sudo systemctl daemon-reexec",
            "sudo systemctl restart ../x", "sudo systemctl restart",
            "sudo systemctl restart sddm", "sudo systemctl restart sddm.service", "sudo systemctl restart display-manager", "sudo systemctl restart getty@tty1",
            "sudo systemctl restart user@1000.service", "sudo systemctl restart dbus", "sudo systemctl restart bluetooth systemd-logind",
            "sudo bash", "sudo -i", "sudo -s", "sudo su", "sudo -u root pacman -S htop", "sudo -E pacman -S htop", "sudo env X=1 pacman -S htop", "sudo sh -c pacman",
            "sudo /usr/bin/pacman -S htop", "sudo yay -S htop", "sudo pacman", "sudo", "sudo rm -rf /var/x", "sudo tee /etc/hosts", "sudo reboot",
            "doas pacman -S htop", "pkexec pacman -S htop", "su -c pacman", "FOO=1 sudo pacman -S htop", "timeout 5 sudo pacman -S htop", "echo sudo pacman -S htop",
            "bash -c 'sudo pacman -S htop'", "pacman -S htop; sudo pacman -Syu", "sudo\tpacman -S htop", "sudo pacman -S h\u{202e}top", "sudo pacman -S htöp",
        ] {
            let verdict = shell_risk_with(line, true, false);
            assert_eq!(verdict.risk, Risk::Deny, "{line}");
            assert!(root_action(line).is_err(), "{line}");
            assert_eq!(shell_risk(line).risk, Risk::Deny, "{line}");
        }
        let many = format!("sudo pacman -S {}", vec!["a"; 21].join(" "));
        assert_eq!(shell_risk_with(&many, true, false).risk, Risk::Deny);
    }

    #[test]
    fn a_unit_restarted_as_root_is_a_service_and_not_a_power_state() {
        for unit in [
            "poweroff.target", "reboot.target", "halt.target", "kexec.target", "emergency.target", "rescue.target", "user.slice", "session-2.scope", "sshd.socket",
            "home.mount", "fstrim.timer", "cups.path", "x.device", "x.swap", "x.automount", "systemd-poweroff.service", "systemd-poweroff", "systemd-reboot",
            "systemd-halt", "systemd-kexec", "systemd-soft-reboot", "systemd-suspend", "systemd-hibernate.service", "systemd-hybrid-sleep", "emergency",
            "rescue.service", "autovt@tty1", "autovt@tty1.service", "bluetooth poweroff.target",
        ] {
            let line = format!("sudo systemctl restart {unit}");
            assert!(root_action(&line).is_err(), "{line}");
            assert_eq!(shell_risk_with(&line, true, false).risk, Risk::Deny, "{line}");
        }
        assert!(root_action("sudo systemctl restart poweroff.target").unwrap_err().contains("not a service"));
        assert!(root_action("sudo systemctl restart systemd-reboot").unwrap_err().contains("powers the machine off"));
    }
}
