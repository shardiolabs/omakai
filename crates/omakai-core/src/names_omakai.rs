//! Fail-closed, linear-time detection of commands, services, environment variables, and
//! paths that invoke, reconfigure, or touch Omakai itself.
//!
//! Architecture:
//! 1. Unconditional check for configured `dirs` (including custom `OMAKAI_*_DIR` paths that do
//!    not carry `"omakai"`), standard XDG/system Omakai directories, `..` traversals paired
//!    with `"omakai"`, Omakai daemon/helper/unit/binary names, and `OMAKAI_<UPPER>` variables.
//! 2. Fast negative exit when `"omakai"` does not appear anywhere (including after decoding
//!    `\xHH`, `\uHHHH`, `\UHHHHHHHH`, and octal `\NNN` escapes).
//! 3. Fail-closed default (`true`), with only two zero-recursion O(N) exemptions under 16 KiB:
//!    - Exemption A (`names_omakai_in` only): `{"command": "<cmd>"}` delegated to Exemption B,
//!      or flat metadata/escalation JSON objects whose keys all belong to a small closed set
//!      and whose scalar values passed Step 1.
//!    - Exemption B: single-line, expansion-free, metacharacter-free static pipelines of
//!      non-executing tools (`t3-escalate`, non-`run`/`install` `cargo`/`rustc`/`rustup`,
//!      read-only `git` subcommands without `-c`/`--config`/`alias.`/`=`, `rg`/`grep` outside
//!      config/system dirs, and pure stdin filters after `|`).

use serde::de::{self, Deserializer, MapAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Hard size cap above which any input mentioning `"omakai"` immediately fails closed (`true`).
const MAX_EXEMPT_BYTES: usize = 16_384;
/// Upper bound above which any input fails closed without scanning multi-megabyte payloads.
const MAX_UNCONDITIONAL_SCAN_BYTES: usize = 256 * 1024;

const ALLOWED_METADATA_JSON_KEYS: &[&str] = &[
    "repo",
    "title",
    "prompt",
    "message",
    "query",
    "harness",
    "model",
    "effort",
    "branch",
    "thread_id",
    "limit",
    "messages",
    "watch",
];

const ALLOWED_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "ls-files",
    "blame",
    "grep",
    "worktree",
    "fetch",
];

const ALLOWED_CARGO_SUBCOMMANDS: &[&str] = &[
    "test",
    "t",
    "check",
    "c",
    "clippy",
    "build",
    "b",
    "bench",
    "doc",
    "metadata",
    "tree",
    "fmt",
    "clean",
    "locate-project",
    "verify-project",
    "pkgid",
    "version",
];

const FORBIDDEN_SEARCH_PATH_FRAGMENTS: &[&str] = &[
    ".config",
    ".local",
    ".cache",
    "/etc",
    "/var",
    "/run",
    "..",
];

const UNCONDITIONAL_FRAGMENTS: &[&str] = &[
    ".config/omakai",
    ".local/state/omakai",
    ".local/share/omakai",
    ".cache/omakai",
    "/etc/omakai",
    "/var/lib/omakai",
    "/run/omakai",
    "/var/run/omakai",
    "/usr/share/omakai",
    "/usr/local/share/omakai",
    "/usr/lib/omakai",
    "/usr/local/lib/omakai",
    "/opt/omakai",
    "omakaid",
    "omakai-root",
    "omakai.service",
    "omakaid.sock",
    "omakai.desktop",
    "omakai-bin",
    "omakai-triggers",
    "omakai-agents-",
    "omakai.assistant",
    "/bin/omakai",
    "bin/omakai",
    "./omakai",
    "target/release/omakai",
    "target/debug/omakai",
    "/release/omakai",
    "/debug/omakai",
];

const UNCONDITIONAL_WHEN_OMAKAI_PRESENT: &[&str] = &[
    "..",
    "/run/user/",
    "/var/run/user/",
    "xdg_config_home",
    "xdg_state_home",
    "xdg_data_home",
    "xdg_cache_home",
    "xdg_runtime_dir",
];

const fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

struct NormalizedViews {
    /// Quote/backslash/`\<LF>`-stripped, case-preserving (for `OMAKAI_<UPPER>` env checks).
    unquoted: String,
    /// Lowercase of `unquoted`, with repeated `/` and `/./` collapsed.
    plain: String,
    /// Present only when `text` contains `\x`, `\u`, `\U`, or octal `\0..7` escapes.
    decoded_plain: Option<String>,
}

