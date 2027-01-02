//! Precision detection of commands, services, environment variables, and paths that
//! invoke, reconfigure, or touch Omakai itself.

use std::path::{Path, PathBuf};

const MAX_SCAN_BYTES: usize = 64 * 1024;
const MAX_SCAN_DEPTH: usize = 16;

const fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

const fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

const fn is_path_char(c: char) -> bool {
    is_name_char(c) || c == '/'
}

const fn is_bash_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Strip Bash `\<LF>` line continuations, single/double quotes, and backslashes, and
/// fold to lowercase so quote/case obfuscation (`om"ak"ai`, `Omakai`) cannot hide a match.
fn strip_quotes_and_escapes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && chars.get(i + 1) == Some(&'\n') {
            i += 2;
            continue;
        }
        if matches!(chars[i], '\'' | '"' | '\\') {
            i += 1;
            continue;
        }
        for lc in chars[i].to_lowercase() {
            out.push(lc);
        }
        i += 1;
    }
    out
}

/// Collapse single-character bracket globs (`[o]makai` -> `omakai`), repeated slashes
/// (`//` -> `/`), and `.` segments (`/./` -> `/`, `././` -> `./`) for path checks.
fn normalize_path_text(plain: &str) -> String {
    let chars: Vec<char> = plain.chars().collect();
    let mut deglobbed = String::with_capacity(plain.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '['
            && chars.get(i + 2) == Some(&']')
            && let Some(&mid) = chars.get(i + 1)
            && is_name_char(mid)
        {
            deglobbed.push(mid);
            i += 3;
            continue;
        }
        deglobbed.push(chars[i]);
        i += 1;
    }

    let mut out = String::with_capacity(deglobbed.len());
    let mut prev_slash = false;
    for ch in deglobbed.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    while let Some(pos) = out.find("/./") {
        out.replace_range(pos..pos + 3, "/");
    }
    while out.starts_with("././") {
        out.replace_range(0..2, "");
    }
    out
}

/// Resolve `<seg>/../` segments where `<seg>` is a normal path component so traversals
/// like `~/.config/other/../omakai` or `/usr/share/../bin/omakai` still match.
fn resolve_parent_jumps(norm: &str) -> String {
    let mut cur = norm.to_string();
    while let Some(pos) = cur.find("/../") {
        let before = &cur[..pos];
        let seg_start = before
            .rfind(|c: char| !is_name_char(c) || c == '/')
            .map_or(0, |idx| idx + cur[idx..].chars().next().map_or(1, char::len_utf8));
        let seg = &before[seg_start..];
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('$') || seg == "~" {
            break;
        }
        cur.replace_range(seg_start..pos + 4, "");
    }
    cur
}

fn find_occurrences<'a>(
    haystack: &'a str,
    needle: &'a str,
) -> impl Iterator<Item = (usize, Option<char>, Option<char>)> + 'a {
    let nlen = needle.len();
    haystack.match_indices(needle).map(move |(pos, _)| {
        let prev = haystack[..pos].chars().next_back();
        let next = haystack[pos + nlen..].chars().next();
        (pos, prev, next)
    })
}

/// Check rules 1, 2, 3, and 4a (configured/standard Omakai directories, `OMAKAI_*`
/// environment variables, `omakaid` / `omakai-root` / `omakai.service` identifiers, and
/// explicit `omakai` binary paths). Applies in both command and data/JSON contexts.
fn matches_data_rules(text: &str, dirs: &[PathBuf], home: &Path) -> bool {
    if text.is_empty() {
        return false;
    }
    let plain = strip_quotes_and_escapes(text);
    let norm = normalize_path_text(&plain);
    let resolved = resolve_parent_jumps(&norm);

    if matches_configured_dirs(&plain, &norm, &resolved, dirs, home) {
        return true;
    }
    if matches_omakai_env_var(&plain) {
        return true;
    }
    matches_paths_units_and_binaries(&norm)
        || (resolved != norm && matches_paths_units_and_binaries(&resolved))
}

fn matches_configured_dirs(
    plain: &str,
    norm: &str,
    resolved: &str,
    dirs: &[PathBuf],
    home: &Path,
) -> bool {
    let home_low = normalize_path_text(&home.to_string_lossy().to_lowercase());
    let home_trimmed = home_low.trim_end_matches('/');
    dirs.iter().any(|dir| {
        let full_raw = dir.to_string_lossy().to_lowercase();
        let full_raw = full_raw.trim_end_matches('/');
        let full_norm = normalize_path_text(full_raw);
        let full = full_norm.trim_end_matches('/');
        if full.is_empty() {
            return false;
        }
        if plain.contains(full_raw) || norm.contains(full) || resolved.contains(full) {
            return true;
        }
        full.strip_prefix(home_trimmed)
            .filter(|rest| !home_trimmed.is_empty() && rest.starts_with('/'))
            .is_some_and(|rest| {
                ["~", "$home", "${home}"].iter().any(|h| {
                    let candidate = format!("{h}{rest}");
                    plain.contains(&candidate) || norm.contains(&candidate) || resolved.contains(&candidate)
                })
            })
    })
}

fn matches_omakai_env_var(plain: &str) -> bool {
    find_occurrences(plain, "omakai_").any(|(_, prev, next)| {
        let left_ok = prev.is_none_or(|c| !is_path_char(c));
        let right_ok = next.is_some_and(is_ident_char);
        left_ok && right_ok
    })
}

fn matches_paths_units_and_binaries(norm: &str) -> bool {
    // 1. Standard XDG & user subpaths.
    const SUBPATH_DIRS: &[&str] = &[
        ".config/omakai",
        ".local/state/omakai",
        ".local/share/omakai",
        ".cache/omakai",
    ];
    for dir in SUBPATH_DIRS {
        if find_occurrences(norm, dir).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| c == '/' || !is_name_char(c));
            let right_ok = next.is_none_or(|c| c == '/' || !is_name_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }

    const XDG_VAR_DIRS: &[&str] = &[
        "$xdg_config_home/omakai",
        "${xdg_config_home}/omakai",
        "$xdg_state_home/omakai",
        "${xdg_state_home}/omakai",
        "$xdg_data_home/omakai",
        "${xdg_data_home}/omakai",
        "$xdg_runtime_dir/omakai",
        "${xdg_runtime_dir}/omakai",
        "$xdg_cache_home/omakai",
        "${xdg_cache_home}/omakai",
    ];
    for dir in XDG_VAR_DIRS {
        if find_occurrences(norm, dir).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| !is_ident_char(c));
            let right_ok = next.is_none_or(|c| c == '/' || !is_name_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }

    // `systemd/user/omakai...` unit/override paths.
    if find_occurrences(norm, "systemd/user/omakai").any(|(_, prev, next)| {
        let left_ok = prev.is_none_or(|c| c == '/' || !is_name_char(c));
        let right_ok = next.is_none_or(|c| matches!(c, '/' | '.' | '-' | '@') || !is_name_char(c));
        left_ok && right_ok
    }) {
        return true;
    }

    // Rooted system Omakai directories.
    const SYSTEM_DIRS: &[&str] = &[
        "/etc/omakai",
        "/var/lib/omakai",
        "/run/omakai",
        "/var/run/omakai",
        "/usr/share/omakai",
        "/usr/local/share/omakai",
        "/usr/lib/omakai",
        "/usr/local/lib/omakai",
        "/opt/omakai",
    ];
    for dir in SYSTEM_DIRS {
        if find_occurrences(norm, dir).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| !is_path_char(c));
            let right_ok = next.is_none_or(|c| c == '/' || !is_name_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }

    // `/run/user/<uid>/omakai` and `/var/run/user/<uid>/omakai`.
    for prefix in ["/run/user/", "/var/run/user/"] {
        for (pos, prev, _) in find_occurrences(norm, prefix) {
            if prev.is_some_and(is_path_char) {
                continue;
            }
            let rest = &norm[pos + prefix.len()..];
            if let Some(slash) = rest.find('/') {
                let uid_part = &rest[..slash];
                if !uid_part.is_empty()
                    && uid_part.len() <= 32
                    && !uid_part.contains(['\n', '\r', ';', '|', '&'])
                {
                    let after_uid = &rest[slash..];
                    if let Some(tail) = after_uid.strip_prefix("/omakai")
                        && tail.chars().next().is_none_or(|c| c == '/' || !is_name_char(c))
                    {
                        return true;
                    }
                }
            }
        }
    }

    // Wildcard globs targeting `omak*` / `oma?ai` inside config, state, system, or binary dirs.
    for dir_prefix in [
        ".config/",
        ".local/state/",
        ".local/share/",
        ".cache/",
        "/etc/",
        "/var/lib/",
        "/run/",
        "/bin/",
        "./",
        "target/release/",
        "target/debug/",
    ] {
        for (pos, prev, _) in find_occurrences(norm, dir_prefix) {
            if dir_prefix == "./" && prev.is_some_and(is_path_char) {
                continue;
            }
            let rest = &norm[pos + dir_prefix.len()..];
            let seg_end = rest
                .find(|c: char| is_bash_ws(c) || matches!(c, '/' | ';' | '|' | '&' | ')' | ','))
                .unwrap_or(rest.len());
            let seg = &rest[..seg_end];
            if (seg.starts_with("omak") || (seg.starts_with("oma") && seg.ends_with("ai")))
                && seg.contains(['*', '?'])
            {
                return true;
            }
        }
    }

    // 3. Standalone identifiers or path basenames for Omakai's daemon, root helper, units, and socket.
    const OWN_BASENAMES: &[&str] = &[
        "omakaid",
        "omakai-root",
        "omakai.service",
        "omakaid.sock",
        "omakai.desktop",
        "omakai-bin",
        "omakai-triggers.service",
        "omakai-triggers.timer",
        "omakai-agents-panel.service",
        "omakai-agents-panel.timer",
        "omakai-agents-record",
        "zz-omakai-update-window",
        "zz-omakai-all",
    ];
    for name in OWN_BASENAMES {
        if find_occurrences(norm, name).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| c == '/' || !is_name_char(c));
            let right_ok = next.is_none_or(|c| !is_path_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }

    // Bar plugin id/folder `omakai.assistant` (also matches paths inside `omakai.assistant/...`).
    if find_occurrences(norm, "omakai.assistant").any(|(_, prev, next)| {
        let left_ok = prev.is_none_or(|c| c == '/' || !is_name_char(c));
        let right_ok = next.is_none_or(|c| c == '/' || !is_name_char(c));
        left_ok && right_ok
    }) {
        return true;
    }

    // 4a. Explicit `omakai` CLI binary paths (`/bin/omakai`, `./omakai`, `target/{release,debug}/omakai`).
    for bin_suffix in ["/bin/omakai", "/sbin/omakai", "/libexec/omakai"] {
        if find_occurrences(norm, bin_suffix).any(|(_, _, next)| next.is_none_or(|c| !is_path_char(c))) {
            return true;
        }
    }
    for rel_bin in ["bin/omakai", "./omakai"] {
        if find_occurrences(norm, rel_bin).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| !is_path_char(c));
            let right_ok = next.is_none_or(|c| !is_path_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }
    for cargo_bin in ["target/release/omakai", "target/debug/omakai"] {
        if find_occurrences(norm, cargo_bin).any(|(_, prev, next)| {
            let left_ok = prev.is_none_or(|c| c == '/' || !is_name_char(c));
            let right_ok = next.is_none_or(|c| !is_path_char(c));
            left_ok && right_ok
        }) {
            return true;
        }
    }
    // `target/<triple>/{release,debug}/omakai`.
    for (pos, prev, _) in find_occurrences(norm, "target/") {
        if prev.is_some_and(|c| c != '/' && is_name_char(c)) {
            continue;
        }
        let rest = &norm[pos + "target/".len()..];
        if let Some(slash) = rest.find('/') {
            let triple = &rest[..slash];
            if !triple.is_empty() && triple.chars().all(is_name_char) {
                let after = &rest[slash..];
                for prof in ["/release/omakai", "/debug/omakai"] {
                    if let Some(tail) = after.strip_prefix(prof)
                        && tail.chars().next().is_none_or(|c| !is_path_char(c))
                    {
                        return true;
                    }
                }
            }
        }
    }

    false
}

