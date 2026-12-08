//! Discovery, the prompt index, the `load_skill` tool and scaffolding.

use omakai_core::{CancellationToken, Risk, SkillMeta, SkillSource, ToolCtx};
use omakai_skills::{Skills, index_text, load_skill_tool, scaffold};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Tests that touch process environment variables take this lock.
static ENV: Mutex<()> = Mutex::new(());

fn write_skill(root: &Path, dir: &str, content: &str) -> PathBuf {
    let d = root.join(dir);
    fs::create_dir_all(&d).unwrap();
    let p = d.join("SKILL.md");
    fs::write(&p, content).unwrap();
    p
}

fn simple(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}")
}

fn ctx() -> ToolCtx {
    ToolCtx { session: "s".into(), cwd: PathBuf::from("/"), cancel: CancellationToken::new() }
}

fn names(skills: &Skills) -> Vec<String> {
    skills.index().into_iter().map(|s| s.name).collect()
}

// ---------- discovery ----------

#[test]
fn finds_skills_sorted_by_name_with_paths() {
    let t = TempDir::new().unwrap();
    let pz = write_skill(t.path(), "zeta", &simple("zeta", "Last one", "Z body\n"));
    write_skill(t.path(), "alpha", &simple("alpha", "First one", "A body\n"));
    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();

    let index = skills.index();
    assert_eq!(index.len(), 2);
    assert_eq!(index[0].name, "alpha");
    assert_eq!(index[0].description, "First one");
    assert_eq!(index[1], SkillMeta { name: "zeta".into(), description: "Last one".into(), path: pz });
    assert_eq!(skills.load("alpha").unwrap(), "A body\n");
}

#[test]
fn earlier_directory_shadows_later_ones() {
    let user = TempDir::new().unwrap();
    let system = TempDir::new().unwrap();
    write_skill(user.path(), "themes", &simple("themes", "User copy", "user body"));
    write_skill(system.path(), "themes", &simple("themes", "System copy", "system body"));
    write_skill(system.path(), "packages", &simple("packages", "Only in system", "pkg body"));

    let skills = Skills::with_dirs(vec![user.path().into(), system.path().into()]).unwrap();
    assert_eq!(names(&skills), ["packages", "themes"]);
    assert_eq!(skills.load("themes").unwrap(), "user body");
    assert_eq!(skills.index()[1].description, "User copy");
    assert!(skills.index()[1].path.starts_with(user.path()));

    // Order is what decides, not the directory.
    let flipped = Skills::with_dirs(vec![system.path().into(), user.path().into()]).unwrap();
    assert_eq!(flipped.load("themes").unwrap(), "system body");
}

#[test]
fn missing_directories_are_ignored() {
    let t = TempDir::new().unwrap();
    write_skill(t.path(), "one", &simple("one", "d", "b"));
    let skills =
        Skills::with_dirs(vec![t.path().join("does-not-exist"), t.path().to_path_buf()]).unwrap();
    assert_eq!(names(&skills), ["one"]);
    assert!(skills.warnings().is_empty());
}

#[test]
fn broken_skills_are_skipped_with_a_warning_never_fatal() {
    let t = TempDir::new().unwrap();
    write_skill(t.path(), "good", &simple("good", "Works", "ok"));
    write_skill(t.path(), "no-front-matter", "# Just markdown\n");
    write_skill(t.path(), "unclosed", "---\nname: unclosed\ndescription: never closed\n");
    write_skill(t.path(), "no-name", "---\ndescription: nameless\n---\nbody");
    write_skill(t.path(), "no-description", "---\nname: no-description\n---\nbody");
    write_skill(t.path(), "bad-name", "---\nname: Bad Name!\ndescription: d\n---\nbody");
    fs::create_dir_all(t.path().join("empty-dir")).unwrap();
    fs::write(t.path().join("stray-file.md"), "not a skill").unwrap();
    let d = t.path().join("not-utf8");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("SKILL.md"), [0xff, 0xfe, 0x00, 0x80]).unwrap();

    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    assert_eq!(names(&skills), ["good"]);

    let warnings = skills.warnings();
    assert_eq!(warnings.len(), 6, "{warnings:#?}");
    for dir in ["no-front-matter", "unclosed", "no-name", "no-description", "bad-name", "not-utf8"] {
        assert!(warnings.iter().any(|w| w.contains(dir)), "no warning names {dir}: {warnings:#?}");
    }
    // A warning says what is wrong, for a person.
    let w = warnings.iter().find(|w| w.contains("no-description")).unwrap();
    assert!(w.contains("description"), "{w}");
}

