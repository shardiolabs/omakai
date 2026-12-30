//! The skills shipped in `skills/` are the product: a small model follows them literally.
//! Every one must parse, stay short, and name only Omarchy commands that exist on 4.5.

use omakai_core::{CancellationToken, SkillSource, SystemProfile, ToolCtx};
use omakai_skills::{Skills, index_text, load_skill_tool};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::PathBuf;

const EXPECTED: [&str; 18] = [
    "browser-navigation",
    "computer-use",
    "create-skill",
    "find-files",
    "local-models",
    "manage-triggers",
    "omakai-self",
    "omarchy-displays",
    "omarchy-keybindings",
    "omarchy-packages",
    "omarchy-themes",
    "omarchy-troubleshooting",
    "omarchy-windows",
    "quick-reference",
    "root-commands",
    "spaces",
    "sub-agents",
    "vault",
];

const EXPECTED_GENERIC: [&str; 11] = [
    "browser-navigation",
    "computer-use",
    "create-skill",
    "find-files",
    "local-models",
    "manage-triggers",
    "omakai-self",
    "quick-reference",
    "spaces",
    "sub-agents",
    "vault",
];

const OMARCHY_GATED: [&str; 7] = [
    "omarchy-displays",
    "omarchy-keybindings",
    "omarchy-packages",
    "omarchy-themes",
    "omarchy-troubleshooting",
    "omarchy-windows",
    "root-commands",
];

/// Skills whose tools must be discovered through `find_tools` before calling `call_tool`.
/// Every other skill must name one of the tools the model always has (`omarchy`, `hyprctl`,
/// `shell`, or direct `call_tool`).
const DEFERRED_ONLY: [&str; 5] = ["computer-use", "local-models", "spaces", "sub-agents", "vault"];

fn skills_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../skills")
}

fn bundled() -> std::sync::Arc<Skills> {
    Skills::with_dirs_for_profile(vec![skills_dir()], SystemProfile::Omarchy).unwrap()
}

fn bundled_generic() -> std::sync::Arc<Skills> {
    Skills::with_dirs_for_profile(vec![skills_dir()], SystemProfile::Generic).unwrap()
}

struct Catalog {
    /// Routes without the leading `omarchy `, e.g. `theme set`. Aliases included.
    routes: BTreeSet<String>,
    binaries: BTreeSet<String>,
    longest: usize,
}

fn catalog() -> Catalog {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../omakai-omarchy/tests/fixtures/commands.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut routes = BTreeSet::new();
    let mut binaries = BTreeSet::new();
    for c in json["commands"].as_array().unwrap() {
        binaries.insert(c["binary"].as_str().unwrap().to_string());
        let all = c["routes"].as_array().unwrap().iter().chain(c["aliases"].as_array().unwrap());
        for r in all.chain(std::iter::once(&c["route"])) {
            routes.insert(r.as_str().unwrap().strip_prefix("omarchy ").unwrap().to_string());
        }
    }
    assert_eq!(json["commands"].as_array().unwrap().len(), 429, "the Omarchy 4.5 fixture");
    let longest = routes.iter().map(|r| r.split(' ').count()).max().unwrap();
    Catalog { routes, binaries, longest }
}

/// Text inside fenced blocks and inline code spans: the only places a skill names a command.
fn code_fragments(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push(line.to_string());
        } else {
            out.extend(line.split('`').skip(1).step_by(2).map(str::to_string));
        }
    }
    assert!(!in_fence, "unclosed code fence");
    out
}

/// Each `omarchy <words>` / `omarchy: <words>` in a fragment, as the words that follow.
fn omarchy_commands(fragment: &str) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    let mut rest = fragment;
    while let Some(at) = rest.find("omarchy") {
        let before_ok = rest[..at].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '/' && c != '.');
        let after = &rest[at + "omarchy".len()..];
        rest = after;
        let Some(tail) = after.strip_prefix(": ").or_else(|| after.strip_prefix(' ')) else { continue };
        // `{ omarchy = "browser" }` is a Lua table key in a keybinding, not a command.
        if !before_ok || tail.starts_with('=') {
            continue;
        }
        let words: Vec<String> = tail
            .split(' ')
            .take_while(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            .map(str::to_string)
            .collect();
        found.push(words);
    }
    found
}

fn check_command(words: &[String], catalog: &Catalog) -> Result<(), String> {
    if words.first().map(String::as_str) == Some("help") {
        return Ok(()); // the tool's own search sub-command
    }
    for n in (1..=words.len().min(catalog.longest)).rev() {
        if catalog.routes.contains(&words[..n].join(" ")) {
            return Ok(());
        }
    }
    Err(format!("`omarchy {}` is not a command in Omarchy 4.5", words.join(" ")))
}

