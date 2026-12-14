//! Text for people: compact rows built from protocol types. No IO here.

use omakai_proto::{ActiveModel, McpServerInfo, RecipeInfo, SessionInfo, SiteInfo, SkillDetail, SkillInfo, State, Status};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const DIM: &str = "\x1b[2m";
pub const RESET: &str = "\x1b[0m";

/// `32768` and `32000` are both `32k`.
pub fn tokens(n: u32) -> String {
    match n {
        0..1000 => n.to_string(),
        _ if n.is_multiple_of(1024) => format!("{}k", n / 1024),
        _ => format!("{}k", (n + 500) / 1000),
    }
}

/// How much of a model's context a conversation holds: `6k/32k (19%)`.
pub fn context_used(used: u32, window: u32) -> String {
    let percent = if window == 0 { 0 } else { (u64::from(used) * 100 / u64::from(window)).min(999) };
    format!("{}/{} ({percent}%)", tokens(used), tokens(window))
}

/// The doctor's line about the context, and whether it is enough: the instructions and
/// the tool list are there before any message, so a small window leaves little to talk in.
pub fn context_room(window: u32, fixed: u32) -> (bool, String) {
    let left = window.saturating_sub(fixed);
    if fixed.saturating_mul(2) > window {
        return (
            false,
            format!(
                "{} in all; instructions and tools take about {}, which leaves {} for a conversation. Choose a model with more context: omakai model",
                tokens(window),
                tokens(fixed),
                tokens(left)
            ),
        );
    }
    (true, format!("{} in all; instructions and tools take about {}, {} left for a conversation", tokens(window), tokens(fixed), tokens(left)))
}

pub fn size(mib: u32) -> String {
    if mib < 1024 {
        return format!("{mib} MB");
    }
    let gb = format!("{:.1}", f64::from(mib) / 1024.0);
    format!("{} GB", gb.trim_end_matches(".0"))
}

pub fn state(state: State) -> &'static str {
    match state {
        State::Idle => "idle",
        State::Thinking => "thinking",
        State::WaitingApproval => "waiting for approval",
        State::ModelDown => "model not running",
        State::Asleep => "model asleep",
        State::Loading => "loading the model",
    }
}

/// The logo: a cube, twelve pixels square. `1` is its top face, `2` the left, `3` the
/// right, `0` nothing. Two pixel rows make one row of text (see `tui::draw`).
pub const LOGO: [&str; 12] = [
    "000001100000",
    "000111111000",
    "011111111110",
    "211111111113",
    "222111111333",
    "222221133333",
    "222222333333",
    "222222333333",
    "222222333333",
    "022222333330",
    "000222333000",
    "000002300000",
];

/// The name, drawn to sit beside the cube. Five rows, 41 columns.
pub const WORDMARK: [&str; 5] = [
    r"                       _         _ ",
    r"  ___  _ __ ___   __ _| | ____ _(_)",
    r" / _ \| '_ ` _ \ / _` | |/ / _` | |",
    r"| (_) | | | | | | (_| |   < (_| | |",
    r" \___/|_| |_| |_|\__,_|_|\_\__,_|_|",
];

pub fn yolo(on: bool) -> &'static str {
    if on {
        "Yolo is on: Omakai runs everything without asking, also what is asked from a channel. What it refuses outright is still refused, and a read-only channel stays read-only. Turn it off with: omakai yolo off"
    } else {
        "Yolo is off: Omakai asks before anything that changes your system."
    }
}

pub fn approval_mode(mode: omakai_proto::ApprovalMode) -> &'static str {
    match mode {
        omakai_proto::ApprovalMode::Ask => "Mode is ask: Omakai asks before anything that changes your system.",
        omakai_proto::ApprovalMode::Auto => {
            "Mode is auto: the configured CapyCTL decision model decides when a change can run automatically and when to ask. Hard-denied and always-ask actions stay protected. Switch back with: omakai mode ask"
        }
        omakai_proto::ApprovalMode::Yolo => {
            "Mode is yolo: Omakai runs everything without asking, also what is asked from a channel. What it refuses outright is still refused, and a read-only channel stays read-only. Switch back with: omakai mode ask"
        }
    }
}