#[test]
fn a_broken_skill_does_not_shadow_a_good_one_further_down() {
    let user = TempDir::new().unwrap();
    let system = TempDir::new().unwrap();
    write_skill(user.path(), "themes", "---\nname: themes\n---\nno description");
    write_skill(system.path(), "themes", &simple("themes", "Good", "system body"));
    let skills = Skills::with_dirs(vec![user.path().into(), system.path().into()]).unwrap();
    assert_eq!(skills.load("themes").unwrap(), "system body");
}

#[test]
fn front_matter_accepts_the_yaml_that_real_skills_use() {
    let t = TempDir::new().unwrap();
    // Folded block, as Omarchy's own skill writes it.
    write_skill(
        t.path(),
        "folded",
        "---\nname: folded\ndescription: >\n  REQUIRED for desktop work.\n  Triggers: themes, fonts.\nlicense: MIT\n---\n\n# Body\n",
    );
    write_skill(t.path(), "quoted", "---\nname: \"quoted\"\ndescription: 'Use it: always'\n---\nq");
    write_skill(
        t.path(),
        "extras",
        "---\n# a comment\nmetadata:\n  name: not-this\n  description: nor this\nname: extras\nallowed-tools: a b\ndescription: Plain text\n  continued here\n---\r\nbody",
    );
    write_skill(t.path(), "crlf", "---\r\nname: crlf\r\ndescription: Windows lines\r\n---\r\nbody\r\n");
    write_skill(t.path(), "literal", "---\nname: literal\ndescription: |-\n  line one\n  line two\n---\nb");

    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    assert!(skills.warnings().is_empty(), "{:#?}", skills.warnings());
    let by_name = |n: &str| skills.index().into_iter().find(|s| s.name == n).unwrap().description;
    assert_eq!(by_name("folded"), "REQUIRED for desktop work. Triggers: themes, fonts.");
    assert_eq!(by_name("quoted"), "Use it: always");
    assert_eq!(by_name("extras"), "Plain text continued here");
    assert_eq!(by_name("crlf"), "Windows lines");
    assert_eq!(by_name("literal"), "line one line two");
    // The body starts after the front matter; leading blank lines are dropped.
    assert_eq!(skills.load("folded").unwrap(), "# Body\n");
    assert_eq!(skills.load("crlf").unwrap(), "body\r\n");
}

#[test]
fn the_front_matter_name_is_the_skill_name() {
    let t = TempDir::new().unwrap();
    write_skill(t.path(), "some-folder", &simple("real-name", "d", "b"));
    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    assert_eq!(names(&skills), ["real-name"]);
}

#[test]
fn reload_picks_up_changes_and_index_is_stable_until_then() {
    let t = TempDir::new().unwrap();
    write_skill(t.path(), "one", &simple("one", "first", "v1"));
    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    let before = skills.index();

    write_skill(t.path(), "two", &simple("two", "second", "b"));
    write_skill(t.path(), "one", &simple("one", "first", "v2"));
    assert_eq!(skills.index(), before, "index must not change before reload");
    assert_eq!(skills.load("one").unwrap(), "v1");

    skills.reload().unwrap();
    assert_eq!(names(&skills), ["one", "two"]);
    assert_eq!(skills.load("one").unwrap(), "v2");
}

#[test]
fn loading_an_unknown_skill_is_an_error_that_names_it() {
    let t = TempDir::new().unwrap();
    let skills = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    let err = skills.load("nope").unwrap_err().to_string();
    assert!(err.contains("nope"), "{err}");
}