#[test]
fn the_checker_itself_catches_a_wrong_command() {
    let c = catalog();
    let cmds = |s: &str| omarchy_commands(s);
    assert_eq!(cmds("omarchy: theme set nord"), [["theme", "set", "nord"]]);
    assert_eq!(cmds("run omarchy theme set <name> now"), [["theme", "set"]]);
    assert_eq!(cmds("x \"omarchy pkg aur add foo\""), [["pkg", "aur", "add"]]);
    assert!(cmds("omarchy-debug --print ~/.config/omarchy/x /usr/share/omarchy/ y").is_empty());
    assert!(cmds("{ omarchy = \"browser\" }").is_empty());
    assert!(check_command(&["theme".into(), "set".into(), "nord".into()], &c).is_ok());
    assert!(check_command(&["screenshot".into()], &c).is_ok(), "aliases count");
    assert!(check_command(&["help".into(), "wifi".into()], &c).is_ok());
    // In the upstream source but not in 4.5:
    assert!(check_command(&["hyprland".into(), "monitor".into(), "resolution".into()], &c).is_err());
    assert!(check_command(&["icons".into(), "list".into()], &c).is_err());
    assert!(check_command(&["models".into()], &c).is_err());
    assert!(check_command(&["theme".into()], &c).is_err(), "a bare group is not a command");
    assert!(check_command(&[], &c).is_err());
}

#[test]
fn every_bundled_skill_parses() {
    let skills = bundled();
    assert!(skills.warnings().is_empty(), "{:#?}", skills.warnings());
    let names: Vec<String> = skills.index().into_iter().map(|s| s.name).collect();
    assert_eq!(names, EXPECTED);
    for meta in skills.index() {
        let dir = meta.path.parent().unwrap().file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(dir, meta.name, "directory and name must match (Agent Skills format)");
        let d = &meta.description;
        assert!(d.chars().count() <= 160, "{}: description is {} chars; the index cuts at 160", meta.name, d.chars().count());
        assert!(d.chars().count() >= 40, "{}: description too short to pick the skill by", meta.name);
    }
}

#[test]
fn every_bundled_skill_fits_a_small_model() {
    let skills = bundled();
    for meta in skills.index() {
        let body = skills.load(&meta.name).unwrap();
        let words = body.split_whitespace().count();
        assert!(words <= 1200, "{}: {words} words, limit 1200", meta.name);
        assert!(body.len() <= 6000, "{}: {} bytes; load_skill cuts at 6000", meta.name, body.len());
        assert!(words >= 120, "{}: {words} words is too thin to be useful", meta.name);
    }
    // The whole index is a few lines of the fixed prompt (budget: 4k tokens for everything).
    // This counts every bundled skill, also the six that are only offered while their
    // feature is turned on (browser, computer, vault, spaces, root, sub-agents), so no machine has all of it
    // by default. It grew by one line each for `local-models`, `sub-agents`, and `computer-use`; a new skill is paid for here too.
    let index = index_text(&skills.index());
    assert!(index.len() < 2500, "index is {} bytes", index.len());
}

#[test]
fn every_omarchy_command_in_a_bundled_skill_exists_in_4_5() {
    let catalog = catalog();
    let skills = bundled();
    let mut problems = Vec::new();
    let mut checked = 0;
    for meta in skills.index() {
        let body = skills.load(&meta.name).unwrap();
        let mut per_skill = 0;
        for fragment in code_fragments(&body) {
            for words in omarchy_commands(&fragment) {
                per_skill += 1;
                if let Err(e) = check_command(&words, &catalog) {
                    problems.push(format!("{}: {e}  (in: {fragment})", meta.name));
                }
            }
            // Binaries called by their file name, e.g. `omarchy-debug`.
            for token in fragment.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '/' || c == '.' || c == '_' || c == '~')) {
                if token.starts_with("omarchy-") && !EXPECTED.contains(&token) && !catalog.binaries.contains(token) {
                    problems.push(format!("{}: `{token}` is not a binary in Omarchy 4.5  (in: {fragment})", meta.name));
                }
            }
        }
        if meta.name.starts_with("omarchy-") {
            assert!(per_skill >= 1, "{}: names no omarchy command; is the extractor broken?", meta.name);
        }
        checked += per_skill;
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    assert!(checked >= 40, "only {checked} commands checked; is the extractor broken?");
}

#[test]
fn skills_say_which_tool_to_call() {
    let skills = bundled();
    for meta in skills.index() {
        let body = skills.load(&meta.name).unwrap();
        let fragments = code_fragments(&body);
        let uses = |tool: &str| fragments.iter().any(|f| f.trim_start().starts_with(&format!("{tool}: ")));
        if DEFERRED_ONLY.contains(&meta.name.as_str()) {
            assert!(uses("find_tools") && uses("call_tool"), "{}: no `find_tools:` and `call_tool:` lines", meta.name);
        } else {
            assert!(
                uses("omarchy") || uses("hyprctl") || uses("shell") || uses("call_tool"),
                "{}: no `tool: argument` line",
                meta.name
            );
        }
        // Tool lines never repeat the binary: the omarchy tool takes "theme set x", not "omarchy theme set x".
        for f in &fragments {
            let f = f.trim_start();
            assert!(!f.starts_with("omarchy: omarchy "), "{}: {f}", meta.name);
            assert!(!f.starts_with("hyprctl: hyprctl "), "{}: {f}", meta.name);
        }
        // Skills that point at each other must point at something real.
        for f in &fragments {
            if let Some(name) = f.strip_prefix("load_skill: ") {
                assert!(EXPECTED.contains(&name.trim()), "{}: load_skill of unknown `{name}`", meta.name);
            }
        }
    }
}