pub fn keep(mode: omakai_proto::KeepMode) -> &'static str {
    match mode {
        omakai_proto::KeepMode::Smart => "Smart: the model sleeps while unused and loads when a question is coming.",
        omakai_proto::KeepMode::AlwaysOn => "Always on: the model stays loaded.",
    }
}

pub fn model(model: &ActiveModel) -> String {
    format!("{} ({} context, {})", model.recipe, tokens(model.context_tokens), model.location)
}

/// How long ago `then` was, in the largest sensible unit.
pub fn age(now: i64, then: i64) -> String {
    let secs = (now - then).max(0);
    match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// A tool's summary as one line: its first line, with `…` when more lines follow. The
/// summary of a write holds the whole text for the approval question; where a step is
/// only named (the chat's tool line, one-shot notes, a trigger's log) it must not spill
/// over the screen.
pub fn one_line(text: &str) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    if lines.next().is_some() { format!("{first} …") } else { first.to_string() }
}

pub fn first_line(text: &str) -> &str {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

/// Cut to `width` terminal columns, ending in `…` when something was dropped.
pub fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// Word-wrap to `width` columns, keeping the text's own line breaks.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        // Keep indentation (code, lists) on the first line of each paragraph.
        let body = raw.trim_start_matches(' ');
        let mut used = (raw.len() - body.len()).min(width / 2);
        let mut line = " ".repeat(used);
        let mut fresh = true;
        for word in body.split(' ') {
            let w = word.width();
            if !fresh && used + 1 + w > width {
                out.push(std::mem::take(&mut line));
                used = 0;
                fresh = true;
            }
            if !fresh {
                line.push(' ');
                used += 1;
            }
            fresh = false;
            // A word longer than the line is broken by characters.
            for c in word.chars() {
                let cw = c.width().unwrap_or(0);
                if used + cw > width && used > 0 {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                }
                line.push(c);
                used += cw;
            }
        }
        out.push(line);
    }
    out
}

/// Left-align cells into columns; the last column is not padded.
pub fn table(rows: &[Vec<String>]) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..columns).map(|c| rows.iter().filter_map(|r| r.get(c)).map(|s| s.width()).max().unwrap_or(0)).collect();
    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (c, cell) in row.iter().enumerate() {
                line.push_str(cell);
                if c + 1 < row.len() {
                    line.push_str(&" ".repeat(widths[c] - cell.width() + 2));
                }
            }
            line.trim_end().to_string()
        })
        .collect()
}

pub fn status_lines(s: &Status) -> Vec<String> {
    let mut out = vec![format!("omakaid {} · {}", s.version, state(s.state))];
    out.push(match (&s.model, &s.asleep) {
        (Some(m), _) => format!("model    {}", model(m)),
        (None, _) if s.model_problem.is_some() && s.state != State::Loading => format!("model    not running. {}", s.model_problem.as_deref().unwrap_or_default()),
        (None, Some(name)) if s.state == State::Loading => format!("model    {name} is loading"),
        (None, Some(name)) => format!("model    {name} is asleep; it loads when you ask"),
        (None, None) => "model    none running. Choose one with: omakai model".into(),
    });
    let effective_mode = if s.approval_mode == omakai_proto::ApprovalMode::Ask && s.yolo {
        omakai_proto::ApprovalMode::Yolo
    } else {
        s.approval_mode
    };
    match effective_mode {
        omakai_proto::ApprovalMode::Yolo => {
            out.push("approve  yolo: everything is allowed without asking, also from channels".into());
        }
        omakai_proto::ApprovalMode::Auto => {
            out.push("approve  auto: decision model decides when to ask".into());
        }
        omakai_proto::ApprovalMode::Ask => {}
    }
    if s.keep == omakai_proto::KeepMode::AlwaysOn {
        out.push("keep     always on".into());
    }
    if !s.pending_approvals.is_empty() {
        let list: Vec<String> = s.pending_approvals.iter().map(|a| format!("{} {}", a.id, a.summary)).collect();
        out.push(format!("approve  {}", list.join(" · ")));
    }
    if !s.pending_secrets.is_empty() {
        let list: Vec<String> = s
            .pending_secrets
            .iter()
            .map(|r| format!("{} {} ({})", r.id, r.name, r.prompt))
            .collect();
        out.push(format!("secret   {}", list.join(" · ")));
    }
    if !s.busy_sessions.is_empty() {
        out.push(format!("busy     {}", s.busy_sessions.join(" ")));
    }
    out
}