#[test]
fn default_search_order() {
    let dirs = omakai_skills::search_dirs(
        Path::new("/cfg"),
        Some(Path::new("/home/u")),
        Path::new("/usr/share/omakai"),
        None,
    );
    assert_eq!(
        dirs[..4],
        [
            PathBuf::from("/cfg/skills"),
            PathBuf::from("/home/u/.agents/skills"),
            PathBuf::from("/usr/share/omakai/skills"),
            PathBuf::from("/home/u/.local/share/omarchy/default/agents/skills"),
        ]
    );
    // Omarchy 4 installs as a package: its skills then live under /usr/share/omarchy.
    assert_eq!(dirs[4..], [PathBuf::from("/usr/share/omarchy/default/agents/skills")]);

    let with_env = omakai_skills::search_dirs(
        Path::new("/cfg"),
        None,
        Path::new("/share"),
        Some(Path::new("/opt/omarchy")),
    );
    assert_eq!(
        with_env,
        [
            PathBuf::from("/cfg/skills"),
            PathBuf::from("/share/skills"),
            PathBuf::from("/opt/omarchy/default/agents/skills"),
            PathBuf::from("/usr/share/omarchy/default/agents/skills"),
        ]
    );
}

#[test]
fn discover_reads_the_configured_directories() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = TempDir::new().unwrap();
    let share = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    write_skill(&cfg.path().join("skills"), "mine", &simple("mine", "user skill", "u"));
    write_skill(&share.path().join("skills"), "mine", &simple("mine", "bundled", "s"));
    write_skill(&share.path().join("skills"), "bundled", &simple("bundled", "bundled", "s"));
    write_skill(&home.path().join(".agents/skills"), "agents", &simple("agents", "shared", "a"));
    write_skill(
        &home.path().join(".local/share/omarchy/default/agents/skills"),
        "omarchy",
        &simple("omarchy", "from Omarchy", "o"),
    );
    // SAFETY: guarded by ENV; no other test in this binary reads these while we hold it.
    unsafe {
        std::env::set_var("OMAKAI_CONFIG_DIR", cfg.path());
        std::env::set_var("OMAKAI_SHARE_DIR", share.path());
        std::env::set_var("HOME", home.path());
        std::env::remove_var("OMARCHY_PATH");
    }
    let skills = Skills::discover().unwrap();
    // On a machine with Omarchy installed, /usr/share/omarchy adds its own skills after these.
    let found = names(&skills);
    for name in ["agents", "bundled", "mine", "omarchy"] {
        assert!(found.iter().any(|n| n == name), "{name} missing from {found:?}");
    }
    assert_eq!(skills.load("mine").unwrap(), "u");
    assert_eq!(skills.load("omarchy").unwrap(), "o");
}

// ---------- index_text ----------

fn meta(name: &str, description: &str) -> SkillMeta {
    SkillMeta { name: name.into(), description: description.into(), path: PathBuf::from("/x/SKILL.md") }
}

#[test]
fn index_text_is_one_sorted_line_per_skill() {
    let text = index_text(&[meta("b-skill", "Second"), meta("a-skill", "First")]);
    assert_eq!(text, "- a-skill: First\n- b-skill: Second\n");
    assert_eq!(index_text(&[]), "");
}

#[test]
fn index_text_is_byte_stable_whatever_the_input_order() {
    let a = [meta("x", "1"), meta("m", "2"), meta("a", "3")];
    let b = [meta("a", "3"), meta("x", "1"), meta("m", "2")];
    assert_eq!(index_text(&a), index_text(&b));
    assert_eq!(index_text(&a), index_text(&a));

    let t = TempDir::new().unwrap();
    for n in ["delta", "alpha", "charlie", "bravo"] {
        write_skill(t.path(), n, &simple(n, &format!("About {n}"), "b"));
    }
    let first = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    let second = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    assert_eq!(index_text(&first.index()), index_text(&second.index()));
    assert!(index_text(&first.index()).starts_with("- alpha: About alpha\n- bravo:"));
}

#[test]
fn index_text_cuts_long_descriptions_to_160_characters_on_one_line() {
    let long = "é".repeat(400);
    let text = index_text(&[meta("long", &long), meta("multi", "line one\nline  two")]);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    let description = lines[0].strip_prefix("- long: ").unwrap();
    assert_eq!(description.chars().count(), 160);
    assert!(description.ends_with('…'));
    assert_eq!(lines[1], "- multi: line one line two");

    let exact = "x".repeat(160);
    assert_eq!(index_text(&[meta("e", &exact)]), format!("- e: {exact}\n"));
}

// ---------- load_skill tool ----------

fn tool_with(skills: &[(&str, &str)]) -> (TempDir, Arc<dyn omakai_core::Tool>) {
    let t = TempDir::new().unwrap();
    for (name, body) in skills {
        write_skill(t.path(), name, &simple(name, "d", body));
    }
    let source = Skills::with_dirs(vec![t.path().to_path_buf()]).unwrap();
    (t, load_skill_tool(source))
}