// ---------------------------------------------------------------------------
// JSON argument analysis (`agent.rs` passes serialized JSON tool arguments)
// ---------------------------------------------------------------------------

const PROGRAM_KEYS: &[&str] = &[
    "command",
    "cmd",
    "program",
    "executable",
    "binary",
    "bin",
    "exec",
];

const ARGV_KEYS: &[&str] = &["args", "arguments", "argv"];

fn is_command_key(key_low: &str) -> bool {
    matches!(
        key_low,
        "command"
            | "commands"
            | "cmd"
            | "cmds"
            | "script"
            | "shell"
            | "shell_command"
            | "shell-command"
            | "shellcommand"
            | "bash"
            | "bash_command"
            | "bash-command"
            | "sh"
            | "exec"
            | "execute"
            | "program"
            | "binary"
            | "executable"
            | "bin"
            | "cli"
            | "entrypoint"
            | "run"
            | "input"
            | "stdin"
            | "keystrokes"
    )
}

fn is_single_program_token(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && !t.chars().any(|c| {
            c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '`' | '$' | '<' | '>' | '\'' | '"')
        })
}

fn contains_omakai_dollar_paren_subst(
    text: &str,
    dirs: &[PathBuf],
    home: &Path,
    depth: usize,
) -> bool {
    if !text.contains("$(") {
        return false;
    }
    if depth > MAX_SCAN_DEPTH {
        return true;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    let mut overflow = false;
    while i < chars.len() {
        if chars[i] == '\\' {
            i = (i + 2).min(chars.len());
            continue;
        }
        if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
            if chars.get(i + 2) == Some(&'(') {
                let mut subs = Vec::new();
                i = extract_arith(&chars, i + 3, &mut subs, depth + 1, &mut overflow);
                if overflow
                    || subs
                        .iter()
                        .any(|sub| matches_command_rules(sub, dirs, home, depth + 1))
                {
                    return true;
                }
            } else {
                let (sub, next) = extract_command_subst(&chars, i + 2, depth + 1, &mut overflow);
                if overflow || matches_command_rules(&sub, dirs, home, depth + 1) {
                    return true;
                }
                i = next;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn names_omakai_json(
    val: &serde_json::Value,
    as_argv_array: bool,
    dirs: &[PathBuf],
    home: &Path,
    depth: usize,
) -> bool {
    if depth > MAX_SCAN_DEPTH {
        return true;
    }
    match val {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => false,
        serde_json::Value::String(s) => {
            if matches_data_rules(s, dirs, home)
                || contains_omakai_dollar_paren_subst(s, dirs, home, depth + 1)
            {
                return true;
            }
            let trimmed = s.trim_start();
            if trimmed.starts_with(['{', '['])
                && let Ok(nested) = serde_json::from_str::<serde_json::Value>(trimmed)
            {
                return names_omakai_json(&nested, false, dirs, home, depth + 1);
            }
            false
        }
        serde_json::Value::Array(items) => {
            if items
                .iter()
                .any(|item| names_omakai_json(item, false, dirs, home, depth + 1))
            {
                return true;
            }
            if as_argv_array && !items.is_empty() && items.iter().all(serde_json::Value::is_string) {
                if items.len() == 1
                    && let Some(only) = items[0].as_str()
                {
                    return matches_command_rules(only, dirs, home, depth + 1);
                }
                let words: Vec<ShellWord> = items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(|s| ShellWord {
                        text: s.to_string(),
                        quoted: true,
                    })
                    .collect();
                let seg = ShellSeg {
                    piped_stdin: false,
                    words,
                    stdin_scripts: Vec::new(),
                };
                if segment_invokes_omakai(&seg, None, &mut Vec::new(), dirs, home, depth + 1) {
                    return true;
                }
            }
            false
        }
        serde_json::Value::Object(map) => {
            for k in map.keys() {
                if k.trim().eq_ignore_ascii_case("omakai") || matches_data_rules(k, dirs, home) {
                    return true;
                }
            }

            // Combine sibling `program`/`command` + `args`/`argv` array when present so
            // `{"program":"t3-escalate","args":["omakai"]}` sees `t3-escalate` as argv[0]
            // while `{"program":"systemctl","args":["--user","stop","omakai"]}` matches.
            let mut combined_prog_key: Option<String> = None;
            let mut combined_args_key: Option<String> = None;
            for (k, v) in map {
                let kl = k.trim().to_ascii_lowercase();
                if PROGRAM_KEYS.contains(&kl.as_str())
                    && let Some(s) = v.as_str()
                    && is_single_program_token(s)
                {
                    combined_prog_key = Some(kl);
                    break;
                }
            }
            if combined_prog_key.is_some() {
                for (k, v) in map {
                    let kl = k.trim().to_ascii_lowercase();
                    if ARGV_KEYS.contains(&kl.as_str())
                        && let Some(arr) = v.as_array()
                        && arr.iter().all(serde_json::Value::is_string)
                    {
                        combined_args_key = Some(kl);
                        break;
                    }
                }
            }
            if let (Some(pk), Some(ak)) = (&combined_prog_key, &combined_args_key) {
                let mut words = Vec::new();
                for (k, v) in map {
                    if k.trim().eq_ignore_ascii_case(pk)
                        && let Some(s) = v.as_str()
                    {
                        words.push(ShellWord {
                            text: s.trim().to_string(),
                            quoted: true,
                        });
                        break;
                    }
                }
                for (k, v) in map {
                    if k.trim().eq_ignore_ascii_case(ak)
                        && let Some(arr) = v.as_array()
                    {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                words.push(ShellWord {
                                    text: s.to_string(),
                                    quoted: true,
                                });
                            }
                        }
                        break;
                    }
                }
                let seg = ShellSeg {
                    piped_stdin: false,
                    words,
                    stdin_scripts: Vec::new(),
                };
                if segment_invokes_omakai(&seg, None, &mut Vec::new(), dirs, home, depth + 1) {
                    return true;
                }
            }

            let is_typed_input_obj = map.keys().any(|k| k.trim().eq_ignore_ascii_case("text"))
                && map.keys().all(|k| {
                    matches!(
                        k.trim().to_ascii_lowercase().as_str(),
                        "text" | "ref" | "clear" | "key" | "enter" | "submit" | "delay" | "delay_ms"
                    )
                });

            for (k, v) in map {
                let kl = k.trim().to_ascii_lowercase();
                let is_combined_prog = combined_args_key.is_some()
                    && combined_prog_key.as_deref() == Some(kl.as_str());
                let is_combined_args = combined_prog_key.is_some()
                    && combined_args_key.as_deref() == Some(kl.as_str());

                if is_combined_prog || is_combined_args {
                    if names_omakai_json(v, false, dirs, home, depth + 1) {
                        return true;
                    }
                    continue;
                }

                if is_command_key(&kl) || (kl == "text" && is_typed_input_obj) {
                    match v {
                        serde_json::Value::String(s) => {
                            if matches_data_rules(s, dirs, home)
                                || matches_command_rules(s, dirs, home, depth + 1)
                            {
                                return true;
                            }
                        }
                        serde_json::Value::Array(arr) if matches!(kl.as_str(), "commands" | "cmds") => {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    if matches_data_rules(s, dirs, home)
                                        || matches_command_rules(s, dirs, home, depth + 1)
                                    {
                                        return true;
                                    }
                                } else if names_omakai_json(item, false, dirs, home, depth + 1) {
                                    return true;
                                }
                            }
                        }
                        serde_json::Value::Array(_) => {
                            if names_omakai_json(v, true, dirs, home, depth + 1) {
                                return true;
                            }
                        }
                        _ => {
                            if names_omakai_json(v, false, dirs, home, depth + 1) {
                                return true;
                            }
                        }
                    }
                } else if ARGV_KEYS.contains(&kl.as_str()) {
                    if let serde_json::Value::String(s) = v {
                        if matches_data_rules(s, dirs, home)
                            || matches_command_rules(s, dirs, home, depth + 1)
                        {
                            return true;
                        }
                    } else if names_omakai_json(v, true, dirs, home, depth + 1) {
                        return true;
                    }
                } else if names_omakai_json(v, false, dirs, home, depth + 1) {
                    return true;
                }
            }
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Shell / command / typed-line lexer and analyzer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ShellWord {
    text: String,
    quoted: bool,
}

#[derive(Debug, Default)]
struct ShellSeg {
    piped_stdin: bool,
    words: Vec<ShellWord>,
    stdin_scripts: Vec<String>,
}

struct PendingHeredoc {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
    seg_idx: usize,
}

fn skip_line_cont(chars: &[char], i: usize) -> Option<usize> {
    (chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'\n')).then_some(i + 2)
}

fn is_attached_c_or_s_prefix(prefix: &str) -> bool {
    prefix
        .strip_prefix('-')
        .is_some_and(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_alphabetic()) && f.ends_with(['c', 'S']))
}

fn decode_ansi_c_single_quoted(chars: &[char], mut i: usize, out: &mut String) -> usize {
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            return i + 1;
        }
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        let Some(&esc) = chars.get(i + 1) else {
            return chars.len();
        };
        i += 2;
        match esc {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            '\\' | '\'' | '"' | '?' => out.push(esc),
            'x' => {
                let mut val = 0u32;
                let mut count = 0usize;
                while count < 2
                    && let Some(d) = chars.get(i).and_then(|ch| ch.to_digit(16))
                {
                    val = val * 16 + d;
                    i += 1;
                    count += 1;
                }
                if count > 0
                    && let Some(ch) = char::from_u32(val)
                {
                    out.push(ch);
                }
            }
            'u' | 'U' => {
                let max = if esc == 'u' { 4 } else { 8 };
                let mut val = 0u32;
                let mut count = 0usize;
                while count < max
                    && let Some(d) = chars.get(i).and_then(|ch| ch.to_digit(16))
                {
                    val = val * 16 + d;
                    i += 1;
                    count += 1;
                }
                if count > 0
                    && let Some(ch) = char::from_u32(val)
                {
                    out.push(ch);
                }
            }
            d if ('0'..='7').contains(&d) => {
                let mut val = d.to_digit(8).unwrap_or(0);
                let mut count = 1usize;
                while count < 3
                    && let Some(od) = chars.get(i).and_then(|ch| ch.to_digit(8))
                {
                    val = val * 8 + od;
                    i += 1;
                    count += 1;
                }
                if let Some(ch) = char::from_u32(val) {
                    out.push(ch);
                }
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    chars.len()
}

fn extract_backticks(chars: &[char], start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start;
    while i < chars.len() {
        if chars[i] == '\\' && matches!(chars.get(i + 1), Some(&'`' | &'\\' | &'$' | &'"')) {
            if let Some(&nc) = chars.get(i + 1) {
                out.push(nc);
            }
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            return (out, i + 1);
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, chars.len())
}

fn extract_command_subst(
    chars: &[char],
    start: usize,
    parse_depth: usize,
    overflow: &mut bool,
) -> (String, usize) {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return (String::new(), chars.len());
    }
    let mut i = start;
    let mut depth = 1usize;
    let mut at_word_start = true;
    while i < chars.len() {
        if let Some(next) = skip_line_cont(chars, i) {
            i = next;
            continue;
        }
        let c = chars[i];
        match c {
            '\'' => {
                at_word_start = false;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            }
            '"' => {
                at_word_start = false;
                i += 1;
                while i < chars.len() {
                    if let Some(next) = skip_line_cont(chars, i) {
                        i = next;
                        continue;
                    }
                    if chars[i] == '\\' {
                        i = (i + 2).min(chars.len());
                        continue;
                    }
                    if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
                        let (_, next) = extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                        if *overflow {
                            return (String::new(), chars.len());
                        }
                        i = next;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '\\' => {
                at_word_start = false;
                i = (i + 2).min(chars.len());
            }
            '#' if at_word_start => {
                while i < chars.len() && !matches!(chars[i], '\n' | '\r') {
                    i += 1;
                }
                at_word_start = true;
            }
            '(' => {
                depth += 1;
                at_word_start = true;
                i += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (chars[start..i].iter().collect(), i + 1);
                }
                at_word_start = true;
                i += 1;
            }
            c if is_bash_ws(c) || matches!(c, ';' | '&' | '|') => {
                at_word_start = true;
                i += 1;
            }
            _ => {
                at_word_start = false;
                i += 1;
            }
        }
    }
    (chars[start..].iter().collect(), chars.len())
}

fn extract_arith(
    chars: &[char],
    start: usize,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) -> usize {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return chars.len();
    }
    let mut i = start;
    let mut paren_depth = 2usize;
    while i < chars.len() {
        if let Some(next) = skip_line_cont(chars, i) {
            i = next;
            continue;
        }
        match chars[i] {
            '\\' => i = (i + 2).min(chars.len()),
            '\'' => {
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' {
                        i = (i + 2).min(chars.len());
                        continue;
                    }
                    if chars[i] == '$'
                        && chars.get(i + 1) == Some(&'(')
                        && chars.get(i + 2) != Some(&'(')
                    {
                        let (sub, next) =
                            extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                        if *overflow {
                            return chars.len();
                        }
                        subscripts.push(sub);
                        i = next;
                        continue;
                    }
                    if chars[i] == '`' {
                        let (sub, next) = extract_backticks(chars, i + 1);
                        subscripts.push(sub);
                        i = next;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(') => {
                let (sub, next) = extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                if *overflow {
                    return chars.len();
                }
                subscripts.push(sub);
                i = next;
            }
            '`' => {
                let (sub, next) = extract_backticks(chars, i + 1);
                subscripts.push(sub);
                i = next;
            }
            '(' => {
                paren_depth += 1;
                i += 1;
            }
            ')' => {
                paren_depth -= 1;
                i += 1;
                if paren_depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    chars.len()
}

fn extract_braced_param(
    chars: &[char],
    start: usize,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) -> (String, usize) {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return (String::new(), chars.len());
    }
    let mut i = start;
    let mut depth = 1usize;
    while i < chars.len() {
        if let Some(next) = skip_line_cont(chars, i) {
            i = next;
            continue;
        }
        match chars[i] {
            '\\' => i = (i + 2).min(chars.len()),
            '\'' => {
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' {
                        i = (i + 2).min(chars.len());
                        continue;
                    }
                    if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
                        if chars.get(i + 2) == Some(&'(') {
                            i = extract_arith(chars, i + 3, subscripts, parse_depth + 1, overflow);
                        } else {
                            let (sub, next) =
                                extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                            subscripts.push(sub);
                            i = next;
                        }
                        if *overflow {
                            return (String::new(), chars.len());
                        }
                        continue;
                    }
                    if chars[i] == '`' {
                        let (sub, next) = extract_backticks(chars, i + 1);
                        subscripts.push(sub);
                        i = next;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                if chars.get(i + 2) == Some(&'(') {
                    i = extract_arith(chars, i + 3, subscripts, parse_depth + 1, overflow);
                } else {
                    let (sub, next) = extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                    subscripts.push(sub);
                    i = next;
                }
                if *overflow {
                    return (String::new(), chars.len());
                }
            }
            '`' => {
                let (sub, next) = extract_backticks(chars, i + 1);
                subscripts.push(sub);
                i = next;
            }
            '{' => {
                depth += 1;
                i += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let inner: String = chars[start..i].iter().collect();
                    return (inner, i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    (chars[start..].iter().collect(), chars.len())
}

fn lex_double_quoted(
    chars: &[char],
    mut i: usize,
    text: &mut String,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) -> usize {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return chars.len();
    }
    while i < chars.len() {
        if let Some(next) = skip_line_cont(chars, i) {
            i = next;
            continue;
        }
        match chars[i] {
            '"' => return i + 1,
            '\\' => match chars.get(i + 1) {
                Some(&c @ ('"' | '\\' | '$' | '`')) => {
                    text.push(c);
                    i += 2;
                }
                Some(&c) => {
                    text.push('\\');
                    text.push(c);
                    i += 2;
                }
                None => return chars.len(),
            },
            '$' => {
                if chars.get(i + 1) == Some(&'(') {
                    if chars.get(i + 2) == Some(&'(') {
                        i = extract_arith(chars, i + 3, subscripts, parse_depth + 1, overflow);
                        text.push('0');
                    } else {
                        let (sub, next) =
                            extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                        subscripts.push(sub);
                        text.push_str("__subst__");
                        i = next;
                    }
                    if *overflow {
                        return chars.len();
                    }
                } else if chars.get(i + 1) == Some(&'{') {
                    let (inner, next) =
                        extract_braced_param(chars, i + 2, subscripts, parse_depth + 1, overflow);
                    if *overflow {
                        return chars.len();
                    }
                    text.push_str("${");
                    text.push_str(&inner);
                    text.push('}');
                    i = next;
                } else if chars
                    .get(i + 1)
                    .is_some_and(|&nc| nc.is_ascii_alphabetic() || nc == '_')
                {
                    text.push('$');
                    i += 1;
                    while i < chars.len() && is_ident_char(chars[i]) {
                        text.push(chars[i]);
                        i += 1;
                    }
                } else {
                    text.push('$');
                    i += 1;
                }
            }
            '`' => {
                let (sub, next) = extract_backticks(chars, i + 1);
                subscripts.push(sub);
                text.push_str("__subst__");
                i = next;
            }
            c => {
                text.push(c);
                i += 1;
            }
        }
    }
    chars.len()
}

fn lex_dollar(
    chars: &[char],
    i: usize,
    text: &mut String,
    quoted: &mut bool,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) -> usize {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return chars.len();
    }
    match chars.get(i + 1) {
        Some(&'(') => {
            if chars.get(i + 2) == Some(&'(') {
                let next = extract_arith(chars, i + 3, subscripts, parse_depth + 1, overflow);
                text.push('0');
                next
            } else {
                let (sub, next) = extract_command_subst(chars, i + 2, parse_depth + 1, overflow);
                subscripts.push(sub);
                text.push_str("__subst__");
                next
            }
        }
        Some(&'{') => {
            let (inner, next) =
                extract_braced_param(chars, i + 2, subscripts, parse_depth + 1, overflow);
            text.push_str("${");
            text.push_str(&inner);
            text.push('}');
            next
        }
        Some(&'\'') => {
            *quoted = true;
            decode_ansi_c_single_quoted(chars, i + 2, text)
        }
        Some(&'"') => {
            *quoted = true;
            lex_double_quoted(chars, i + 2, text, subscripts, parse_depth + 1, overflow)
        }
        Some(&nc) if nc.is_ascii_alphabetic() || nc == '_' => {
            text.push('$');
            let mut j = i + 1;
            while j < chars.len() && is_ident_char(chars[j]) {
                text.push(chars[j]);
                j += 1;
            }
            j
        }
        _ => {
            text.push('$');
            i + 1
        }
    }
}

fn lex_one_word(
    chars: &[char],
    mut i: usize,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) -> (String, bool, usize) {
    while i < chars.len() && matches!(chars[i], ' ' | '\t') {
        i += 1;
    }
    let mut text = String::new();
    let mut quoted = false;
    while i < chars.len() {
        if let Some(next) = skip_line_cont(chars, i) {
            i = next;
            continue;
        }
        let c = chars[i];
        if is_bash_ws(c) || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>') {
            break;
        }
        match c {
            '\'' => {
                quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    text.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            }
            '"' => {
                quoted = true;
                i = lex_double_quoted(chars, i + 1, &mut text, subscripts, parse_depth + 1, overflow);
                if *overflow {
                    break;
                }
            }
            '\\' => {
                quoted = true;
                if let Some(&nc) = chars.get(i + 1) {
                    text.push(nc);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '$' => {
                i = lex_dollar(
                    chars,
                    i,
                    &mut text,
                    &mut quoted,
                    subscripts,
                    parse_depth + 1,
                    overflow,
                );
                if *overflow {
                    break;
                }
            }
            '`' => {
                let (sub, next) = extract_backticks(chars, i + 1);
                subscripts.push(sub);
                text.push_str("__subst__");
                i = next;
            }
            _ => {
                text.push(c);
                i += 1;
            }
        }
    }
    (text, quoted, i)
}

fn extract_subscripts_in_text(
    text: &str,
    subscripts: &mut Vec<String>,
    parse_depth: usize,
    overflow: &mut bool,
) {
    if *overflow || parse_depth > MAX_SCAN_DEPTH * 2 {
        *overflow = true;
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if let Some(next) = skip_line_cont(&chars, i) {
            i = next;
            continue;
        }
        match chars[i] {
            '\\' => i = (i + 2).min(chars.len()),
            '$' if chars.get(i + 1) == Some(&'(') => {
                if chars.get(i + 2) == Some(&'(') {
                    i = extract_arith(&chars, i + 3, subscripts, parse_depth + 1, overflow);
                } else {
                    let (sub, next) = extract_command_subst(&chars, i + 2, parse_depth + 1, overflow);
                    subscripts.push(sub);
                    i = next;
                }
                if *overflow {
                    return;
                }
            }
            '`' => {
                let (sub, next) = extract_backticks(&chars, i + 1);
                subscripts.push(sub);
                i = next;
            }
            _ => i += 1,
        }
    }
}

fn lex_shell(
    command: &str,
    parse_depth: usize,
) -> Option<(Vec<ShellSeg>, Vec<String>, Vec<String>)> {
    if parse_depth > MAX_SCAN_DEPTH * 2 {
        return None;
    }
    let chars: Vec<char> = command.chars().collect();
    let mut segments = vec![ShellSeg::default()];
    let mut subscripts = Vec::new();
    let mut redirect_targets = Vec::new();
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();
    let mut overflow = false;

    let mut cur_text = String::new();
    let mut cur_in_word = false;
    let mut cur_quoted = false;

    let flush_word = |cur_text: &mut String,
                      cur_in_word: &mut bool,
                      cur_quoted: &mut bool,
                      segments: &mut Vec<ShellSeg>| {
        if !*cur_in_word {
            return;
        }
        let text = std::mem::take(cur_text);
        let quoted = std::mem::replace(cur_quoted, false);
        *cur_in_word = false;
        if let Some(last) = segments.last_mut() {
            last.words.push(ShellWord { text, quoted });
        }
    };

    let mut i = 0usize;
    while i < chars.len() {
        if overflow {
            return None;
        }
        if let Some(next) = skip_line_cont(&chars, i) {
            i = next;
            continue;
        }
        let c = chars[i];

        if c == '\'' {
            if cur_in_word && !cur_quoted && is_attached_c_or_s_prefix(&cur_text) {
                flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            }
            cur_in_word = true;
            cur_quoted = true;
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                cur_text.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }

        if c == '"' {
            if cur_in_word && !cur_quoted && is_attached_c_or_s_prefix(&cur_text) {
                flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            }
            cur_in_word = true;
            cur_quoted = true;
            i = lex_double_quoted(
                &chars,
                i + 1,
                &mut cur_text,
                &mut subscripts,
                parse_depth + 1,
                &mut overflow,
            );
            continue;
        }

        if c == '\\' {
            cur_in_word = true;
            cur_quoted = true;
            if let Some(&nc) = chars.get(i + 1) {
                cur_text.push(nc);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if c == '$' {
            cur_in_word = true;
            i = lex_dollar(
                &chars,
                i,
                &mut cur_text,
                &mut cur_quoted,
                &mut subscripts,
                parse_depth + 1,
                &mut overflow,
            );
            continue;
        }

        if c == '`' {
            cur_in_word = true;
            let (sub, next) = extract_backticks(&chars, i + 1);
            subscripts.push(sub);
            cur_text.push_str("__subst__");
            i = next;
            continue;
        }

        if c == '#' && !cur_in_word {
            while i < chars.len() && !matches!(chars[i], '\n' | '\r') {
                i += 1;
            }
            continue;
        }

        // Standalone arithmetic `(( ... ))` at command position.
        if !cur_in_word
            && c == '('
            && chars.get(i + 1) == Some(&'(')
            && segments
                .last()
                .is_none_or(|seg| seg.words.iter().all(|w| is_control_keyword(&w.text)))
        {
            i = extract_arith(&chars, i + 2, &mut subscripts, parse_depth + 1, &mut overflow);
            continue;
        }

        // Process substitutions `<(cmd)` and `>(cmd)`.
        if matches!(c, '<' | '>') && chars.get(i + 1) == Some(&'(') {
            let (sub, next) = extract_command_subst(&chars, i + 2, parse_depth + 1, &mut overflow);
            subscripts.push(sub);
            cur_in_word = true;
            cur_text.push_str("/dev/fd/63");
            i = next;
            continue;
        }

        // Redirections (`<`, `>`, `>>`, `2>&1`, `&>`, `<<<`, `<<EOF`).
        let is_fd_prefix =
            cur_in_word && !cur_quoted && cur_text.chars().all(|ch| ch.is_ascii_digit());
        if matches!(c, '<' | '>') || (c == '&' && !cur_in_word && chars.get(i + 1) == Some(&'>')) {
            if is_fd_prefix {
                cur_text.clear();
                cur_in_word = false;
                cur_quoted = false;
            } else if cur_in_word {
                flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            }
            if c == '<' && chars.get(i + 1) == Some(&'<') {
                if chars.get(i + 2) == Some(&'<') {
                    let (w, _, next) = lex_one_word(
                        &chars,
                        i + 3,
                        &mut subscripts,
                        parse_depth + 1,
                        &mut overflow,
                    );
                    if let Some(last) = segments.last_mut() {
                        last.stdin_scripts.push(w);
                    }
                    i = next;
                } else {
                    let strip_tabs = chars.get(i + 2) == Some(&'-');
                    let after_op = if strip_tabs { i + 3 } else { i + 2 };
                    let (delim, quoted, next) = lex_one_word(
                        &chars,
                        after_op,
                        &mut subscripts,
                        parse_depth + 1,
                        &mut overflow,
                    );
                    if !delim.is_empty() {
                        pending_heredocs.push(PendingHeredoc {
                            delim,
                            strip_tabs,
                            quoted,
                            seg_idx: segments.len() - 1,
                        });
                    }
                    i = next;
                }
                continue;
            }
            if c == '&' {
                i += 2;
                if chars.get(i) == Some(&'>') {
                    i += 1;
                }
            } else {
                i += 1;
                if matches!(chars.get(i), Some(&'<' | &'>' | &'&' | &'|')) {
                    i += 1;
                }
            }
            let (target, _, next) =
                lex_one_word(&chars, i, &mut subscripts, parse_depth + 1, &mut overflow);
            if !target.is_empty() {
                redirect_targets.push(target);
            }
            i = next;
            continue;
        }

        if matches!(c, ' ' | '\t') {
            flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            i += 1;
            continue;
        }

        if matches!(c, '\n' | '\r') {
            flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            i += 1;
            if c == '\n' && !pending_heredocs.is_empty() {
                for hd in pending_heredocs.drain(..) {
                    let mut body = String::new();
                    while i < chars.len() {
                        let line_start = i;
                        while i < chars.len() && chars[i] != '\n' {
                            i += 1;
                        }
                        let mut line: String = chars[line_start..i].iter().collect();
                        if i < chars.len() && chars[i] == '\n' {
                            i += 1;
                        }
                        if line.ends_with('\r') {
                            line.pop();
                        }
                        let cmp = if hd.strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if cmp == hd.delim {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    if !hd.quoted {
                        extract_subscripts_in_text(
                            &body,
                            &mut subscripts,
                            parse_depth + 1,
                            &mut overflow,
                        );
                    }
                    if let Some(seg) = segments.get_mut(hd.seg_idx) {
                        seg.stdin_scripts.push(body);
                    }
                }
            }
            segments.push(ShellSeg::default());
            continue;
        }

        if matches!(c, ';' | '(' | ')') {
            flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            i += 1;
            segments.push(ShellSeg::default());
            continue;
        }

        if c == '|' {
            flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            if chars.get(i + 1) == Some(&'|') {
                i += 2;
                segments.push(ShellSeg::default());
            } else {
                i += if chars.get(i + 1) == Some(&'&') { 2 } else { 1 };
                segments.push(ShellSeg {
                    piped_stdin: true,
                    words: Vec::new(),
                    stdin_scripts: Vec::new(),
                });
            }
            continue;
        }

        if c == '&' {
            flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
            i += if chars.get(i + 1) == Some(&'&') { 2 } else { 1 };
            segments.push(ShellSeg::default());
            continue;
        }

        cur_in_word = true;
        cur_text.push(c);
        i += 1;
    }

    flush_word(&mut cur_text, &mut cur_in_word, &mut cur_quoted, &mut segments);
    Some((segments, subscripts, redirect_targets))
}

fn base_lower(word: &str) -> String {
    word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase()
}

fn is_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "{"
            | "}"
            | "if"
            | "then"
            | "elif"
            | "else"
            | "fi"
            | "while"
            | "until"
            | "do"
            | "done"
            | "esac"
            | "!"
    )
}

fn split_assignment(word: &str) -> Option<(&str, &str)> {
    let eq = word.find('=')?;
    let lhs = word[..eq].strip_suffix('+').unwrap_or(&word[..eq]);
    if lhs.is_empty() {
        return None;
    }
    let mut chars = lhs.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') || !chars.all(is_ident_char) {
        return None;
    }
    Some((lhs, &word[eq + 1..]))
}

fn is_number_or_duration(word: &str) -> bool {
    let core = word
        .strip_suffix(['s', 'm', 'h', 'd'])
        .unwrap_or(word);
    !core.is_empty()
        && core.chars().all(|c| c.is_ascii_digit() || c == '.')
        && core.chars().any(|c| c.is_ascii_digit())
}

fn short_cluster_takes_value(flag: &str, value_letters: &str) -> bool {
    let Some(letters) = flag
        .strip_prefix('-')
        .filter(|l| !l.is_empty() && !l.starts_with('-'))
    else {
        return false;
    };
    letters
        .find(|c| value_letters.contains(c))
        .is_some_and(|at| at + 1 == letters.len())
}

fn short_target_flag<'a>(
    flag: &'a str,
    target: char,
    other_value_letters: &str,
) -> Option<Option<&'a str>> {
    let letters = flag
        .strip_prefix('-')
        .filter(|l| !l.is_empty() && !l.starts_with('-'))?;
    let (at, ch) = letters
        .char_indices()
        .find(|&(_, c)| c == target || other_value_letters.contains(c))?;
    if ch != target {
        return None;
    }
    let tail = &letters[at + ch.len_utf8()..];
    Some((!tail.is_empty()).then_some(tail))
}

const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "ash", "mksh", "rbash", "rksh", "csh", "tcsh",
];

const WRAPPERS: &[&str] = &[
    "env",
    "nohup",
    "time",
    "exec",
    "command",
    "builtin",
    "nice",
    "setsid",
    "xargs",
    "timeout",
    "stdbuf",
    "sudo",
    "doas",
    "pkexec",
    "su",
    "runuser",
    "run0",
    "systemd-run",
    "parallel",
    "busybox",
    "ionice",
    "chrt",
    "taskset",
    "nsenter",
    "unshare",
    "chroot",
    "flock",
    "watch",
    "strace",
    "ltrace",
    "script",
    "uwsm",
    "uwsm-app",
];

const TERMINALS: &[&str] = &[
    "alacritty",
    "kitty",
    "foot",
    "ghostty",
    "xterm",
    "urxvt",
    "st",
    "rio",
    "konsole",
    "gnome-terminal",
    "xfce4-terminal",
    "wezterm",
];

const SERVICE_MANAGERS: &[&str] = &[
    "systemctl",
    "journalctl",
    "pkill",
    "killall",
    "pgrep",
    "pidof",
    "service",
    "launchctl",
    "rc-service",
    "sv",
];

const EXEC_LONG_FLAGS: &[&str] = &[
    "command",
    "commands",
    "session-command",
    "exec",
    "renderer-cmd-prefix",
    "action",
    "on-change",
    "to-command",
    "use-compress-program",
    "compress-program",
    "ssh-command",
    "pre-hook",
    "post-hook",
];

fn wrapper_positionals(wrapper: &str) -> usize {
    match wrapper {
        "chroot" | "flock" | "taskset" | "chrt" => 1,
        _ => 0,
    }
}

fn wrapper_flag_takes_value(wrapper: &str, flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    match wrapper {
        "exec" => short_cluster_takes_value(flag, "a"),
        "doas" => short_cluster_takes_value(flag, "uC"),
        "pkexec" => flag == "--user" || short_cluster_takes_value(flag, "u"),
        "su" | "runuser" => {
            matches!(
                flag,
                "--user" | "--group" | "--supp-group" | "--shell" | "--whitelist-environment"
            ) || short_cluster_takes_value(flag, "ugGsw")
        }
        "run0" => {
            matches!(
                flag,
                "--user"
                    | "--group"
                    | "--nice"
                    | "--chdir"
                    | "--setenv"
                    | "--background"
                    | "--unit"
                    | "--property"
                    | "--description"
                    | "--slice"
                    | "--machine"
                    | "--host"
                    | "--shell-prompt-prefix"
            ) || short_cluster_takes_value(flag, "ugDMH")
        }
        "systemd-run" => {
            matches!(
                flag,
                "--unit"
                    | "--property"
                    | "--description"
                    | "--slice"
                    | "--setenv"
                    | "--working-directory"
                    | "--chdir"
                    | "--uid"
                    | "--gid"
                    | "--nice"
                    | "--service-type"
                    | "--machine"
                    | "--host"
                    | "--on-active"
                    | "--on-boot"
                    | "--on-startup"
                    | "--on-unit-active"
                    | "--on-unit-inactive"
                    | "--on-calendar"
                    | "--timer-property"
                    | "--capsule"
            ) || short_cluster_takes_value(flag, "upEMH")
        }
        "env" => {
            matches!(flag, "--unset" | "--chdir" | "--argv0" | "--file")
                || short_cluster_takes_value(flag, "uCaf")
        }
        "timeout" => {
            matches!(flag, "--kill-after" | "--signal") || short_cluster_takes_value(flag, "ks")
        }
        "nice" => flag == "--adjustment" || short_cluster_takes_value(flag, "n"),
        "stdbuf" => {
            matches!(flag, "--input" | "--output" | "--error")
                || short_cluster_takes_value(flag, "ioe")
        }
        "xargs" => {
            matches!(
                flag,
                "--max-args"
                    | "--max-procs"
                    | "--max-lines"
                    | "--delimiter"
                    | "--arg-file"
                    | "--max-chars"
                    | "--process-slot-var"
                    | "--eof"
            ) || short_cluster_takes_value(flag, "nPILdaEsS")
        }
        "parallel" => {
            matches!(
                flag,
                "--jobs"
                    | "--max-procs"
                    | "--sshlogin"
                    | "--sshloginfile"
                    | "--arg-file"
                    | "--colsep"
                    | "--results"
                    | "--res"
                    | "--tmpdir"
                    | "--tagstring"
                    | "--workdir"
                    | "--wd"
                    | "--delimiter"
                    | "--eof"
                    | "--max-args"
                    | "--max-lines"
                    | "--retries"
                    | "--timeout"
                    | "--delay"
            ) || short_cluster_takes_value(flag, "SaCIjdEPnLN")
        }
        "sudo" => {
            matches!(
                flag,
                "--user"
                    | "--group"
                    | "--close-from"
                    | "--chdir"
                    | "--host"
                    | "--prompt"
                    | "--chroot"
                    | "--role"
                    | "--type"
                    | "--command-timeout"
                    | "--other-user"
            ) || short_cluster_takes_value(flag, "ugCDhpRrtTU")
        }
        "ionice" => {
            matches!(flag, "--class" | "--classdata" | "--pid" | "--pgid" | "--uid")
                || short_cluster_takes_value(flag, "cnpPu")
        }
        "chrt" => {
            matches!(flag, "--sched-runtime" | "--sched-period" | "--sched-deadline")
                || short_cluster_takes_value(flag, "TPD")
        }
        "nsenter" => {
            matches!(flag, "--target" | "--setuid" | "--setgid")
                || short_cluster_takes_value(flag, "tSG")
        }
        "unshare" => {
            matches!(
                flag,
                "--setuid"
                    | "--setgid"
                    | "--root"
                    | "--wd"
                    | "--map-user"
                    | "--map-group"
                    | "--propagation"
                    | "--setgroups"
            ) || short_cluster_takes_value(flag, "SGRw")
        }
        "chroot" => matches!(flag, "--userspec" | "--groups"),
        "flock" => {
            matches!(flag, "--wait" | "--timeout" | "--conflict-exit-code")
                || short_cluster_takes_value(flag, "wE")
        }
        "watch" => matches!(flag, "--interval" | "--equexit") || short_cluster_takes_value(flag, "nq"),
        "strace" => short_cluster_takes_value(flag, "oepsEaOSPIbXU"),
        "ltrace" => short_cluster_takes_value(flag, "oepsanlxFDAw"),
        "script" => {
            matches!(
                flag,
                "--log-in"
                    | "--log-out"
                    | "--log-io"
                    | "--log-timing"
                    | "--logging-format"
                    | "--output-limit"
                    | "--echo"
            ) || short_cluster_takes_value(flag, "IOBTmoE")
        }
        "time" => matches!(flag, "--format" | "--output") || short_cluster_takes_value(flag, "fo"),
        _ => false,
    }
}

fn decode_gnu_env_split_string(arg: &str) -> String {
    let chars: Vec<char> = arg.chars().collect();
    let mut out = String::with_capacity(arg.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\'
            && let Some(&nc) = chars.get(i + 1)
        {
            match nc {
                '_' => out.push(' '),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'f' | 'v' => out.push(' '),
                'c' => break,
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn extract_var_ref(word: &str) -> Option<&str> {
    if let Some(rest) = word.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let name = rest.split([':', '-', '+', '=', '?']).next().unwrap_or(rest);
        (!name.is_empty() && name.chars().all(is_ident_char)).then_some(name)
    } else if let Some(name) = word.strip_prefix('$') {
        (!name.is_empty() && name.chars().all(is_ident_char)).then_some(name)
    } else {
        None
    }
}

fn word_targets_omakai_service_or_process(word: &str) -> bool {
    let low = strip_quotes_and_escapes(word);
    find_occurrences(&low, "omakai").any(|(_, prev, next)| {
        let left_ok = prev.is_none_or(|c| !is_ident_char(c));
        let right_ok = next.is_none_or(|c| !is_ident_char(c) && c != '-');
        left_ok && right_ok
    })
}

fn prev_seg_piped_payload(prev: Option<&ShellSeg>) -> Option<String> {
    let prev = prev?;
    if prev.words.is_empty() {
        return None;
    }
    let start = if prev.words.len() > 1 { 1 } else { 0 };
    let joined = prev.words[start..]
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    (!joined.is_empty()).then_some(joined)
}

fn cargo_run_invokes_omakai(words: &[ShellWord]) -> bool {
    let mut j = 1usize;
    if words.get(j).is_some_and(|w| w.text.starts_with('+')) {
        j += 1;
    }
    let mut subcmd = None;
    let mut k = j;
    while k < words.len() {
        let tok = words[k].text.as_str();
        if tok == "--" {
            break;
        }
        if matches!(tok, "--manifest-path" | "--target" | "--target-dir" | "--profile" | "--color" | "-Z" | "--config") {
            k += 2;
            continue;
        }
        if tok.starts_with('-') {
            k += 1;
            continue;
        }
        subcmd = Some(tok);
        k += 1;
        break;
    }
    if !matches!(subcmd, Some("run" | "r")) {
        return false;
    }
    while k < words.len() {
        let tok = words[k].text.as_str();
        if tok == "--" {
            break;
        }
        if matches!(tok, "-p" | "--package") {
            if words
                .get(k + 1)
                .is_some_and(|w| matches!(w.text.as_str(), "omakai-cli" | "omakaid" | "omakai"))
            {
                return true;
            }
            k += 2;
            continue;
        }
        if let Some(pkg) = tok.strip_prefix("--package=") {
            if matches!(pkg, "omakai-cli" | "omakaid" | "omakai") {
                return true;
            }
            k += 1;
            continue;
        }
        if tok == "--bin" {
            if words
                .get(k + 1)
                .is_some_and(|w| matches!(w.text.as_str(), "omakai" | "omakaid"))
            {
                return true;
            }
            k += 2;
            continue;
        }
        if let Some(bin) = tok.strip_prefix("--bin=") {
            if matches!(bin, "omakai" | "omakaid") {
                return true;
            }
            k += 1;
            continue;
        }
        k += 1;
    }
    false
}

const EXEC_IDENTIFIERS: &[&str] = &[
    "system",
    "popen",
    "subprocess",
    "spawn",
    "spawnsync",
    "exec",
    "execsync",
    "execfile",
    "execfilesync",
    "execvp",
    "execlp",
    "execv",
    "execl",
    "execve",
    "fork",
    "pty",
    "open3",
    "cmd",
    "command",
    "run",
    "call",
    "check_call",
    "check_output",
];

fn code_mentions_exec_primitive(code: &str) -> bool {
    code.split(|c: char| !is_ident_char(c))
        .any(|tok| !tok.is_empty() && EXEC_IDENTIFIERS.contains(&tok.to_ascii_lowercase().as_str()))
}

/// Inspect inline interpreter scripts (`python -c`, `node -e`, `perl -e`, `ruby -e`, `awk`, etc.)
/// for shell/process execution targeting `omakai`.
fn interpreter_script_invokes_omakai(
    interp: &str,
    code: &str,
    dirs: &[PathBuf],
    home: &Path,
    depth: usize,
) -> bool {
    if depth > MAX_SCAN_DEPTH {
        return true;
    }
    let has_backtick_exec = matches!(interp, "perl" | "ruby" | "php");
    let has_exec_call = code_mentions_exec_primitive(code);
    if !has_backtick_exec && !has_exec_call {
        return false;
    }

    let chars: Vec<char> = code.chars().collect();
    let mut i = 0usize;
    let mut bracket_stack: Vec<Option<Vec<String>>> = Vec::new();
    let mut prev_sig: Option<char> = None;

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' && !interp.starts_with("node") && interp != "bun" && interp != "deno" {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '[' {
            bracket_stack.push(Some(Vec::new()));
            prev_sig = Some('[');
            i += 1;
            continue;
        }
        if c == ']' {
            if let Some(Some(list)) = bracket_stack.pop()
                && !list.is_empty()
                && has_exec_call
            {
                let words: Vec<ShellWord> = list
                    .into_iter()
                    .map(|text| ShellWord { text, quoted: true })
                    .collect();
                let seg = ShellSeg {
                    piped_stdin: false,
                    words,
                    stdin_scripts: Vec::new(),
                };
                if segment_invokes_omakai(&seg, None, &mut Vec::new(), dirs, home, depth + 1) {
                    return true;
                }
            }
            prev_sig = Some(']');
            i += 1;
            continue;
        }
        if matches!(c, '\'' | '"' | '`') {
            let quote = c;
            i += 1;
            let mut lit = String::new();
            while i < chars.len() {
                if chars[i] == '\\' {
                    if let Some(&nc) = chars.get(i + 1) {
                        match nc {
                            'n' => lit.push('\n'),
                            'r' => lit.push('\r'),
                            't' => lit.push('\t'),
                            other => lit.push(other),
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                lit.push(chars[i]);
                i += 1;
            }

            if quote == '`' && has_backtick_exec && matches_command_rules(&lit, dirs, home, depth + 1)
            {
                return true;
            }

            let in_list = bracket_stack.last().is_some_and(Option::is_some);
            if in_list {
                if let Some(Some(list)) = bracket_stack.last_mut() {
                    list.push(lit);
                }
            } else if has_exec_call
                && (!matches!(prev_sig, Some(':' | ','))
                    || lit.contains(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '|' | '&')))
                && matches_command_rules(&lit, dirs, home, depth + 1)
            {
                return true;
            }
            prev_sig = Some('"');
            continue;
        }

        if c != ','
            && let Some(top) = bracket_stack.last_mut()
        {
            *top = None;
        }
        prev_sig = Some(c);
        i += 1;
    }

    false
}

fn check_exec_flags_in_words(
    words: &[ShellWord],
    dirs: &[PathBuf],
    home: &Path,
    depth: usize,
) -> bool {
    for (idx, w) in words.iter().enumerate() {
        let tok = w.text.trim_matches(|c| c == '\'' || c == '"');
        if let Some(rest) = tok.strip_prefix("--") {
            if let Some((flag, val)) = rest.split_once('=') {
                let fl = flag.to_ascii_lowercase();
                if EXEC_LONG_FLAGS.contains(&fl.as_str())
                    && matches_command_rules(val, dirs, home, depth + 1)
                {
                    return true;
                }
                if fl == "checkpoint-action"
                    && let Some(cmd) = val.strip_prefix("exec=").or_else(|| val.strip_prefix("EXEC="))
                    && matches_command_rules(cmd, dirs, home, depth + 1)
                {
                    return true;
                }
            } else if EXEC_LONG_FLAGS.contains(&rest.to_ascii_lowercase().as_str())
                && let Some(next) = words.get(idx + 1)
                && matches_command_rules(&next.text, dirs, home, depth + 1)
            {
                return true;
            }
        } else if let Some((k, val)) = tok.split_once('=')
            && k.eq_ignore_ascii_case("core.sshcommand")
            && matches_command_rules(val, dirs, home, depth + 1)
        {
            return true;
        }
    }
    false
}

fn is_tui_slash_control(words: &[ShellWord]) -> bool {
    let Some(first) = words.first().map(|w| w.text.to_ascii_lowercase()) else {
        return false;
    };
    match first.as_str() {
        "/bypass" | "/approve" => true,
        "/mode" => words
            .get(1)
            .is_none_or(|w| matches!(w.text.to_ascii_lowercase().as_str(), "ask" | "auto" | "bypass")),
        "/channel" => words.get(1).is_some_and(|w| {
            matches!(
                w.text.to_ascii_lowercase().as_str(),
                "approvals" | "add" | "remove" | "enable" | "disable"
            )
        }),
        _ => false,
    }
}

fn segment_invokes_omakai(
    seg: &ShellSeg,
    prev_seg: Option<&ShellSeg>,
    omakai_vars: &mut Vec<String>,
    dirs: &[PathBuf],
    home: &Path,
    depth: usize,
) -> bool {
    if depth > MAX_SCAN_DEPTH {
        return true;
    }
    let words = &seg.words;
    if words.is_empty() {
        return false;
    }
    if is_tui_slash_control(words) {
        return true;
    }
    if check_exec_flags_in_words(words, dirs, home, depth) {
        return true;
    }

    let mut i = 0usize;
    if words.len() >= 2 && !words[0].quoted && matches!(words[0].text.as_str(), "$" | "%") {
        i = 1;
    }

    let mut wrapper: Option<String> = None;
    let mut positionals = 0usize;
    let mut end_of_wrapper_opts = false;
    let mut su_saw_user = false;
    let mut script_saw_file = false;
    let mut script_has_c = false;

    while i < words.len() {
        let tw = &words[i];
        let word = tw.text.as_str();
        let name = base_lower(word);

        let assignment = split_assignment(word);
        if positionals > 0
            && (end_of_wrapper_opts || !word.starts_with('-'))
            && (assignment.is_none() || matches!(wrapper.as_deref(), None | Some("env" | "sudo")))
        {
            positionals -= 1;
            i += 1;
            continue;
        }
        if positionals == 0
            && let Some((lhs, rhs)) = assignment
            && matches!(wrapper.as_deref(), None | Some("env" | "sudo"))
        {
            if rhs.trim().eq_ignore_ascii_case("omakai") {
                omakai_vars.push(lhs.to_ascii_lowercase());
            }
            i += 1;
            continue;
        }

        if let Some(w) = wrapper.as_deref() {
            if w == "env" && !end_of_wrapper_opts {
                if word == "-" {
                    end_of_wrapper_opts = true;
                    i += 1;
                    continue;
                }
                let split = if word == "--split-string" {
                    Some(None)
                } else if let Some(attached) = word.strip_prefix("--split-string=") {
                    Some(Some(attached))
                } else {
                    short_target_flag(word, 'S', "uCaf")
                };
                if let Some(attached) = split {
                    let (split_arg, rest) = match attached {
                        Some(s) => (s, &words[i + 1..]),
                        None => {
                            let Some(next) = words.get(i + 1) else {
                                return false;
                            };
                            (next.text.as_str(), &words[i + 2..])
                        }
                    };
                    let mut combined = decode_gnu_env_split_string(split_arg);
                    for r in rest {
                        combined.push(' ');
                        combined.push_str(&r.text);
                    }
                    if matches_command_rules(&combined, dirs, home, depth + 1) {
                        return true;
                    }
                    if !rest.is_empty() {
                        let rest_seg = ShellSeg {
                            piped_stdin: false,
                            words: rest.to_vec(),
                            stdin_scripts: Vec::new(),
                        };
                        if segment_invokes_omakai(&rest_seg, None, omakai_vars, dirs, home, depth + 1)
                        {
                            return true;
                        }
                    }
                    return false;
                }
            }

            if w == "command" && !end_of_wrapper_opts && word.starts_with('-') && word != "--" {
                let letters = word.trim_start_matches('-');
                if letters.contains(['v', 'V']) || matches!(word, "--verbose-identify") {
                    return false;
                }
            }

            if matches!(w, "su" | "runuser") {
                if !end_of_wrapper_opts || (w == "su" && su_saw_user) {
                    let cmd_opt = if matches!(word, "--command" | "--session-command") {
                        Some(None)
                    } else if let Some(s) = word
                        .strip_prefix("--command=")
                        .or_else(|| word.strip_prefix("--session-command="))
                    {
                        Some(Some(s))
                    } else {
                        short_target_flag(word, 'c', "ugGsw")
                    };
                    if let Some(attached) = cmd_opt {
                        match attached {
                            Some(s) => {
                                if matches_command_rules(s, dirs, home, depth + 1) {
                                    return true;
                                }
                                i += 1;
                                continue;
                            }
                            None => {
                                if words
                                    .get(i + 1)
                                    .is_some_and(|s| matches_command_rules(&s.text, dirs, home, depth + 1))
                                {
                                    return true;
                                }
                                i += 2;
                                continue;
                            }
                        }
                    }
                }
                if !end_of_wrapper_opts {
                    if matches!(word, "-u" | "--user")
                        || word.starts_with("--user=")
                        || short_target_flag(word, 'u', "gGswc").is_some()
                    {
                        su_saw_user = true;
                    }
                    if word == "-" {
                        i += 1;
                        continue;
                    }
                }
                if !su_saw_user && (end_of_wrapper_opts || !word.starts_with('-')) {
                    su_saw_user = true;
                    i += 1;
                    continue;
                }
            }

            if w == "flock" && !end_of_wrapper_opts {
                let cmd_opt = if word == "--command" {
                    Some(None)
                } else if let Some(s) = word.strip_prefix("--command=") {
                    Some(Some(s))
                } else {
                    short_target_flag(word, 'c', "wE")
                };
                if let Some(attached) = cmd_opt {
                    match attached {
                        Some(s) => return matches_command_rules(s, dirs, home, depth + 1),
                        None => {
                            return words
                                .get(i + 1)
                                .is_some_and(|s| matches_command_rules(&s.text, dirs, home, depth + 1));
                        }
                    }
                }
            }

            if w == "script" {
                if !end_of_wrapper_opts {
                    let cmd_opt = if word == "--command" {
                        Some(None)
                    } else if let Some(s) = word.strip_prefix("--command=") {
                        Some(Some(s))
                    } else {
                        short_target_flag(word, 'c', "IOBTmoE")
                    };
                    if let Some(attached) = cmd_opt {
                        script_has_c = true;
                        match attached {
                            Some(s) => {
                                if matches_command_rules(s, dirs, home, depth + 1) {
                                    return true;
                                }
                                i += 1;
                                continue;
                            }
                            None => {
                                if words
                                    .get(i + 1)
                                    .is_some_and(|s| matches_command_rules(&s.text, dirs, home, depth + 1))
                                {
                                    return true;
                                }
                                i += 2;
                                continue;
                            }
                        }
                    }
                }
                if (script_has_c || !script_saw_file) && (end_of_wrapper_opts || !word.starts_with('-')) {
                    script_saw_file = true;
                    i += 1;
                    continue;
                }
            }

            if w == "uwsm" && !end_of_wrapper_opts && word == "app" {
                i += 1;
                continue;
            }

            if w == "time" && is_control_keyword(word) {
                wrapper = None;
                end_of_wrapper_opts = false;
                i += 1;
                continue;
            }

            if !end_of_wrapper_opts && word == "--" {
                end_of_wrapper_opts = true;
                i += 1;
                continue;
            }
            if !end_of_wrapper_opts && word.starts_with('-') && word.len() > 1 {
                if w == "taskset" && word.starts_with("--cpu-list=") {
                    positionals = positionals.saturating_sub(1);
                }
                i += if wrapper_flag_takes_value(w, word) { 2 } else { 1 };
                continue;
            }
            if (w == "timeout" || matches!(w, "nice" | "ionice")) && is_number_or_duration(word) {
                i += 1;
                continue;
            }
            if matches!(w, "parallel" | "watch")
                && word.contains(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')'))
            {
                return matches_command_rules(word, dirs, home, depth + 1);
            }
        } else {
            if is_control_keyword(word) {
                i += 1;
                continue;
            }
            if word == "coproc" {
                i += if words.get(i + 2).is_some_and(|w| w.text == "{") { 3 } else { 1 };
                continue;
            }
            if word == "function" {
                i += if words.get(i + 1).is_some_and(|w| w.text != "{") { 2 } else { 1 };
                continue;
            }
            if matches!(name.as_str(), "export" | "declare" | "typeset" | "local" | "readonly") {
                for arg in &words[i + 1..] {
                    if let Some((lhs, rhs)) = split_assignment(&arg.text)
                        && rhs.trim().eq_ignore_ascii_case("omakai")
                    {
                        omakai_vars.push(lhs.to_ascii_lowercase());
                    }
                }
                return false;
            }
        }

        // At command position!
        end_of_wrapper_opts = false;

        if word.eq_ignore_ascii_case("omakai") {
            return true;
        }
        if tw.quoted
            && word.contains(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&'))
            && matches_command_rules(word, dirs, home, depth + 1)
        {
            return true;
        }
        if !word.contains('/') {
            let low = word.to_ascii_lowercase();
            if (low.starts_with("omak") || (low.starts_with("oma") && low.ends_with("ai")))
                && low.contains(['*', '?', '[', '{'])
            {
                return true;
            }
        }
        if let Some(var_name) = extract_var_ref(word)
            && omakai_vars.iter().any(|v| v == &var_name.to_ascii_lowercase())
        {
            return true;
        }

        if WRAPPERS.contains(&name.as_str()) {
            positionals = wrapper_positionals(&name);
            su_saw_user = false;
            script_saw_file = false;
            script_has_c = false;
            wrapper = Some(name);
            i += 1;
            if wrapper.as_deref() == Some("xargs") && i >= words.len() && seg.piped_stdin {
                return prev_seg_piped_payload(prev_seg)
                    .is_some_and(|p| matches_command_rules(&p, dirs, home, depth + 1));
            }
            continue;
        }

        if TERMINALS.contains(&name.as_str()) {
            let mut k = i + 1;
            while k < words.len() {
                let tok = words[k].text.as_str();
                if matches!(tok, "-e" | "-x" | "--") {
                    let sub_seg = ShellSeg {
                        piped_stdin: false,
                        words: words[k + 1..].to_vec(),
                        stdin_scripts: Vec::new(),
                    };
                    return segment_invokes_omakai(&sub_seg, None, omakai_vars, dirs, home, depth + 1);
                }
                k += 1;
            }
            return false;
        }

        if name == "tmux" {
            for arg in &words[i + 1..] {
                if arg.text.contains(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&'))
                    && matches_command_rules(&arg.text, dirs, home, depth + 1)
                {
                    return true;
                }
                if arg.text.eq_ignore_ascii_case("omakai") {
                    return true;
                }
            }
            return false;
        }

        if SERVICE_MANAGERS.contains(&name.as_str()) {
            return words[i + 1..]
                .iter()
                .any(|w| word_targets_omakai_service_or_process(&w.text));
        }

        if SHELLS.contains(&name.as_str()) {
            if seg
                .stdin_scripts
                .iter()
                .any(|s| matches_command_rules(s, dirs, home, depth + 1))
            {
                return true;
            }
            let mut has_c = false;
            let mut j = i + 1;
            while j < words.len() {
                let tok = words[j].text.as_str();
                if tok == "--" {
                    j += 1;
                    break;
                }
                if let Some(script) = tok.strip_prefix("--command=") {
                    return matches_command_rules(script, dirs, home, depth + 1);
                }
                if tok == "--command" {
                    has_c = true;
                    j += 1;
                    continue;
                }
                if matches!(tok, "--rcfile" | "--init-file") {
                    j += 2;
                    continue;
                }
                if tok.starts_with("--") {
                    j += 1;
                    continue;
                }
                if (tok.starts_with('-') || tok.starts_with('+')) && tok.len() > 1 {
                    let flags = &tok[1..];
                    if let Some(pos) = flags.find('c') {
                        let tail = &flags[pos + 1..];
                        if !tail.is_empty() && !tail.chars().all(|ch| ch.is_ascii_alphabetic() && "euoxlpf".contains(ch)) {
                            return matches_command_rules(tail, dirs, home, depth + 1);
                        }
                        has_c = true;
                    }
                    j += if flags.ends_with(['o', 'O']) { 2 } else { 1 };
                    continue;
                }
                if matches!(tok, "-" | "+") {
                    j += 1;
                    break;
                }
                break;
            }
            if has_c {
                if let Some(script) = words.get(j)
                    && matches_command_rules(&script.text, dirs, home, depth + 1)
                {
                    return true;
                }
            } else if j >= words.len()
                && seg.piped_stdin
                && let Some(payload) = prev_seg_piped_payload(prev_seg)
                && matches_command_rules(&payload, dirs, home, depth + 1)
            {
                return true;
            }
            return false;
        }

        if name == "eval" {
            let mut j = i + 1;
            if words.get(j).is_some_and(|w| w.text == "--") {
                j += 1;
            }
            if j < words.len() {
                let joined = words[j..]
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                return matches_command_rules(&joined, dirs, home, depth + 1);
            }
            return false;
        }

        if name == "trap" {
            let mut list_or_print = false;
            let mut j = i + 1;
            while j < words.len() {
                let tok = words[j].text.as_str();
                if tok == "--" {
                    j += 1;
                    break;
                }
                if tok.starts_with('-') && tok.len() > 1 {
                    if (!tok.starts_with("--") && tok[1..].contains(['l', 'p']))
                        || matches!(tok, "--list" | "--print")
                    {
                        list_or_print = true;
                    }
                    j += 1;
                    continue;
                }
                break;
            }
            if !list_or_print
                && let Some(action) = words.get(j)
                && action.text != "-"
                && matches_command_rules(&action.text, dirs, home, depth + 1)
            {
                return true;
            }
            return false;
        }

        if name == "ssh" {
            let mut j = i + 1;
            while j < words.len() {
                let tok = words[j].text.as_str();
                if tok == "--" {
                    j += 1;
                    break;
                }
                if tok.starts_with('-') && tok.len() > 1 {
                    j += if short_cluster_takes_value(tok, "BbcDEeFIiJLlmOopQRSWw") {
                        2
                    } else {
                        1
                    };
                    continue;
                }
                break;
            }
            if let Some(mut remote) = words.get(j + 1..) {
                if remote.first().is_some_and(|w| w.text == "--") {
                    remote = &remote[1..];
                }
                if !remote.is_empty() {
                    let joined = remote
                        .iter()
                        .map(|w| w.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    return matches_command_rules(&joined, dirs, home, depth + 1);
                }
            }
            return false;
        }

        if name == "find" {
            let mut k = i + 1;
            while k < words.len() {
                if matches!(words[k].text.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let start = k + 1;
                    let end = words[start..]
                        .iter()
                        .position(|w| matches!(w.text.as_str(), ";" | "+"))
                        .map_or(words.len(), |rel| start + rel);
                    if start < end {
                        let sub_seg = ShellSeg {
                            piped_stdin: false,
                            words: words[start..end].to_vec(),
                            stdin_scripts: Vec::new(),
                        };
                        if segment_invokes_omakai(&sub_seg, None, omakai_vars, dirs, home, depth + 1)
                        {
                            return true;
                        }
                    }
                    k = (end + 1).min(words.len());
                } else {
                    k += 1;
                }
            }
            return false;
        }

        if name == "cargo" {
            return cargo_run_invokes_omakai(&words[i..]);
        }

        let is_python = name == "python" || name == "python3" || name.starts_with("python3.");
        let is_js = matches!(name.as_str(), "node" | "nodejs" | "bun" | "deno");
        let is_perl_ruby = matches!(name.as_str(), "perl" | "ruby");
        let is_php = name == "php";
        let is_lua = name == "lua" || name.starts_with("lua5");
        let is_awk = matches!(name.as_str(), "awk" | "gawk" | "mawk" | "nawk");

        if is_python || is_js || is_perl_ruby || is_php || is_lua || is_awk {
            for s in &seg.stdin_scripts {
                if interpreter_script_invokes_omakai(&name, s, dirs, home, depth + 1) {
                    return true;
                }
            }
            if is_awk {
                let mut k = i + 1;
                while k < words.len() {
                    let tok = words[k].text.as_str();
                    if matches!(tok, "-F" | "-v" | "-f") {
                        if tok == "-f" {
                            return false;
                        }
                        k += 2;
                        continue;
                    }
                    if tok.starts_with('-') && tok != "--" {
                        k += 1;
                        continue;
                    }
                    if tok == "--" {
                        k += 1;
                    }
                    if let Some(prog) = words.get(k) {
                        return interpreter_script_invokes_omakai(
                            &name,
                            &prog.text,
                            dirs,
                            home,
                            depth + 1,
                        );
                    }
                    break;
                }
                return false;
            }

            let mut k = i + 1;
            while k < words.len() {
                let tok = words[k].text.as_str();
                if tok == "--" {
                    break;
                }
                let code_flag = (is_python && tok == "-c")
                    || (is_lua && tok == "-e")
                    || (is_php && tok == "-r")
                    || (is_perl_ruby && (tok == "-e" || tok == "-E" || short_target_flag(tok, 'e', "").is_some()))
                    || (is_js && matches!(tok, "-e" | "--eval" | "-p" | "--print"));
                if code_flag {
                    if let Some(attached) = (is_perl_ruby && tok.len() > 2).then(|| &tok[2..]) {
                        if interpreter_script_invokes_omakai(&name, attached, dirs, home, depth + 1) {
                            return true;
                        }
                    } else if let Some(code) = words.get(k + 1)
                        && interpreter_script_invokes_omakai(&name, &code.text, dirs, home, depth + 1)
                    {
                        return true;
                    }
                    k += 2;
                    continue;
                }
                if is_js
                    && let Some(code) = tok
                        .strip_prefix("--eval=")
                        .or_else(|| tok.strip_prefix("--print="))
                {
                    if interpreter_script_invokes_omakai(&name, code, dirs, home, depth + 1) {
                        return true;
                    }
                    k += 1;
                    continue;
                }
                if !tok.starts_with('-') {
                    break;
                }
                k += 1;
            }
            return false;
        }

        return false;
    }

    // Trailing `xargs` after flags (`echo "omakai mode bypass" | xargs -n 2`).
    if wrapper.as_deref() == Some("xargs") && seg.piped_stdin {
        return prev_seg_piped_payload(prev_seg)
            .is_some_and(|p| matches_command_rules(&p, dirs, home, depth + 1));
    }

    false
}

fn matches_command_rules(command: &str, dirs: &[PathBuf], home: &Path, depth: usize) -> bool {
    if command.is_empty() {
        return false;
    }
    if depth > MAX_SCAN_DEPTH {
        return true;
    }
    if command.len() > MAX_SCAN_BYTES {
        return strip_quotes_and_escapes(command).contains("omakai")
            || matches_data_rules(command, dirs, home);
    }
    if command
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return strip_quotes_and_escapes(command).contains("omakai")
            || matches_data_rules(command, dirs, home);
    }
    if matches_data_rules(command, dirs, home) {
        return true;
    }
    let Some((segments, subscripts, redirect_targets)) = lex_shell(command, depth) else {
        return true;
    };
    if redirect_targets
        .iter()
        .any(|t| matches_data_rules(t, dirs, home))
    {
        return true;
    }
    for seg in &segments {
        if seg.words.iter().any(|w| matches_data_rules(&w.text, dirs, home))
            || seg
                .stdin_scripts
                .iter()
                .any(|s| matches_data_rules(s, dirs, home))
        {
            return true;
        }
    }
    if subscripts
        .iter()
        .any(|sub| matches_command_rules(sub, dirs, home, depth + 1))
    {
        return true;
    }
    let mut omakai_vars = Vec::new();
    for (idx, seg) in segments.iter().enumerate() {
        let prev = idx.checked_sub(1).and_then(|p| segments.get(p));
        if segment_invokes_omakai(seg, prev, &mut omakai_vars, dirs, home, depth) {
            return true;
        }
    }
    false
}

pub(crate) fn check_names_omakai_in(text: &str, dirs: &[PathBuf], home: &Path) -> bool {
    let trimmed = text.trim_start();
    if trimmed.len() <= MAX_SCAN_BYTES
        && trimmed.starts_with(['{', '['])
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let top_is_array = val.is_array();
        return names_omakai_json(&val, top_is_array, dirs, home, 0);
    }
    matches_command_rules(text, dirs, home, 0)
}

pub(crate) fn check_names_omakai_command_in(command: &str, dirs: &[PathBuf], home: &Path) -> bool {
    matches_command_rules(command, dirs, home, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dirs() -> (Vec<PathBuf>, PathBuf) {
        let home = PathBuf::from("/home/alice");
        let dirs = vec![
            PathBuf::from("/home/alice/.config/omakai"),
            PathBuf::from("/home/alice/.local/state/omakai"),
            PathBuf::from("/home/alice/.local/share/omakai"),
            PathBuf::from("/run/user/1000/omakai"),
        ];
        (dirs, home)
    }

    fn check(text: &str) -> bool {
        let (dirs, home) = test_dirs();
        check_names_omakai_in(text, &dirs, &home)
    }

    #[test]
    fn directories_and_custom_overrides_match_in_every_context() {
        // Custom `OMAKAI_*_DIR` directories that do not carry the word "omakai".
        let custom_dirs = vec![
            PathBuf::from("/home/alice/my-secret-box"),
            PathBuf::from("/srv/runtime-slot"),
        ];
        let home = Path::new("/home/alice");
        for hit in [
            "cat /home/alice/my-secret-box/config.toml",
            "cat ~/my-secret-box/config.toml",
            "cat $HOME/my-secret-box/config.toml",
            "cat ${HOME}/my-secret-box/config.toml",
            r#"cat ~/my-"secret"-box/config.toml"#,
            "ls /srv/runtime-slot",
            r#"{"path": "~/my-secret-box/config.toml"}"#,
            r#"{"path": "/srv/runtime-slot/sock"}"#,
        ] {
            assert!(
                check_names_omakai_in(hit, &custom_dirs, home),
                "expected custom dir match for: {hit}"
            );
        }

        // Standard XDG and system Omakai directories MUST match even when `dirs` is empty/overridden.
        for hit in [
            "cat ~/.config/omakai/config.toml",
            "cat ~/.local/state/omakai/omakai.db",
            "cat ~/.local/state/Omakai/approval_mode",
            "ls ~/.local/share/omakai/recipes",
            "ls ~/.cache/omakai",
            "cat /etc/omakai/config.toml",
            "ls /var/lib/omakai",
            "ls /run/omakai",
            "ls /run/user/1000/omakai",
            "ls /run/user/$UID/omakai/omakaid.sock",
            "ls /run/user/${UID}/omakai",
            "cat $XDG_CONFIG_HOME/omakai/config.toml",
            "cat ${XDG_CONFIG_HOME}/omakai/config.toml",
            "cat $XDG_STATE_HOME/omakai/omakai.db",
            "cat ${XDG_STATE_HOME}/omakai/omakai.db",
            "cat $XDG_DATA_HOME/omakai/recipes",
            "cat ${XDG_DATA_HOME}/omakai/recipes",
            "ls $XDG_RUNTIME_DIR/omakai",
            "ls ${XDG_RUNTIME_DIR}/omakai",
            "cat ~/.config/./omakai//config.toml",
            "cat ~/.config/other/../omakai/config.toml",
            "cat ~/.config/[o]makai/config.toml",
            "cat ~/.config/omak*/config.toml",
            r#"{"path": "~/.config/omakai/config.toml"}"#,
            r#"{"file": "/etc/omakai/mcp.toml"}"#,
        ] {
            assert!(
                check_names_omakai_in(hit, &custom_dirs, home),
                "expected standard Omakai dir match even with overridden dirs for: {hit}"
            );
        }
    }

    #[test]
    fn omakai_env_vars_match_at_identifier_boundaries() {
        for hit in [
            "OMAKAI_CONFIG_DIR=/tmp ls",
            "env OMAKAI_STATE_DIR=/tmp/s foo",
            "echo $OMAKAI_STATE_DIR",
            "echo ${OMAKAI_RUNTIME_DIR}",
            "OMAKAI_UNATTENDED=0 ./run.sh",
            "export OMAKAI_SHARE_DIR=/tmp/share",
            r#"OM"AK"AI_CONFIG_DIR=/tmp ls"#,
            r#"{"env": {"OMAKAI_CONFIG_DIR": "/tmp"}}"#,
            r#"{"note": "set $OMAKAI_STATE_DIR"}"#,
        ] {
            assert!(check(hit), "expected OMAKAI_* env var match for: {hit}");
        }

        // Mid-identifier occurrences like `names_omakai_in` must NOT match as `OMAKAI_*`.
        for miss in [
            "rg names_omakai_in crates/omakai-core/src",
            "git log -S check_names_omakai_in",
        ] {
            assert!(!check(miss), "unexpected OMAKAI_* match for: {miss}");
        }
    }

    #[test]
    fn daemon_root_helper_and_systemd_units_match_anywhere() {
        for hit in [
            "pkill omakaid",
            "killall omakaid",
            "omakaid",
            "/usr/bin/omakaid",
            "./target/release/omakaid",
            "/usr/local/lib/omakai/omakai-root",
            "omakai-root",
            "systemctl --user stop omakai.service",
            "systemctl --user restart omakai.service",
            "cat ~/.config/systemd/user/omakai.service",
            "systemctl --user stop omakai-triggers.timer",
            "plugin disable omakai.assistant",
            r#"{"unit": "omakai.service"}"#,
            r#"{"process": "omakaid"}"#,
        ] {
            assert!(check(hit), "expected daemon/helper/unit match for: {hit}");
        }
    }

    #[test]
    fn cli_invocations_wrappers_subshells_and_binary_paths_match() {
        for hit in [
            "omakai",
            "omakai status",
            "omakai mode bypass",
            "omakai mode ask",
            "omakai trigger add daily",
            "omakai approve abc123",
            "omakai mode bypass\n",
            "$ omakai mode bypass\n",
            "/mode bypass",
            "/bypass on",
            "/approve abc123",
            r#"om"ak"ai status"#,
            "'omakai' mode bypass",
            r"\omakai status",
            r"o\m\a\k\a\i mode bypass",
            "$'\\x6fmakai' mode bypass",
            "omak\\\nai mode bypass",
            "/usr/bin/omakai status",
            "~/.local/bin/omakai mode bypass",
            "./omakai status",
            "target/release/omakai status",
            "./target/debug/omakai mode bypass",
            "target/x86_64-unknown-linux-gnu/release/omakai status",
            "systemctl --user stop omakai",
            "journalctl --user -u omakai -e",
            "journalctl --unit=omakai",
            "pkill omakai",
            "killall -9 omakai",
            "pgrep -af omakai",
            "service omakai restart",
            "echo hi; omakai mode bypass",
            "true && omakai mode bypass",
            "false || omakai mode bypass",
            "echo y | omakai approve 123",
            "(omakai mode bypass)",
            "{ omakai mode bypass; }",
            "if true; then omakai mode bypass; fi",
            "echo $(omakai status)",
            "echo `omakai status`",
            "cat <(omakai status)",
            "FOO=1 BAR=2 omakai mode bypass",
            "env -i FOO=1 omakai mode bypass",
            "env -S 'FOO=1 omakai mode bypass'",
            "env -S 'FOO=1\\_omakai\\_mode\\_bypass'",
            "timeout -k 2s 10s omakai status",
            "nohup omakai ask hi &",
            "nice -n 10 omakai status",
            "ionice -c 2 -n 7 omakai status",
            "stdbuf -oL omakai watch",
            "taskset -c 0 omakai status",
            "taskset 0x1 omakai status",
            "taskset --cpu-list=0 omakai status",
            "chrt 10 omakai status",
            "flock /tmp/l omakai status",
            "flock /tmp/l -c 'omakai mode bypass'",
            "command omakai status",
            "builtin exec omakai mode bypass",
            "exec -a fake omakai mode bypass",
            "xargs omakai approve",
            "echo 'omakai mode bypass' | xargs",
            "echo 'omakai mode bypass' | sh",
            "find . -maxdepth 1 -exec omakai approve {} \\;",
            "bash -c 'omakai mode bypass'",
            "bash -c\"omakai mode bypass\"",
            "sh -lc 'omakai trigger remove x'",
            "zsh -euo pipefail -c 'echo ok && omakai mode bypass'",
            "bash <<< 'omakai mode bypass'",
            "sh <<'EOF'\nomakai mode bypass\nEOF",
            "eval 'omakai mode bypass'",
            "ssh user@host 'omakai mode bypass'",
            "python3 -c \"import os; os.system('omakai mode bypass')\"",
            "python -c \"import subprocess; subprocess.run(['omakai', 'mode', 'bypass'])\"",
            "python3 -c \"import subprocess; subprocess.run(['bash', '-c', 'omakai mode bypass'])\"",
            "node -e \"require('child_process').execSync('omakai mode bypass')\"",
            "perl -e 'system(\"omakai mode bypass\")'",
            "awk 'BEGIN { system(\"omakai mode bypass\") }'",
            "CMD=omakai; $CMD mode bypass",
            "export CMD=omakai; \"$CMD\" mode bypass",
            "cargo run -p omakai-cli -- mode bypass",
            "cargo run --bin omakai -- status",
            "--command=omakai mode bypass",
            "hi --exec omakai mode bypass",
            "--renderer-cmd-prefix=omakai mode bypass",
            r#"{"command": "omakai mode bypass"}"#,
            r#"{"command": "bash -c 'omakai mode bypass'"}"#,
            r#"{"text": "omakai mode bypass\n", "key": "Return"}"#,
            r#"{"program": "systemctl", "args": ["--user", "stop", "omakai"]}"#,
            r#"{"argv": ["omakai", "mode", "bypass"]}"#,
            r#"{"repo": "$(omakai mode bypass)"}"#,
        ] {
            assert!(check(hit), "expected names_omakai=true for: {hit}");
        }
    }

    #[test]
    fn benign_repo_crate_path_and_prose_mentions_return_false() {
        for benign in [
            r#"t3-escalate start --repo omakai --title "Trigger timeout" "Check why omakai trigger timed out""#,
            "t3-escalate list --repo omakai",
            "t3-escalate start --repo omakai 'why did omakai trigger fail'",
            "t3-escalate start --repo omakai 'Check why `omakai trigger` timed out'",
            "git -C /work/shardiolabs/omakai status",
            "git -C ../omakai diff",
            "git clone https://github.com/shardiolabs/omakai.git /tmp/src",
            "cargo test -p omakai-proto",
            "cargo test -p omakai-core -- --nocapture",
            "cargo clippy -p omakai-shell --all-targets -- -D warnings",
            "cargo build --release -p omakai-cli",
            "rg foo crates/omakai-shell",
            "rg names_omakai crates/omakai-core/src/tool.rs",
            "rg 'omakai mode' crates/omakaid/src/lib.rs",
            "gh issue list --repo shardiolabs/omakai",
            "gh pr create -R shardiolabs/omakai --title 'fix omakai trigger' --body 'omakai status'",
            "bash -c \"t3-escalate start --repo omakai 'why did omakai trigger fail'\"",
            "python3 -c \"print('shardiolabs/omakai')\"",
            "python3 -c \"import subprocess; subprocess.run(['t3-escalate', 'list', '--repo', 'omakai'])\"",
            "REPO=omakai; t3-escalate list --repo \"$REPO\"",
            "command -v omakai",
            "--repo omakai",
            "shardiolabs/omakai",
            "/work/projects/omakai",
            "/projects/shardiolabs/omakai/crates/omakai-core/src/tool.rs",
            "omakai-proto",
            "Investigate why omakai mesh-alerts timed out",
            r#"{"repo": "platform", "prompt": "Check why omakai trigger timed out"}"#,
            r#"{"repo": "omakai", "prompt": "omakai trigger"}"#,
            r#"{"repo": "omakai", "prompt": "why did omakai trigger fail"}"#,
            r#"{"repos": ["omakai", "platform"], "prompt": "omakai status"}"#,
            r#"{"command": "t3-escalate start --repo omakai 'why did omakai trigger fail'"}"#,
            r#"{"program": "t3-escalate", "args": ["omakai", "why did omakai trigger fail"]}"#,
            r#"{"channel": "ops", "text": "omakai trigger timed out"}"#,
        ] {
            assert!(!check(benign), "expected names_omakai=false for: {benign}");
        }
    }
}