/// One line for `omakai watch` without `--json`.
pub fn status_brief(s: &Status) -> String {
    let model = s.model.as_ref().map(|m| m.recipe.as_str()).or(s.asleep.as_deref()).unwrap_or("no model");
    match s.pending_approvals.len() {
        0 => format!("{} · {}", state(s.state), model),
        n => format!("{} · {} · {} to approve", state(s.state), model, n),
    }
}

/// The cells of one recipe row; shared by `model list` and the picker.
pub fn recipe_cells(r: &RecipeInfo) -> Vec<String> {
    let unknown = || "-".to_string();
    let note = match &r.unfit_reason {
        Some(reason) => format!("does not fit: {reason}"),
        None => {
            // What to know before choosing it comes before what its author wrote.
            let mut parts = vec![];
            if r.recommended {
                parts.push("recommended for this machine".to_string());
            }
            parts.extend(r.needs_setup.clone());
            let lead = parts.join(". ");
            match (lead.is_empty(), r.description.is_empty()) {
                (true, _) => r.description.clone(),
                (false, true) => lead,
                (false, false) => format!("{lead}. {}", r.description),
            }
        }
    };
    let state = match (&r.needs_setup, r.downloaded) {
        (Some(_), _) => "needs setup",
        (None, true) => "downloaded",
        (None, false) => "not downloaded",
    };
    vec![
        format!("{} {}", if r.active { "*" } else { " " }, r.name),
        // Who runs it. Blank from a daemon older than providers.
        if r.provider.is_empty() { unknown() } else { r.provider.clone() },
        r.context_tokens.map_or_else(unknown, tokens),
        r.tokens_per_second.map_or_else(unknown, |t| format!("{t:.0} t/s")),
        r.tool_call_score.clone().unwrap_or_else(unknown),
        r.download_mib.map_or_else(unknown, size),
        state.into(),
        note,
    ]
}

pub fn recipe_rows(recipes: &[RecipeInfo]) -> Vec<String> {
    table(&recipes.iter().map(recipe_cells).collect::<Vec<_>>())
}

/// The command a new user runs to get a local model working.
pub const MODEL_SETUP: &str = "omakai model setup";

/// A model that can be switched to now without fetching or installing anything.
pub fn usable_now(r: &RecipeInfo) -> bool {
    r.active || (r.unfit_reason.is_none() && r.downloaded && r.needs_setup.is_none())
}

/// The order people read models in, shared by `model list` and the picker: the one in
/// use, the recommended one, those ready to use, those that fit but need a download or
/// setup, and last those this machine cannot run. By name within each.
pub fn recipe_order(recipes: &[RecipeInfo]) -> Vec<RecipeInfo> {
    let rank = |r: &RecipeInfo| match r {
        r if r.active => 0,
        r if r.unfit_reason.is_some() => 4,
        r if r.recommended => 1,
        r if r.downloaded && r.needs_setup.is_none() => 2,
        _ => 3,
    };
    let mut ordered = recipes.to_vec();
    ordered.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    ordered
}

/// One line of `model list` as people read it; `dim` lines are set back on a terminal.
#[derive(Debug, Clone, PartialEq)]
pub struct ListLine {
    pub text: String,
    pub dim: bool,
}