#[test]
fn tool_spec_is_stable_and_takes_a_name() {
    let (_t, tool) = tool_with(&[("a", "b")]);
    let spec = tool.spec();
    assert_eq!(spec.name, "load_skill");
    assert_eq!(spec, tool.spec());
    assert_eq!(spec.parameters["type"], "object");
    assert_eq!(spec.parameters["properties"]["name"]["type"], "string");
    assert_eq!(spec.parameters["required"], json!(["name"]));
    assert!(!spec.description.is_empty() && spec.description.len() < 300);
    // The spec does not depend on which skills exist: it is part of the cached prompt.
    let (_t2, other) = tool_with(&[("x", "y"), ("z", "w")]);
    assert_eq!(serde_json::to_string(&spec).unwrap(), serde_json::to_string(&other.spec()).unwrap());
}

#[test]
fn tool_is_always_read_only() {
    let (_t, tool) = tool_with(&[("a", "b")]);
    for args in [json!({"name": "a"}), json!({"name": "missing"}), json!({}), json!(null), json!({"name": 3})] {
        let d = tool.risk(&args);
        assert_eq!(d.risk, Risk::ReadOnly, "{args}");
        assert!(d.summary.starts_with("load_skill"), "{}", d.summary);
    }
    assert_eq!(tool.risk(&json!({"name": "a"})).summary, "load_skill a");
}

#[tokio::test]
async fn tool_returns_the_body() {
    let (_t, tool) = tool_with(&[("omarchy-themes", "# Themes\n\nomarchy: theme list\n")]);
    let out = tool.call(json!({"name": "omarchy-themes"}), &ctx()).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "# Themes\n\nomarchy: theme list\n");
}

#[tokio::test]
async fn tool_forgives_sloppy_names() {
    let (_t, tool) = tool_with(&[("omarchy-themes", "BODY")]);
    for name in [" omarchy-themes ", "Omarchy-Themes", "omarchy_themes", "omarchy themes", "omarchy-themes/SKILL.md"] {
        let out = tool.call(json!({"name": name}), &ctx()).await;
        assert!(!out.is_error, "{name}: {}", out.content);
        assert_eq!(out.content, "BODY");
    }
}

#[tokio::test]
async fn tool_lists_the_closest_names_for_an_unknown_skill() {
    let (_t, tool) = tool_with(&[
        ("omarchy-themes", "b"),
        ("omarchy-packages", "b"),
        ("omarchy-displays", "b"),
        ("omarchy-windows", "b"),
        ("omakai-self", "b"),
    ]);
    let out = tool.call(json!({"name": "themes"}), &ctx()).await;
    assert!(out.is_error);
    assert!(out.content.contains("themes"), "{}", out.content);
    let closest = out.content.split("Closest").nth(1).expect("lists closest names");
    assert!(closest.trim_start_matches([':', ' ']).starts_with("omarchy-themes"), "{}", out.content);
    assert!(!out.content.contains("omakai-self"), "only close names: {}", out.content);

    let out = tool.call(json!({"name": "omarchy-pakages"}), &ctx()).await;
    assert!(out.is_error);
    assert!(out.content.contains("omarchy-packages"), "{}", out.content);

    // Nothing is close: list what exists instead.
    let out = tool.call(json!({"name": "zzzzqqqq"}), &ctx()).await;
    assert!(out.is_error);
    for n in ["omakai-self", "omarchy-displays", "omarchy-packages", "omarchy-themes", "omarchy-windows"] {
        assert!(out.content.contains(n), "{}", out.content);
    }
}

#[tokio::test]
async fn tool_explains_bad_arguments() {
    let (_t, tool) = tool_with(&[("a", "b")]);
    for args in [json!({}), json!({"name": ""}), json!({"name": 7}), json!("a"), json!(null)] {
        let out = tool.call(args.clone(), &ctx()).await;
        assert!(out.is_error, "{args}");
        assert!(out.content.contains("name"), "{}", out.content);
    }
    let (_t, empty) = tool_with(&[]);
    let out = empty.call(json!({"name": "a"}), &ctx()).await;
    assert!(out.is_error);
    assert!(out.content.to_lowercase().contains("no skills"), "{}", out.content);
}