fn check_call_tool_json(payload: &str) -> Result<(), String> {
    let parsed: serde_json::Value =
        serde_json::from_str(payload.trim()).map_err(|e| format!("`call_tool:` example is not valid JSON: {e}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("`call_tool:` example must be a JSON object".into());
    };
    if !obj.get("name").and_then(|v| v.as_str()).is_some_and(|n| !n.is_empty()) {
        return Err("`call_tool:` example must have a non-empty string `\"name\"`".into());
    }
    if !obj.get("arguments").is_some_and(|v| v.is_object()) {
        return Err("`call_tool:` example must have a JSON object `\"arguments\"`".into());
    }
    Ok(())
}

#[test]
fn every_call_tool_example_is_valid_json() {
    assert!(check_call_tool_json(r#"{"name": "browser__snapshot", "arguments": {}}"#).is_ok());
    assert!(check_call_tool_json(r#"browser__snapshot {}"#).is_err());
    assert!(check_call_tool_json(r#"{"name": "browser__snapshot"}"#).is_err());
    assert!(check_call_tool_json(r#"{"arguments": {}}"#).is_err());

    let skills = bundled();
    let mut checked = 0;
    for meta in skills.index() {
        let body = skills.load(&meta.name).unwrap();
        for f in code_fragments(&body) {
            if let Some(payload) = f.trim_start().strip_prefix("call_tool: ") {
                checked += 1;
                if let Err(why) = check_call_tool_json(payload) {
                    panic!("{}: {why} in `{f}`", meta.name);
                }
            }
        }
    }
    assert!(checked >= 30, "only {checked} `call_tool: ` examples checked");
}

#[tokio::test]
async fn generic_profile_filters_omarchy_skills_and_cleans_quick_reference() {
    let omarchy = bundled();
    let unfiltered = Skills::with_dirs(vec![skills_dir()]).unwrap();
    let generic = bundled_generic();
    assert!(generic.warnings().is_empty(), "{:#?}", generic.warnings());

    let names: Vec<String> = generic.index().into_iter().map(|s| s.name).collect();
    assert_eq!(names, EXPECTED_GENERIC);
    let listed: Vec<String> = generic.list_all().into_iter().map(|s| s.name).collect();
    assert_eq!(listed, EXPECTED_GENERIC);

    // Omarchy profile preserves byte-identical quick-reference and declares requires: [omarchy] on gated skills.
    assert_eq!(
        omarchy.load("quick-reference").unwrap(),
        unfiltered.load("quick-reference").unwrap(),
        "Omarchy quick-reference must stay byte-identical"
    );
    for gated in OMARCHY_GATED {
        let meta = omarchy.index().into_iter().find(|s| s.name == gated).unwrap();
        assert_eq!(meta.requires, ["omarchy"], "{gated} should require omarchy");
        assert!(generic.load(gated).is_err(), "{gated} must be refused by Skills::load under Generic");
        assert!(generic.show(gated).is_err(), "{gated} must be refused by Skills::show under Generic");
    }

    // Direct load_skill tool calls under Generic also refuse Omarchy-gated skills.
    let tool = load_skill_tool(generic.clone());
    let ctx = ToolCtx::new("s", PathBuf::from("/"), CancellationToken::new());
    for gated in OMARCHY_GATED {
        let out = tool.call(json!({"name": gated}), &ctx).await;
        assert!(out.is_error, "{gated} must fail load_skill on Generic: {}", out.content);
    }

    // Generic quick-reference omits Omarchy/Hyprland/Arch lines while remaining valid and useful.
    let quick = generic.load("quick-reference").unwrap();
    let lower = quick.to_ascii_lowercase();
    for forbidden in ["omarchy", "hyprctl", "hyprland", "pacman"] {
        assert!(!lower.contains(forbidden), "Generic quick-reference still mentions {forbidden}:\n{quick}");
    }
    let words = quick.split_whitespace().count();
    assert!((120..=1200).contains(&words), "Generic quick-reference has {words} words:\n{quick}");
    assert!(quick.len() <= 6000);
    let mut call_tool_examples = 0;
    for f in code_fragments(&quick) {
        if let Some(payload) = f.trim_start().strip_prefix("call_tool: ") {
            call_tool_examples += 1;
            if let Err(why) = check_call_tool_json(payload) {
                panic!("Generic quick-reference: {why} in `{f}`");
            }
        }
    }
    assert!(call_tool_examples >= 8, "only {call_tool_examples} call_tool examples in Generic quick-reference");
}