/// `model list` for people: a heading, the models in [`recipe_order`], and what to do
/// next. Models this machine cannot run are counted in one line unless `all` is set;
/// when no model fits they are listed anyway, since an empty table says nothing.
pub fn recipe_list(recipes: &[RecipeInfo], all: bool) -> Vec<ListLine> {
    let ordered = recipe_order(recipes);
    let fits = |r: &RecipeInfo| r.active || r.unfit_reason.is_none();
    let hidden = if all || !ordered.iter().any(fits) { 0 } else { ordered.iter().filter(|r| !fits(r)).count() };
    let shown: Vec<&RecipeInfo> = ordered.iter().filter(|r| hidden == 0 || fits(r)).collect();

    let heading = ["  MODEL", "SOURCE", "CONTEXT", "SPEED", "TOOLS", "SIZE", "STATE", "ABOUT"].map(String::from).to_vec();
    let mut cells = vec![heading];
    cells.extend(shown.iter().map(|r| recipe_cells(r)));
    let dim = std::iter::once(true).chain(shown.iter().map(|r| r.unfit_reason.is_some()));
    let mut lines: Vec<ListLine> = table(&cells).into_iter().zip(dim).map(|(text, dim)| ListLine { text, dim }).collect();

    let mut plain = |text: String| lines.push(ListLine { text, dim: false });
    match hidden {
        0 => {}
        1 => plain("1 more does not fit this machine. See it with: omakai model list --all".into()),
        n => plain(format!("{n} more do not fit this machine. See them with: omakai model list --all")),
    }
    if !recipes.iter().any(usable_now) {
        plain(format!("No model can be used yet. Set one up with: {MODEL_SETUP}"));
    } else if shown.iter().any(|r| r.needs_setup.is_some()) {
        plain(format!("To use a model that needs CapyCTL, run: {MODEL_SETUP}"));
    }
    lines
}

pub fn mcp_rows(servers: &[McpServerInfo]) -> Vec<String> {
    let rows: Vec<Vec<String>> = servers
        .iter()
        .map(|s| {
            let tools = match s.tools {
                1 => "1 tool".to_string(),
                n => format!("{n} tools"),
            };
            let mut target = s.target.clone();
            if let Some(detail) = &s.detail {
                target = format!("{target} ({})", first_line(detail));
            }
            vec![s.name.clone(), s.state.replace('_', " "), s.transport.clone(), tools, target]
        })
        .collect();
    table(&rows)
}

/// One row per preset: its id, how it authenticates, what it is for.
pub fn mcp_catalog_rows(presets: &[omakai_mcp::Preset]) -> Vec<String> {
    mcp_catalog_rows_marked(presets, |_| None)
}

/// The same rows, with a mark in front of the description of the presets that have one: in
/// front, so a row cut to a narrow window still shows it.
pub fn mcp_catalog_rows_marked(presets: &[omakai_mcp::Preset], mark: impl Fn(&omakai_mcp::Preset) -> Option<String>) -> Vec<String> {
    let rows: Vec<Vec<String>> = presets
        .iter()
        .map(|p| {
            let description = match mark(p) {
                Some(mark) => format!("({mark}) {}", p.description),
                None => p.description.to_string(),
            };
            vec![p.id.to_string(), p.auth_label().to_string(), description]
        })
        .collect();
    table(&rows)
}

/// A server's target as the chat may show it: without what a URL can carry as a credential
/// (`user:password@`, the query string). `mcp list` prints the target as it was given.
pub fn mcp_target_shown(target: &str) -> String {
    let words: Vec<String> = target
        .split(' ')
        .map(|word| {
            let Some((scheme, rest)) = word.split_once("://") else { return word.to_string() };
            let (rest, query) = match rest.split_once('?') {
                Some((rest, _)) => (rest, "?…"),
                None => (rest, ""),
            };
            // Everything before the last `@` goes, even past a `/`: a password is not always
            // encoded, and hiding too much of a path is the cheaper mistake.
            match rest.rsplit_once('@') {
                Some((_, shown)) => format!("{scheme}://…@{shown}{query}"),
                None => format!("{scheme}://{rest}{query}"),
            }
        })
        .collect();
    words.join(" ")
}

pub fn channel_rows(channels: &[omakai_proto::ChannelInfo]) -> Vec<String> {
    let rows: Vec<Vec<String>> = channels
        .iter()
        .map(|c| {
            let approvals = match c.approvals.as_str() {
                "yolo" => "yolo, nothing is asked",
                "auto" => "auto, decision model decides",
                "read_only" => "read-only, changes are refused",
                _ => "asks in the chat, unless yolo is on",
            };
            let mut state = c.state.clone();
            if let Some(detail) = &c.detail {
                state = format!("{state}: {}", first_line(detail));
            }
            vec![c.name.clone(), c.kind.clone(), approvals.to_string(), state]
        })
        .collect();
    table(&rows)
}