#[tokio::test]
async fn tool_cuts_bodies_over_6000_bytes_with_a_note() {
    let line = "é line of skill text, forty bytes long\n"; // 40 bytes, multi-byte first char
    assert_eq!(line.len(), 40);
    let big = line.repeat(400); // 16,000 bytes
    let small = line.repeat(150); // exactly 6,000 bytes
    let (_t, tool) = tool_with(&[("big", &big), ("small", &small)]);

    let out = tool.call(json!({"name": "small"}), &ctx()).await;
    assert_eq!(out.content, small, "a body of exactly 6,000 bytes is not cut");

    let out = tool.call(json!({"name": "big"}), &ctx()).await;
    assert!(!out.is_error);
    let (kept, note) = out.content.split_at(6000);
    assert_eq!(kept, &big[..6000]);
    assert!(note.contains("cut"), "{note}");
    assert!(note.contains("10000"), "says how much is missing: {note}");
    assert!(note.contains("SKILL.md"), "says where the rest is: {note}");
    assert!(out.content.len() < 6400);

    // A cut never lands inside a character.
    let odd = format!("x{}", "é".repeat(4000));
    let (_t, tool) = tool_with(&[("odd", &odd)]);
    let out = tool.call(json!({"name": "odd"}), &ctx()).await;
    assert!(out.content.starts_with("xé"));
    assert!(out.content.contains("cut"));
}

// ---------- scaffold ----------

#[test]
fn scaffold_writes_a_template_that_parses_and_refuses_to_overwrite() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = TempDir::new().unwrap();
    // SAFETY: guarded by ENV.
    unsafe { std::env::set_var("OMAKAI_CONFIG_DIR", cfg.path()) };

    let path = scaffold("my-notes").unwrap();
    assert_eq!(path, cfg.path().join("skills/my-notes/SKILL.md"));
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\nname: my-notes\n"));
    assert!(text.contains("<!--"), "the template explains itself in comments");

    // What it wrote is a valid skill.
    let skills = Skills::with_dirs(vec![cfg.path().join("skills")]).unwrap();
    assert!(skills.warnings().is_empty(), "{:#?}", skills.warnings());
    assert_eq!(names(&skills), ["my-notes"]);

    fs::write(&path, "my edits").unwrap();
    let err = scaffold("my-notes").unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert!(err.contains("my-notes"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "my edits");
}

#[test]
fn scaffold_rejects_names_that_are_not_skill_names() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = TempDir::new().unwrap();
    // SAFETY: guarded by ENV.
    unsafe { std::env::set_var("OMAKAI_CONFIG_DIR", cfg.path()) };
    let too_long = "a".repeat(65);
    for bad in ["", "Has Space", "UPPER", "../escape", "a/b", "-lead", "trail-", "dou--ble", ".hidden", &too_long] {
        let err = scaffold(bad).unwrap_err().to_string();
        assert!(err.contains("lowercase"), "{bad:?}: {err}");
    }
    assert!(!cfg.path().join("skills").exists(), "nothing is created for a bad name");
    assert!(!cfg.path().join("escape").exists());
}

#[cfg(unix)]
#[test]
fn without_omarchy_skips_skills_linked_from_omarchy() {
    let root = tempfile::tempdir().unwrap();
    let shipped = root.path().join("omarchy/default/agents/skills/omarchy");
    std::fs::create_dir_all(&shipped).unwrap();
    std::fs::write(shipped.join("SKILL.md"), "---\nname: omarchy\ndescription: Big one.\n---\nbody\n").unwrap();
    let agents = root.path().join("agents");
    std::fs::create_dir_all(agents.join("mine")).unwrap();
    std::fs::write(agents.join("mine/SKILL.md"), "---\nname: mine\ndescription: Mine.\n---\nbody\n").unwrap();
    std::os::unix::fs::symlink(&shipped, agents.join("omarchy")).unwrap();

    let all = omakai_skills::Skills::with_dirs(vec![agents.clone()]).unwrap();
    assert_eq!(all.index().iter().map(|s| s.name.clone()).collect::<Vec<_>>(), ["mine", "omarchy"]);
    let filtered = omakai_skills::Skills::without_omarchy(vec![agents]).unwrap();
    assert_eq!(filtered.index().iter().map(|s| s.name.clone()).collect::<Vec<_>>(), ["mine"]);
    filtered.reload().unwrap();
    assert_eq!(filtered.index().len(), 1);
}