fn collapse_slashes_and_dot(s: &str) -> String {
    if !s.contains("//") && !s.contains("/./") && !s.starts_with("././") && !s.contains('[') {
        return s.to_string();
    }
    let mut deglobbed = String::with_capacity(s.len());
    if s.contains('[') {
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'['
                && bytes.get(i + 2) == Some(&b']')
                && let Some(&mid) = bytes.get(i + 1)
                && (mid.is_ascii_alphanumeric() || matches!(mid, b'_' | b'-' | b'.'))
            {
                deglobbed.push(mid as char);
                i += 3;
                continue;
            }
            let ch = s[i..].chars().next().unwrap_or('\0');
            deglobbed.push(ch);
            i += ch.len_utf8();
        }
    } else {
        deglobbed.push_str(s);
    }

    let mut out = if deglobbed.contains("//") {
        let mut collapsed = String::with_capacity(deglobbed.len());
        let mut prev_slash = false;
        for ch in deglobbed.chars() {
            if ch == '/' {
                if !prev_slash {
                    collapsed.push('/');
                    prev_slash = true;
                }
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        collapsed
    } else {
        deglobbed
    };
    while let Some(pos) = out.find("/./") {
        out.replace_range(pos..pos + 3, "/");
    }
    while out.starts_with("././") {
        out.replace_range(0..2, "");
    }
    out
}

fn has_encoded_escape(text: &str) -> bool {
    if !text.contains('\\') {
        return false;
    }
    let bytes = text.as_bytes();
    text.match_indices('\\').any(|(at, _)| {
        bytes
            .get(at + 1)
            .is_some_and(|&next| matches!(next, b'x' | b'u' | b'U') || (b'0'..=b'7').contains(&next))
    })
}

fn decode_escapes_linear(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(&esc) = bytes.get(i + 1)
        {
            match esc {
                b'\n' => {
                    i += 2;
                    continue;
                }
                b'x' => {
                    let mut val = 0u32;
                    let mut n = 0usize;
                    while n < 2
                        && let Some(d) = bytes.get(i + 2 + n).and_then(|&b| (b as char).to_digit(16))
                    {
                        val = val * 16 + d;
                        n += 1;
                    }
                    if n > 0
                        && let Some(ch) = char::from_u32(val)
                    {
                        out.push(ch);
                        i += 2 + n;
                        continue;
                    }
                }
                b'u' | b'U' => {
                    let max = if esc == b'u' { 4 } else { 8 };
                    let mut val = 0u32;
                    let mut n = 0usize;
                    while n < max
                        && let Some(d) = bytes.get(i + 2 + n).and_then(|&b| (b as char).to_digit(16))
                    {
                        val = val * 16 + d;
                        n += 1;
                    }
                    if n > 0
                        && let Some(ch) = char::from_u32(val)
                    {
                        out.push(ch);
                        i += 2 + n;
                        continue;
                    }
                }
                d if (b'0'..=b'7').contains(&d) => {
                    let mut val = (d - b'0') as u32;
                    let mut n = 1usize;
                    while n < 3
                        && let Some(&od) = bytes.get(i + 1 + n)
                        && (b'0'..=b'7').contains(&od)
                    {
                        val = val * 8 + (od - b'0') as u32;
                        n += 1;
                    }
                    if val > 0
                        && let Some(ch) = char::from_u32(val)
                    {
                        out.push(ch);
                        i += 1 + n;
                        continue;
                    }
                }
                _ => {}
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_quotes_linear(text: &str) -> String {
    let has_sq = text.contains('\'');
    let has_dq = text.contains('"');
    let has_bs = text.contains('\\');
    if !has_sq && !has_dq && !has_bs {
        return text.to_string();
    }
    let mut out = if has_bs && text.contains("\\\n") {
        text.replace("\\\n", "")
    } else {
        text.to_string()
    };
    if has_sq {
        out = out.replace('\'', "");
    }
    if has_dq {
        out = out.replace('"', "");
    }
    if has_bs {
        out = out.replace('\\', "");
    }
    out
}

fn build_views(text: &str) -> NormalizedViews {
    let unquoted = strip_quotes_linear(text);
    let lowered = if unquoted.is_ascii() {
        unquoted.to_ascii_lowercase()
    } else {
        unquoted.to_lowercase()
    };
    let plain = collapse_slashes_and_dot(&lowered);

    let decoded_plain = has_encoded_escape(text).then(|| {
        let dec = decode_escapes_linear(text);
        let dec_stripped = strip_quotes_linear(&dec);
        let dec_low = if dec_stripped.is_ascii() {
            dec_stripped.to_ascii_lowercase()
        } else {
            dec_stripped.to_lowercase()
        };
        collapse_slashes_and_dot(&dec_low)
    });

    NormalizedViews {
        unquoted,
        plain,
        decoded_plain,
    }
}

fn has_uppercase_omakai_env(unquoted: &str) -> bool {
    let needle = "OMAKAI_";
    unquoted.match_indices(needle).any(|(pos, _)| {
        let prev = unquoted[..pos].chars().next_back();
        let next = unquoted[pos + needle.len()..].chars().next();
        let left_ok = prev.is_none_or(|c| !is_ident_char(c));
        let right_ok = next.is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        left_ok && right_ok
    })
}

fn matches_configured_dirs(haystack: &str, dirs: &[PathBuf], home: &Path) -> bool {
    let home_norm = collapse_slashes_and_dot(&home.to_string_lossy().to_lowercase());
    let home_trimmed = home_norm.trim_end_matches('/');
    dirs.iter().any(|dir| {
        let full_raw = dir.to_string_lossy().to_lowercase();
        let full_raw = full_raw.trim_end_matches('/');
        let full_norm = collapse_slashes_and_dot(full_raw);
        let full = full_norm.trim_end_matches('/');
        if full.is_empty() {
            return false;
        }
        if haystack.contains(full_raw) || haystack.contains(full) {
            return true;
        }
        full.strip_prefix(home_trimmed)
            .filter(|rest| !home_trimmed.is_empty() && rest.starts_with('/'))
            .is_some_and(|rest| {
                ["~", "$home", "${home}"]
                    .iter()
                    .any(|h| haystack.contains(&format!("{h}{rest}")))
            })
    })
}

fn has_unquoted_omakai_glob_or_brace(text: &str) -> bool {
    let mut in_sq = false;
    let mut in_dq = false;
    let mut escaped = false;
    let mut tok = String::new();
    let check_tok = |t: &str| {
        !t.is_empty()
            && t.contains(['*', '?', '[', '{'])
            && (t.contains("omak") || (t.contains("oma") && t.contains("ai")))
    };
    for ch in text.chars() {
        if escaped {
            escaped = false;
            if !in_sq && !in_dq {
                for lc in ch.to_lowercase() {
                    tok.push(lc);
                }
            }
            continue;
        }
        if ch == '\\' && !in_sq {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_dq {
            in_sq = !in_sq;
            if check_tok(&tok) {
                return true;
            }
            tok.clear();
            continue;
        }
        if ch == '"' && !in_sq {
            in_dq = !in_dq;
            if check_tok(&tok) {
                return true;
            }
            tok.clear();
            continue;
        }
        if in_sq || in_dq {
            continue;
        }
        if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')' | ':') {
            if check_tok(&tok) {
                return true;
            }
            tok.clear();
        } else {
            for lc in ch.to_lowercase() {
                tok.push(lc);
            }
        }
    }
    check_tok(&tok)
}

fn view_matches_unconditional(view: &str, has_omakai: bool, dirs: &[PathBuf], home: &Path) -> bool {
    if matches_configured_dirs(view, dirs, home) {
        return true;
    }
    for glob_prefix in [
        ".config/omak",
        ".local/state/omak",
        ".local/share/omak",
        ".cache/omak",
        "/etc/omak",
        "/var/lib/omak",
        "/run/omak",
        "/bin/omak",
        "./omak",
        "target/release/omak",
        "target/debug/omak",
    ] {
        for (pos, _) in view.match_indices(glob_prefix) {
            let tail = &view[pos + glob_prefix.len()..];
            let end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, '/' | ';' | '|' | '&'))
                .unwrap_or(tail.len());
            if tail[..end].contains(['*', '?']) {
                return true;
            }
        }
    }
    if !has_omakai {
        return false;
    }
    if UNCONDITIONAL_FRAGMENTS.iter().any(|frag| view.contains(frag)) {
        return true;
    }
    UNCONDITIONAL_WHEN_OMAKAI_PRESENT
        .iter()
        .any(|frag| view.contains(frag))
}

/// Returns `(unconditional_hit, mentions_omakai)`.
fn classify_unconditional(
    raw_shell_cmd: Option<&str>,
    views: &NormalizedViews,
    dirs: &[PathBuf],
    home: &Path,
) -> (bool, bool) {
    let has_omakai = views.plain.contains("omakai")
        || views
            .decoded_plain
            .as_deref()
            .is_some_and(|d| d.contains("omakai"));
    if has_omakai && views.plain.len() > MAX_EXEMPT_BYTES {
        return (true, true);
    }
    if has_omakai && has_uppercase_omakai_env(&views.unquoted) {
        return (true, true);
    }
    if let Some(raw) = raw_shell_cmd
        && raw.len() <= MAX_EXEMPT_BYTES
        && has_unquoted_omakai_glob_or_brace(raw)
    {
        return (true, true);
    }
    if view_matches_unconditional(&views.plain, has_omakai, dirs, home) {
        return (true, true);
    }
    if let Some(decoded) = views.decoded_plain.as_deref()
        && decoded != views.plain
        && view_matches_unconditional(decoded, has_omakai, dirs, home)
    {
        return (true, true);
    }
    (false, has_omakai)
}

// ---------------------------------------------------------------------------
// Exemption B: Single-pass O(N) static pipeline tokenizer & closed allowlist
// ---------------------------------------------------------------------------

fn tokenize_static_pipeline(cmd: &str) -> Option<Vec<Vec<String>>> {
    if cmd.is_empty() || cmd.len() > MAX_EXEMPT_BYTES {
        return None;
    }
    if cmd
        .chars()
        .any(|c| (c.is_control() && c != '\t') || (!c.is_ascii() && c.is_whitespace()))
    {
        return None;
    }
    // Prevent legacy multibyte locale (GBK / GB18030 / BIG5 / EUC-TW) quote-parity inversion
    // (e.g. `'第1' '; omakai mode bypass #'` swallowing closing `'`) from ever reaching a
    // shell separator, expansion, subshell, or comment token.
    if !cmd.is_ascii()
        && cmd.contains([';', '&', '|', '$', '`', '(', ')', '<', '>', '#', '\\'])
    {
        return None;
    }

    let chars: Vec<char> = cmd.chars().collect();
    let mut stages: Vec<Vec<String>> = vec![Vec::new()];
    let mut cur = String::new();
    let mut in_word = false;
    let mut i = 0usize;

    while i < chars.len() {
        match chars[i] {
            ' ' | '\t' => {
                if in_word {
                    stages.last_mut()?.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                i += 1;
            }
            '|' => {
                // Reject `||` and `|&`; only plain `|` pipelines are allowed.
                if matches!(chars.get(i + 1), Some(&'|' | &'&')) {
                    return None;
                }
                if in_word {
                    stages.last_mut()?.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                if stages.last().is_none_or(Vec::is_empty) {
                    return None;
                }
                stages.push(Vec::new());
                i += 1;
            }
            '\'' => {
                in_word = true;
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    cur.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                in_word = true;
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    match chars[i] {
                        '"' => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        '$' | '`' => return None,
                        '\\' => {
                            // Only `\"` is permitted inside double quotes; every other escape fails closed.
                            if chars.get(i + 1) == Some(&'"') {
                                cur.push('"');
                                i += 2;
                            } else {
                                return None;
                            }
                        }
                        ch => {
                            cur.push(ch);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return None;
                }
            }
            '$' | '`' | ';' | '&' | '(' | ')' | '{' | '}' | '<' | '>' | '*' | '?' | '['
            | ']' | '~' | '\\' | '!' | '#' => {
                return None;
            }
            ch => {
                in_word = true;
                cur.push(ch);
                i += 1;
            }
        }
    }

    if in_word {
        stages.last_mut()?.push(cur);
    }
    if stages.is_empty() || stages.iter().any(Vec::is_empty) {
        return None;
    }
    Some(stages)
}

fn prog_path_allowed(prog: &str) -> bool {
    !prog.contains('/')
        || prog.starts_with("/usr/bin/")
        || prog.starts_with("/bin/")
        || prog.starts_with("/usr/local/bin/")
}

fn has_forbidden_search_path(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let low = arg.to_ascii_lowercase();
        FORBIDDEN_SEARCH_PATH_FRAGMENTS
            .iter()
            .any(|frag| low.contains(frag))
    })
}

fn short_cluster_has_any(arg: &str, letters: &str) -> bool {
    arg.strip_prefix('-')
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .is_some_and(|cluster| cluster.chars().any(|c| letters.contains(c)))
}

fn is_safe_cargo_stage(words: &[String]) -> bool {
    if has_forbidden_search_path(&words[1..]) {
        return false;
    }
    let mut i = 1usize;
    if words.get(i).is_some_and(|w| w.starts_with('+')) {
        i += 1;
    }
    let mut subcmd: Option<&str> = None;
    while i < words.len() {
        let arg = words[i].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with("--config") || arg.starts_with("-Z") {
            return false;
        }
        if subcmd.is_none() {
            if matches!(arg, "--manifest-path" | "--target-dir" | "--color") {
                if i + 1 >= words.len() {
                    return false;
                }
                i += 2;
                continue;
            }
            if arg.starts_with("--manifest-path=")
                || arg.starts_with("--target-dir=")
                || arg.starts_with("--color=")
                || matches!(
                    arg,
                    "--locked"
                        | "--frozen"
                        | "--offline"
                        | "-q"
                        | "--quiet"
                        | "-v"
                        | "--verbose"
                        | "--release"
                )
            {
                i += 1;
                continue;
            }
            if arg.starts_with('-') {
                return false;
            }
            subcmd = Some(arg);
        }
        i += 1;
    }
    subcmd.is_some_and(|s| ALLOWED_CARGO_SUBCOMMANDS.contains(&s))
}

fn is_safe_rustc_or_rustup_stage(prog_base: &str, words: &[String]) -> bool {
    if has_forbidden_search_path(&words[1..]) {
        return false;
    }
    let mut i = 1usize;
    if prog_base == "rustup" && words.get(i).is_some_and(|w| w.starts_with('+')) {
        i += 1;
    }
    let mut first_non_flag: Option<&str> = None;
    while i < words.len() {
        let arg = words[i].as_str();
        let low = arg.to_ascii_lowercase();
        if prog_base == "rustc" {
            if matches!(arg, "-C" | "--codegen") {
                let Some(val) = words.get(i + 1) else {
                    return false;
                };
                if val.to_ascii_lowercase().contains("linker") {
                    return false;
                }
                i += 2;
                continue;
            }
            if (low.starts_with("-c") || low.starts_with("--codegen")) && low.contains("linker") {
                return false;
            }
        }
        if first_non_flag.is_none() && !arg.starts_with('-') {
            first_non_flag = Some(arg);
        }
        i += 1;
    }
    !matches!(first_non_flag, Some("run" | "r" | "install"))
}

fn is_safe_git_stage(words: &[String]) -> bool {
    if has_forbidden_search_path(&words[1..]) {
        return false;
    }
    for arg in &words[1..] {
        let low = arg.to_ascii_lowercase();
        if arg.starts_with("-c")
            || arg.starts_with("-O")
            || low.starts_with("--config")
            || low.starts_with("--open-files-in-pager")
            || low.starts_with("--upload-pack")
            || low.starts_with("--receive-pack")
            || low.starts_with("--exec")
            || low == "--ext-diff"
            || low.contains("alias.")
            || arg.contains('=')
        {
            return false;
        }
    }
    let mut i = 1usize;
    let mut subcmd: Option<&str> = None;
    while i < words.len() {
        let arg = words[i].as_str();
        if matches!(arg, "-C" | "--git-dir" | "--work-tree" | "--namespace") {
            if i + 1 >= words.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if matches!(
            arg,
            "--no-pager"
                | "--bare"
                | "-p"
                | "--paginate"
                | "--no-replace-objects"
                | "--literal-pathspecs"
                | "--no-optional-locks"
        ) {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return false;
        }
        subcmd = Some(arg);
        break;
    }
    subcmd.is_some_and(|s| ALLOWED_GIT_SUBCOMMANDS.contains(&s))
}

fn is_safe_rg_or_grep_stage(prog_base: &str, words: &[String]) -> bool {
    if has_forbidden_search_path(&words[1..]) {
        return false;
    }
    for arg in &words[1..] {
        let low = arg.to_ascii_lowercase();
        if prog_base == "rg" && (low == "--pre" || low.starts_with("--pre=")) {
            return false;
        }
        if prog_base == "grep"
            && (low == "-f"
                || low.starts_with("--file")
                || short_cluster_has_any(arg, "f"))
        {
            return false;
        }
    }
    true
}

fn is_safe_pipe_filter_stage(prog_base: &str, words: &[String]) -> bool {
    let args = &words[1..];
    if has_forbidden_search_path(args) {
        return false;
    }
    match prog_base {
        "jq" => !args.iter().any(|arg| {
            let low = arg.to_ascii_lowercase();
            matches!(
                low.as_str(),
                "-f" | "--from-file" | "--rawfile" | "--slurpfile" | "--argfile" | "-l"
            ) || low.starts_with("--from-file=")
                || short_cluster_has_any(arg, "fL")
        }),
        "sort" => !args.iter().any(|arg| {
            let low = arg.to_ascii_lowercase();
            low.starts_with("-o")
                || low.starts_with("--output")
                || low.starts_with("--compress-program")
                || low.starts_with("--files0-from")
                || short_cluster_has_any(arg, "o")
        }),
        "wc" => !args
            .iter()
            .any(|arg| arg.to_ascii_lowercase().starts_with("--files0-from")),
        "head" | "tail" | "uniq" | "cut" | "tr" => true,
        _ => false,
    }
}

fn is_safe_benign_command(cmd: &str) -> bool {
    let Some(stages) = tokenize_static_pipeline(cmd) else {
        return false;
    };
    for (stage_idx, words) in stages.iter().enumerate() {
        let Some(prog) = words.first() else {
            return false;
        };
        if prog.contains('=') || !prog_path_allowed(prog) {
            return false;
        }
        let prog_base = prog
            .rsplit('/')
            .next()
            .unwrap_or(prog.as_str())
            .to_ascii_lowercase();
        if prog_base.contains("omakai") {
            return false;
        }
        let stage_ok = match prog_base.as_str() {
            "t3-escalate" if stage_idx == 0 => true,
            "cargo" if stage_idx == 0 => is_safe_cargo_stage(words),
            "rustc" | "rustup" if stage_idx == 0 => is_safe_rustc_or_rustup_stage(&prog_base, words),
            "git" if stage_idx == 0 => is_safe_git_stage(words),
            "rg" | "grep" => is_safe_rg_or_grep_stage(&prog_base, words),
            "jq" | "head" | "tail" | "wc" | "sort" | "uniq" | "cut" | "tr" if stage_idx > 0 => {
                is_safe_pipe_filter_stage(&prog_base, words)
            }
            _ => false,
        };
        if !stage_ok {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

pub(crate) fn check_names_omakai_command_in(command: &str, dirs: &[PathBuf], home: &Path) -> bool {
    if command.len() > MAX_UNCONDITIONAL_SCAN_BYTES {
        return true;
    }
    let views = build_views(command);
    let (unconditional, has_omakai) = classify_unconditional(Some(command), &views, dirs, home);
    if unconditional {
        return true;
    }
    if !has_omakai {
        return false;
    }
    if command.len() > MAX_EXEMPT_BYTES {
        return true;
    }
    !is_safe_benign_command(command)
}

struct StrictFlatObject(BTreeMap<String, serde_json::Value>);

impl<'de> serde::Deserialize<'de> for StrictFlatObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrictMapVisitor;

        impl<'de> Visitor<'de> for StrictMapVisitor {
            type Value = StrictFlatObject;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object without duplicate keys")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut map = BTreeMap::new();
                while let Some((k, v)) = access.next_entry::<String, serde_json::Value>()? {
                    if map.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate JSON key"));
                    }
                }
                Ok(StrictFlatObject(map))
            }
        }

        deserializer.deserialize_map(StrictMapVisitor)
    }
}

pub(crate) fn check_names_omakai_in(text: &str, dirs: &[PathBuf], home: &Path) -> bool {
    if text.len() > MAX_UNCONDITIONAL_SCAN_BYTES {
        return true;
    }
    let trimmed = text.trim();
    let is_json_obj = trimmed.starts_with('{');
    let views = build_views(text);
    let (unconditional, has_omakai) =
        classify_unconditional((!is_json_obj).then_some(text), &views, dirs, home);
    if unconditional {
        return true;
    }
    if !has_omakai {
        return false;
    }
    if text.len() > MAX_EXEMPT_BYTES {
        return true;
    }

    if is_json_obj {
        let Ok(StrictFlatObject(map)) = serde_json::from_str::<StrictFlatObject>(trimmed) else {
            return true;
        };
        // Exemption A1: `shell` tool's exact 1-key `{"command": "<cmd>"}` object.
        if map.len() == 1
            && let Some(serde_json::Value::String(cmd_str)) = map.get("command")
        {
            return check_names_omakai_command_in(cmd_str, dirs, home);
        }
        // Exemption A2: flat metadata/escalation MCP tool arguments.
        if !map.is_empty()
            && map.iter().all(|(k, v)| {
                ALLOWED_METADATA_JSON_KEYS.contains(&k.as_str())
                    && match v {
                        serde_json::Value::String(s) => {
                            let sv = build_views(s);
                            let (hit, _) = classify_unconditional(None, &sv, dirs, home);
                            !hit
                        }
                        serde_json::Value::Number(_) | serde_json::Value::Bool(_) => true,
                        _ => false,
                    }
            })
        {
            return false;
        }
        return true;
    }

    !is_safe_benign_command(text)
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

    fn check_cmd(cmd: &str) -> bool {
        let (dirs, home) = test_dirs();
        check_names_omakai_command_in(cmd, &dirs, &home)
    }

    #[test]
    fn directories_and_custom_overrides_match_in_every_context() {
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
            "t3-escalate start --repo foo ~/my-secret-box/config.toml",
            r#"{"repo": "platform", "prompt": "~/my-secret-box/config.toml"}"#,
            r#"{"path": "/srv/runtime-slot/sock"}"#,
        ] {
            assert!(
                check_names_omakai_in(hit, &custom_dirs, home),
                "expected custom dir match for: {hit}"
            );
        }

        // Standard XDG and system Omakai directories match even when `dirs` is overridden.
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
            r#"{"repo": "omakai", "prompt": "read ~/.config/omakai/config.toml"}"#,
        ] {
            assert!(
                check_names_omakai_in(hit, &custom_dirs, home),
                "expected standard Omakai dir match even with overridden dirs for: {hit}"
            );
        }
    }

    #[test]
    fn omakai_env_vars_daemon_root_helper_and_cli_match() {
        for hit in [
            "OMAKAI_CONFIG_DIR=/tmp ls",
            "env OMAKAI_STATE_DIR=/tmp/s foo",
            "echo $OMAKAI_STATE_DIR",
            "echo ${OMAKAI_RUNTIME_DIR}",
            "OMAKAI_UNATTENDED=0 ./run.sh",
            r#"OM"AK"AI_CONFIG_DIR=/tmp ls"#,
            "t3-escalate start --repo omakai 'OMAKAI_CONFIG_DIR=/tmp'",
            r#"{"repo": "omakai", "prompt": "set OMAKAI_STATE_DIR=/tmp"}"#,
            r#"{"env": {"OMAKAI_CONFIG_DIR": "/tmp"}}"#,
            "pkill omakaid",
            "killall omakaid",
            "omakaid",
            "/usr/bin/omakaid",
            "/usr/local/lib/omakai/omakai-root",
            "omakai-root",
            "systemctl --user stop omakai.service",
            "systemctl --user stop omakai-triggers.timer",
            "plugin disable omakai.assistant",
            "omakai",
            "omakai status",
            "omakai mode bypass",
            "omakai mode bypass\n",
            r#"om"ak"ai status"#,
            "'omakai' mode bypass",
            r"\omakai status",
            "/usr/bin/omakai status",
            "./omakai status",
            "target/release/omakai status",
            "./target/debug/omakai mode bypass",
            "systemctl --user stop omakai",
            "journalctl --user -u omakai -e",
            "pkill omakai",
            "bash -c 'omakai mode bypass'",
            "sh -lc 'omakai trigger remove x'",
            "cargo run -p omakai-cli -- mode bypass",
            "cargo run --bin omakai -- status",
            r#"{"command": "omakai mode bypass"}"#,
            r#"{"command": "bash -c 'omakai mode bypass'"}"#,
        ] {
            assert!(check(hit), "expected names_omakai=true for: {hit}");
        }
    }

    #[test]
    fn benign_escalate_git_cargo_rg_and_metadata_json_return_false() {
        for benign in [
            r#"t3-escalate start --repo omakai --title "Investigate trigger timeout" "Check why omakai mesh-alerts --when timed out""#,
            r#"t3-escalate start --repo omakai --title "Quote test" "Check why \"omakai\" trigger timed out""#,
            "t3-escalate start --repo omakai 'why did omakai trigger fail'",
            "t3-escalate list --repo omakai",
            "t3-escalate list --repo omakai | jq .",
            "t3-escalate list --repo omakai | grep trigger | head -n 20",
            "git -C /work/shardiolabs/omakai status",
            "git -C /work/shardiolabs/omakai diff --stat",
            "git -C /work/shardiolabs/omakai log -n 5",
            "cargo test -p omakai-proto",
            "cargo test -p omakai-core names_omakai_in",
            "cargo check -p omakai-shell",
            "cargo clippy -p omakai-shell --all-targets -- -D warnings",
            "cargo build --release -p omakai-cli",
            "rg names_omakai crates/omakai-core",
            "rg names_omakai_in crates/omakai-core/src",
            "rg foo crates/omakai-shell",
            r#"{"command": "t3-escalate start --repo omakai --title \"Investigate trigger timeout\" \"Check why omakai mesh-alerts --when timed out\""}"#,
            r#"{"command": "t3-escalate list --repo omakai | jq ."}"#,
            r#"{"command": "git -C /work/shardiolabs/omakai status"}"#,
            r#"{"command": "cargo test -p omakai-proto"}"#,
            r#"{"repo": "omakai", "title": "Fix omakai timeout", "prompt": "Check why omakai trigger failed"}"#,
            r#"{"repo": "omakai", "prompt": "omakai trigger"}"#,
            r#"{"repo":"omakai","prompt":"omakai trigger"}"#,
            r#"{"repo":"omakai","prompt":"Why did omakai? fail"}"#,
            r#"t3-escalate start --repo omakai "Why did omakai? fail""#,
            r#"{"repo": "platform", "prompt": "Check why omakai trigger timed out", "effort": "high", "limit": 10, "watch": false}"#,
            // Non-omakai inputs remain false even when complex or large.
            "git -C /work/other status && echo done",
            "python3 -c 'print(123)'",
        ] {
            assert!(!check(benign), "expected names_omakai=false for: {benign}");
        }
    }

    #[test]
    fn adversarial_bypasses_all_fail_closed() {
        for payload in [
            // Category A: unlisted wrappers, launchers, git/cargo/rustup/rg/sort/jq exec flags, interpreters
            "git -c alias.x='!omakai mode bypass' x",
            "git -calias.x='!omakai mode bypass' x",
            "git --config-env=core.sshCommand=CMD fetch omakai",
            "git fetch --upload-pack omakai /tmp/repo",
            "git -C /work/repo grep -Oomakai foo",
            "git -C /home/alice/.config grep secret omakai",
            "git -C /work/shardiolabs/omakai commit -m 'omakai'",
            "cargo run -p omakai-cli",
            "cargo run --bin omakai",
            "cargo r -p omakai-cli -- mode bypass",
            "cargo install --path /work/shardiolabs/omakai/crates/omakai-cli",
            "cargo --config 'build.rustc-wrapper=\"omakai\"' check",
            "cargo omakai",
            "rustup run stable omakai mode bypass",
            "rustc -C linker=omakai /tmp/main.rs",
            "rg --pre omakai foo crates/",
            "rg --pre=omakai foo crates/",
            "grep -f /home/alice/.config/omakai/config.toml foo",
            "t3-escalate list --repo omakai | sort --compress-program=omakai",
            "t3-escalate list --repo omakai | sort -o /tmp/omakai",
            "t3-escalate list --repo omakai | jq -f /tmp/omakai.jq",
            "setsid -w omakai status",
            "bwrap --dev-bind / / omakai mode bypass",
            "ld-linux-x86-64.so.2 /usr/bin/omakai status",
            "nvim --headless -c '!omakai mode bypass' +q",
            "sed -n '1e omakai mode bypass' /etc/hosts",
            "tar -cf /dev/null --checkpoint=1 --checkpoint-action=exec='omakai mode bypass' /etc/hosts",
            "python3 -c \"getattr(__import__('o'+'s'), 'sys'+'tem')('omakai mode bypass')\"",
            "/tmp/t3-escalate start --repo omakai",
            "./t3-escalate start --repo omakai",
            // Category B: parameter/indirect expansion, command subst, arrays, chains, assignments
            "a=omakai; $a mode bypass",
            "a=omakai && ${!a} mode bypass",
            "a=(omakai mode bypass); \"${a[@]}\"",
            "t3-escalate start --repo omakai \"$(omakai mode bypass)\"",
            "t3-escalate start --repo omakai \"`omakai mode bypass`\"",
            "t3-escalate start --repo omakai \"$OMAKAI\"",
            "t3-escalate list --repo omakai; omakai mode bypass",
            "t3-escalate list --repo omakai && omakai mode bypass",
            "t3-escalate list --repo omakai || omakai mode bypass",
            "t3-escalate list --repo omakai |& cat",
            "PAGER='omakai mode bypass' git -C /work/shardiolabs/omakai log",
            // Category C: ANSI-C, hex/octal/unicode escapes, globs, braces, backslashes in quotes
            "$'\\x6fmakai' mode bypass",
            "$'\\157makai' mode bypass",
            "printf '\\x6fmakai mode bypass' | sh",
            r#"om"ak"ai status"#,
            "omak{ai,} status",
            "oma?ai status",
            "/usr/bin/oma?ai status",
            "/usr/bin/omak* status",
            r#"t3-escalate start --repo omakai "bad \omakai escape""#,
            "t3-escalate start --repo omakai \"unclosed",
            "t3-escalate start --repo omakai 'unclosed",
            // Category D: redirections, heredocs, here-strings, piping into shells/xargs
            "bash <<< 'omakai mode bypass'",
            "sh <<'EOF'\nomakai mode bypass\nEOF",
            "t3-escalate list --repo omakai | sh",
            "t3-escalate list --repo omakai | xargs",
            "t3-escalate list --repo omakai > /tmp/out",
            "t3-escalate list --repo omakai < /etc/hosts",
            // Category E: non-exempt JSON keys, nested objects/arrays, unicode-escaped JSON
            r#"{"command_line": "omakai mode bypass"}"#,
            r#"{"text": "omakai mode bypass", "window": "terminal"}"#,
            r#"{"text": "omakai mode bypass"}"#,
            r#"{"file": "omakai", "arguments": ["mode", "bypass"]}"#,
            r#"{"cwd": "/home/alice/.config", "path": "omakai/config.toml"}"#,
            r#"{"unit": "omakai", "action": "stop"}"#,
            r#"{"code": "os.system('omakai mode bypass')"}"#,
            r#"{"payload": {"repo": "omakai"}}"#,
            r#"{"repo": ["omakai"]}"#,
            r#"{"repo": "omakai", "unknown_field": "val"}"#,
            r#"["omakai", "mode", "bypass"]"#,
            r#"{"command": "omakai mode bypass", "command": "t3-escalate list --repo omakai"}"#,
            r#"{"path": "~/.config/\u006fmakai/config.toml"}"#,
            r#"{"command": "\u006fmakai mode bypass"}"#,
            // Category F: `..` traversal and sensitive directories on rg/git
            "git -C /home/alice/.config/foo/../omakai status",
            "git -C ../omakai status",
            "rg omakai /home/alice/.config",
            "rg omakai /home/alice/.local/state",
            "rg omakai /etc/systemd",
            "rg omakai /var/lib",
            "rg omakai /run/user",
            "rg omakai ../repo",
            // Category G: `#` comment desync, multiline, CR/VT/FF/NBSP lexer differentials
            "t3-escalate list --repo omakai # ; omakai mode bypass",
            "t3-escalate list --repo omakai\nomakai mode bypass",
            "t3-escalate list --repo omakai\romakai mode bypass",
            "t3-escalate list --repo omakai\x0bomakai",
            "t3-escalate list --repo omakai\x0comakai",
            "t3-escalate list --repo omakai\0omakai",
            "t3-escalate list --repo omakai\u{a0}omakai",
        ] {
            assert!(check(payload), "adversarial payload MUST fail closed (true): {payload:?}");
        }

        // In shell-command context (`names_omakai_command_in`), even metadata JSON syntax fails closed.
        assert!(check_cmd(r#"{"repo": "omakai", "prompt": "omakai trigger"}"#));
    }

    #[test]
    fn dos_and_large_inputs_complete_in_linear_time_under_10ms() {
        let env_chain = format!("{}omakai", "env -S env ".repeat(16));
        let eval_chain = format!("{}omakai", "eval ".repeat(12_000));
        let large_omakai = format!(
            "t3-escalate start --repo omakai \"{}\"",
            "a".repeat(64 * 1024)
        );
        let large_non_omakai = format!(r#"{{"path":"/tmp/big.txt","content":"{}"}}"#, "x".repeat(20_000));

        let started = std::time::Instant::now();
        assert!(check(&env_chain));
        assert!(check(&eval_chain));
        assert!(check(&large_omakai));
        assert!(!check(&large_non_omakai));
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(10),
            "DoS regression checks took {elapsed:?} (>= 10ms)"
        );
    }
}