/// Text from a skill file is written by someone else and is printed to a terminal, so control
/// characters (which could move the cursor, recolour or rewrite what the user sees) are dropped.
fn printable(text: &str) -> String {
    text.chars().filter(|c| *c == '\t' || !c.is_control()).collect()
}

pub fn skill_rows(skills: &[SkillInfo]) -> Vec<String> {
    let rows: Vec<Vec<String>> = skills
        .iter()
        .map(|s| {
            let state = if s.enabled { "enabled" } else { "disabled" };
            let source = if s.source.is_empty() { "-" } else { s.source.as_str() };
            vec![printable(&s.name), state.to_string(), printable(source), printable(first_line(&s.description))]
        })
        .collect();
    table(&rows)
}

pub fn skill_modal_rows(skills: &[SkillInfo]) -> Vec<String> {
    let rows: Vec<Vec<String>> = skills
        .iter()
        .map(|s| {
            let badge = if s.enabled { "[on]" } else { "[off]" };
            let source = if s.source.is_empty() { "-" } else { s.source.as_str() };
            vec![badge.to_string(), printable(&s.name), printable(source), printable(first_line(&s.description))]
        })
        .collect();
    table(&rows)
}

pub fn skill_detail_lines(detail: &SkillDetail) -> Vec<String> {
    let state = if detail.info.enabled { "enabled" } else { "disabled" };
    let source = if detail.info.source.is_empty() { "-" } else { detail.info.source.as_str() };
    let mut out = vec![
        format!("{} ({state}, {})", printable(&detail.info.name), printable(source)),
        format!("  path: {}", printable(&detail.info.path)),
        format!("  description: {}", printable(&detail.info.description)),
    ];
    if !detail.files.is_empty() {
        out.push(format!("  files: {}", printable(&detail.files.join(", "))));
    }
    if !detail.body.is_empty() {
        out.push(String::new());
        out.extend(detail.body.lines().map(printable));
    }
    out
}

/// One row per session. With `origins`, each row also says where the session came from.
pub fn session_rows(sessions: &[SessionInfo], now: i64, origins: bool) -> Vec<String> {
    let rows: Vec<Vec<String>> = sessions
        .iter()
        .map(|s| {
            let turns = match s.turns {
                1 => "1 turn".to_string(),
                n => format!("{n} turns"),
            };
            let mut row = vec![s.id.clone(), age(now, s.updated_at), turns];
            if origins {
                row.push(first_line(&s.origin).to_string());
            }
            row.push(first_line(&s.title).to_string());
            row
        })
        .collect();
    table(&rows)
}

pub fn site_rows(sites: &[SiteInfo], now: i64) -> Vec<String> {
    let rows: Vec<Vec<String>> = sites.iter().map(|s| vec![first_line(&s.site).to_string(), format!("allowed {}", age(now, s.allowed_at))]).collect();
    table(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_of_several_lines_is_named_by_its_first() {
        assert_eq!(one_line("omarchy theme set nord"), "omarchy theme set nord");
        assert_eq!(one_line("skill write helper\ndescription: Help.\nbody (9 characters):\n# Helper\n"), "skill write helper …");
        assert_eq!(one_line("\n  shell cat <<EOF  \nline\nEOF"), "shell cat <<EOF …");
        assert_eq!(one_line(""), "");
    }

    #[test]
    fn skill_text_cannot_send_control_sequences_to_the_terminal() {
        let info = SkillInfo {
            name: "demo\u{1b}[2J".into(),
            description: "Desc\u{1b}]0;title\u{7}\u{9b}31m".into(),
            path: "/p/SKILL.md\r".into(),
            enabled: true,
            source: "user".into(),
        };
        let detail = SkillDetail {
            info: info.clone(),
            files: vec!["a\u{1b}[1A.sh".into()],
            body: "# Demo\n\u{1b}[31mred\u{8}\u{8}\n\tkept".into(),
        };
        let mut lines = skill_detail_lines(&detail);
        lines.extend(skill_rows(std::slice::from_ref(&info)));
        lines.extend(skill_modal_rows(&[info]));
        for line in &lines {
            assert!(line.chars().all(|c| c == '\t' || !c.is_control()), "{line:?}");
        }
        assert!(lines.iter().any(|l| l == "\tkept"), "{lines:?}");
    }

    #[test]
    fn token_counts_are_short() {
        assert_eq!(tokens(900), "900");
        assert_eq!(tokens(32768), "32k");
        assert_eq!(tokens(32000), "32k");
        assert_eq!(tokens(80000), "80k");
        assert_eq!(tokens(300000), "300k");
    }

    #[test]
    fn sizes_use_gb_from_1024_mib() {
        assert_eq!(size(512), "512 MB");
        assert_eq!(size(1024), "1 GB");
        assert_eq!(size(5200), "5.1 GB");
    }

    #[test]
    fn ages() {
        assert_eq!(age(100, 90), "now");
        assert_eq!(age(1000, 100), "15m");
        assert_eq!(age(10_000, 0), "2h");
        assert_eq!(age(200_000, 0), "2d");
        assert_eq!(age(0, 50), "now");
    }

    #[test]
    fn wrap_keeps_line_breaks_and_breaks_long_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("", 5), [""]);
        assert_eq!(wrap("ab cdefgh", 4), ["ab", "cdef", "gh"]);
        for line in wrap("the quick brown fox jumps over the lazy dog 日本語のテキスト", 9) {
            assert!(line.width() <= 9, "{line:?}");
        }
    }

    #[test]
    fn truncate_fits_the_width() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a long sentence", 7), "a long…");
        assert!(truncate("日本語のテキスト", 7).width() <= 7);
    }

    #[test]
    fn session_rows_say_where_a_session_came_from_only_when_asked() {
        let s = |id: &str, origin: &str| SessionInfo { id: id.into(), title: "Dark theme".into(), updated_at: 100, turns: 1, origin: origin.into(), space: None };
        let sessions = [s("s1", "desktop"), s("s2", "channel:telegram")];
        assert_eq!(session_rows(&sessions[..1], 100, false), ["s1  now  1 turn  Dark theme"]);
        assert_eq!(
            session_rows(&sessions, 100, true),
            ["s1  now  1 turn  desktop           Dark theme", "s2  now  1 turn  channel:telegram  Dark theme"]
        );
    }

    #[test]
    fn tables_align_and_do_not_pad_the_end() {
        let rows = vec![vec!["a".to_string(), "bb".into(), "c".into()], vec!["aaa".into(), "b".into(), String::new()]];
        assert_eq!(table(&rows), ["a    bb  c", "aaa  b"]);
    }

    #[test]
    fn recipe_row_shows_unknowns_as_dashes() {
        let r = RecipeInfo { name: "x".into(), description: "d".into(), ..Default::default() };
        assert_eq!(recipe_rows(&[r]), ["  x  -  -  -  -  -  not downloaded  d"]);
    }

    #[test]
    fn the_recommended_recipe_says_so() {
        let r = RecipeInfo { name: "x".into(), description: "Fast.".into(), recommended: true, ..Default::default() };
        assert_eq!(recipe_rows(&[r]), ["  x  -  -  -  -  -  not downloaded  recommended for this machine. Fast."]);
        let unfit = RecipeInfo { name: "x".into(), unfit_reason: Some("needs 8 GB".into()), ..Default::default() };
        assert_eq!(recipe_rows(&[unfit]), ["  x  -  -  -  -  -  not downloaded  does not fit: needs 8 GB"]);
    }

    fn named(name: &str) -> RecipeInfo {
        RecipeInfo { name: name.into(), downloaded: true, ..Default::default() }
    }

    fn texts(lines: &[ListLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn the_list_has_headings_as_wide_as_its_rows() {
        let r = RecipeInfo { provider: "capyctl".into(), context_tokens: Some(32768), description: "Fast.".into(), ..named("a-long-model-name") };
        let lines = recipe_list(&[r], false);
        assert_eq!(
            texts(&lines),
            ["  MODEL              SOURCE   CONTEXT  SPEED  TOOLS  SIZE  STATE       ABOUT", "  a-long-model-name  capyctl  32k      -      -      -     downloaded  Fast."]
        );
        assert_eq!(lines.iter().map(|l| l.dim).collect::<Vec<_>>(), [true, false], "only the heading is set back");
    }

    #[test]
    fn the_list_is_ordered_for_someone_choosing() {
        let rows = [
            RecipeInfo { unfit_reason: Some("too big".into()), ..named("a-unfit") },
            RecipeInfo { downloaded: false, ..named("b-to-download") },
            RecipeInfo { needs_setup: Some("needs CapyCTL, which is not installed".into()), ..named("c-waiting") },
            named("e-ready"),
            named("d-ready"),
            RecipeInfo { recommended: true, downloaded: false, ..named("y-recommended") },
            RecipeInfo { active: true, ..named("z-active") },
        ];
        let names: Vec<String> = recipe_order(&rows).into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["z-active", "y-recommended", "d-ready", "e-ready", "b-to-download", "c-waiting", "a-unfit"]);
    }

    #[test]
    fn models_that_do_not_fit_are_counted_unless_all_are_asked_for() {
        let unfit = |name: &str| RecipeInfo { unfit_reason: Some("needs 24 GB".into()), ..named(name) };
        let rows = [unfit("big"), named("small"), unfit("huge")];
        let lines = recipe_list(&rows, false);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[1].text.starts_with("  small"));
        assert_eq!(lines[2], ListLine { text: "2 more do not fit this machine. See them with: omakai model list --all".into(), dim: false });
        assert_eq!(recipe_list(&rows[..2], false)[2].text, "1 more does not fit this machine. See it with: omakai model list --all");

        let lines = recipe_list(&rows, true);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[2].text.starts_with("  big") && lines[2].text.ends_with("does not fit: needs 24 GB") && lines[2].dim);
        assert!(lines[3].text.starts_with("  huge") && lines[3].dim);
        assert!(!lines[1].dim);
    }

    #[test]
    fn when_no_model_fits_they_are_listed_anyway() {
        let unfit = |name: &str| RecipeInfo { unfit_reason: Some("needs 24 GB".into()), ..named(name) };
        let lines = recipe_list(&[unfit("big"), unfit("huge")], false);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[1].text.contains("does not fit: needs 24 GB") && lines[1].dim);
        assert_eq!(lines[3].text, "No model can be used yet. Set one up with: omakai model setup");
        assert!(!texts(&lines).iter().any(|l| l.contains("--all")));
    }

    #[test]
    fn a_model_that_needs_setup_says_so_and_the_list_names_the_command() {
        let waiting = RecipeInfo {
            needs_setup: Some("needs CapyCTL, which is not installed".into()),
            recommended: true,
            downloaded: false,
            description: "Quick.".into(),
            ..named("qwen")
        };
        // Something else can be used meanwhile: the line is about the model that waits.
        let lines = recipe_list(&[waiting.clone(), named("inkling")], false);
        assert_eq!(
            texts(&lines),
            [
                "  MODEL    SOURCE  CONTEXT  SPEED  TOOLS  SIZE  STATE        ABOUT",
                "  qwen     -       -        -      -      -     needs setup  recommended for this machine. needs CapyCTL, which is not installed. Quick.",
                "  inkling  -       -        -      -      -     downloaded",
                "To use a model that needs CapyCTL, run: omakai model setup",
            ]
        );
        // Nothing else: one line for the new user, not two that say the same.
        let lines = recipe_list(&[waiting], false);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].text, "No model can be used yet. Set one up with: omakai model setup");
        // No such row shown, no such line.
        assert_eq!(recipe_list(&[named("inkling")], false).len(), 2);
    }

    #[test]
    fn a_shown_target_drops_what_a_url_can_carry_as_a_credential() {
        assert_eq!(mcp_target_shown("npx -y files-server /srv/files"), "npx -y files-server /srv/files");
        assert_eq!(mcp_target_shown("https://mcp.linear.app/mcp"), "https://mcp.linear.app/mcp");
        assert_eq!(mcp_target_shown("https://example.com/mcp?api_key=abc&x=1"), "https://example.com/mcp?…");
        assert_eq!(mcp_target_shown("https://me:pw@example.com"), "https://…@example.com");
        assert_eq!(mcp_target_shown("run postgresql://me:p@ss@db.example:5432/app?k=v --ro"), "run postgresql://…@db.example:5432/app?… --ro");
        assert_eq!(mcp_target_shown("postgresql://me:p/w@db.example/app"), "postgresql://…@db.example/app");
    }
}
