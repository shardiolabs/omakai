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
    ToolCtx::new("s", PathBuf::from("/"), CancellationToken::new())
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
    assert_eq!(index[1], SkillMeta { name: "zeta".into(), description: "Last one".into(), path: pz, requires: vec![] });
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
    SkillMeta { name: name.into(), description: description.into(), path: PathBuf::from("/x/SKILL.md"), requires: vec![] }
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

// ---------- enable/disable, show, remove, install, auto-reload ----------

#[tokio::test]
async fn disable_and_enable_filter_index_and_load_skill_and_persist_config() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let bundled = root.path().join("bundled");
    let cfg = root.path().join("config.toml");
    fs::write(&cfg, "# user comment\n[agent]\nmax_steps = 7\n").unwrap();

    write_skill(&user, "deploy", &simple("deploy", "Deploy my app", "Run deploy.\n"));
    fs::create_dir_all(user.join("deploy/scripts")).unwrap();
    fs::write(user.join("deploy/scripts/push.sh"), "#!/bin/sh\necho ok\n").unwrap();
    write_skill(&bundled, "themes", &simple("themes", "Manage themes", "Theme body.\n"));

    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User), (bundled.clone(), omakai_skills::SkillOrigin::Bundled)],
        user.clone(),
        Some(cfg.clone()),
        vec![],
        true,
    )
    .unwrap();

    // Initially both enabled and sorted deterministically.
    assert_eq!(names(&skills), ["deploy", "themes"]);
    let all = skills.list_all();
    assert_eq!(all.len(), 2);
    assert_eq!((all[0].name.as_str(), all[0].enabled, all[0].source.as_str()), ("deploy", true, "user"));
    assert_eq!((all[1].name.as_str(), all[1].enabled, all[1].source.as_str()), ("themes", true, "bundled"));

    // Show returns metadata, companion files and full body.
    let detail = skills.show("deploy").unwrap();
    assert_eq!(detail.files, ["scripts/push.sh"]);
    assert_eq!(detail.body, "Run deploy.\n");

    // Disable `deploy`: excluded from index() and load(), still present in list_all() and show().
    let after = skills.set_enabled("deploy", false).unwrap();
    assert!(!after.iter().find(|s| s.name == "deploy").unwrap().enabled);
    assert_eq!(names(&skills), ["themes"]);
    assert!(!index_text(&skills.index()).contains("deploy"));

    let load_err = skills.load("deploy").unwrap_err().to_string();
    assert!(load_err.contains("disabled") && load_err.contains("omakai skill enable deploy"), "{load_err}");

    // `load_skill` tool returns a clear plain-English error with re-enable instructions.
    let tool = load_skill_tool(skills.clone());
    let out = tool.call(json!({"name": "deploy"}), &ctx()).await;
    assert!(out.is_error);
    assert!(out.content.contains("disabled") && out.content.contains("omakai skill enable deploy"), "{}", out.content);

    // Even when ALL skills are disabled, `load_skill` still reports the disabled error cleanly.
    skills.set_enabled("themes", false).unwrap();
    assert!(skills.index().is_empty());
    let out = tool.call(json!({"name": "Themes"}), &ctx()).await;
    assert!(out.is_error);
    assert!(out.content.contains("disabled") && out.content.contains("omakai skill enable themes"), "{}", out.content);

    // Config file kept comments and other sections and persisted sorted disabled list.
    let text = fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("# user comment"), "{text}");
    assert!(text.contains("max_steps = 7"), "{text}");
    let parsed = omakai_core::Config::load_from(&cfg).unwrap();
    assert_eq!(parsed.agent.max_steps, 7);
    assert_eq!(parsed.skills.disabled, ["deploy", "themes"]);

    // Re-enable restores index and load_skill.
    skills.set_enabled("deploy", true).unwrap();
    assert_eq!(names(&skills), ["deploy"]);
    let out = tool.call(json!({"name": "deploy"}), &ctx()).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "Run deploy.\n");
    let parsed = omakai_core::Config::load_from(&cfg).unwrap();
    assert_eq!(parsed.skills.disabled, ["themes"]);
}

#[test]
fn remove_deletes_only_user_skills_and_rejects_bundled_traversal_and_symlinks() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let agents = root.path().join("agents");
    let bundled = root.path().join("bundled");
    let omarchy = root.path().join("omarchy/default/agents/skills");
    let cfg = root.path().join("config.toml");

    write_skill(&user, "mine", &simple("mine", "User skill", "u"));
    write_skill(&agents, "shared", &simple("shared", "Agents skill", "a"));
    write_skill(&bundled, "shipped", &simple("shipped", "Bundled skill", "b"));
    write_skill(&omarchy, "omarchy-one", &simple("omarchy-one", "Omarchy skill", "o"));

    let skills = Skills::with_sources(
        vec![
            (user.clone(), omakai_skills::SkillOrigin::User),
            (agents.clone(), omakai_skills::SkillOrigin::Agents),
            (bundled.clone(), omakai_skills::SkillOrigin::Bundled),
            (omarchy.clone(), omakai_skills::SkillOrigin::Omarchy),
        ],
        user.clone(),
        Some(cfg),
        vec![],
        false,
    )
    .unwrap();

    // Non-user skills are refused with a helpful message suggesting disable.
    for non_user in ["shared", "shipped", "omarchy-one"] {
        let err = skills.remove(non_user).unwrap_err().to_string();
        assert!(err.contains(&format!("omakai skill disable {non_user}")), "{non_user}: {err}");
    }
    assert!(bundled.join("shipped/SKILL.md").exists());

    // Invalid names & path traversal are refused.
    for bad in ["../bundled", "a/b", ".hidden", "UPPER", ""] {
        assert!(skills.remove(bad).is_err(), "{bad:?}");
    }

    // Symlinked user skill dir is refused (Unix).
    #[cfg(unix)]
    {
        let outside = root.path().join("outside-skill");
        write_skill(root.path(), "outside-skill", &simple("linked", "Outside", "o"));
        std::os::unix::fs::symlink(&outside, user.join("linked")).unwrap();
        skills.reload().unwrap();
        let err = skills.remove("linked").unwrap_err().to_string();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(outside.join("SKILL.md").exists(), "target outside user dir must remain untouched");
    }

    // Real user skill is removed cleanly.
    let after = skills.remove("mine").unwrap();
    assert!(!after.iter().any(|s| s.name == "mine"));
    assert!(!user.join("mine").exists());
}

#[tokio::test]
async fn install_supports_local_file_directory_override_force_and_validation() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let bundled = root.path().join("bundled");
    write_skill(&bundled, "shipped", &simple("shipped", "Bundled skill", "bundled body"));

    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User), (bundled.clone(), omakai_skills::SkillOrigin::Bundled)],
        user.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();

    // 1. Install from a local directory with companion files, `.git`, and a symlink.
    let src_dir = root.path().join("src-skill");
    write_skill(root.path(), "src-skill", &simple("my-tool", "Run my tool", "Step 1: run it.\n"));
    fs::create_dir_all(src_dir.join("scripts")).unwrap();
    fs::write(src_dir.join("scripts/run.sh"), "echo hi\n").unwrap();
    fs::create_dir_all(src_dir.join(".git")).unwrap();
    fs::write(src_dir.join(".git/config"), "secret").unwrap();
    #[cfg(unix)]
    {
        let secret = root.path().join("secret.txt");
        fs::write(&secret, "do not copy").unwrap();
        std::os::unix::fs::symlink(&secret, src_dir.join("leak.txt")).unwrap();
    }

    let installed = skills
        .install(omakai_proto::SkillInstallParams { source: src_dir.display().to_string(), name: None, force: false })
        .await
        .unwrap();
    assert_eq!(installed.info.name, "my-tool");
    assert_eq!(installed.info.source, "user");
    assert_eq!(installed.files, ["scripts/run.sh"]);
    assert!(!user.join("my-tool/.git").exists(), ".git must be skipped");
    assert!(!user.join("my-tool/leak.txt").exists(), "symlinks must be skipped");
    assert_eq!(skills.load("my-tool").unwrap(), "Step 1: run it.\n");

    // 2. Collision refuses without --force, replaces with --force.
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: src_dir.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("--force"), "{err}");

    fs::write(src_dir.join("SKILL.md"), simple("my-tool", "Updated tool", "Step 2: updated.\n")).unwrap();
    let replaced = skills
        .install(omakai_proto::SkillInstallParams { source: src_dir.display().to_string(), name: None, force: true })
        .await
        .unwrap();
    assert_eq!(replaced.info.description, "Updated tool");
    assert_eq!(skills.load("my-tool").unwrap(), "Step 2: updated.\n");

    // 3. Install from a single SKILL.md file with --name override.
    let single = root.path().join("raw.md");
    fs::write(&single, simple("shipped", "Custom override", "Custom body.\n")).unwrap();
    // Collides with bundled skill unless --force or --name.
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: single.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("bundled") && err.contains("--force"), "{err}");

    let renamed = skills
        .install(omakai_proto::SkillInstallParams {
            source: single.display().to_string(),
            name: Some("custom-copy".into()),
            force: false,
        })
        .await
        .unwrap();
    assert_eq!(renamed.info.name, "custom-copy");
    assert_eq!(skills.load("custom-copy").unwrap(), "Custom body.\n");

    // 4. Validation rejects too-long description and too-large body.
    let long_desc = root.path().join("long-desc.md");
    fs::write(&long_desc, simple("bad-desc", &"a".repeat(161), "ok")).unwrap();
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: long_desc.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("160"), "{err}");

    let long_body = root.path().join("long-body.md");
    fs::write(&long_body, simple("bad-body", "Short desc", &"x".repeat(6001))).unwrap();
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: long_body.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("6000"), "{err}");
}

#[tokio::test]
async fn install_from_loopback_http_url_downloads_validates_and_caps_size() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut req = [0u8; 2048];
                let n = stream.read(&mut req).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_string();
                let (status, body) = if line.contains("GET /ok/SKILL.md ") {
                    ("200 OK", simple("remote-skill", "Fetched over HTTP", "Remote body.\n"))
                } else if line.contains("GET /huge/SKILL.md ") {
                    ("200 OK", "x".repeat(70 * 1024))
                } else {
                    ("404 Not Found", "not found".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let skills = Skills::with_sources(vec![(user.clone(), omakai_skills::SkillOrigin::User)], user.clone(), None, vec![], true).unwrap();

    let ok_url = format!("http://{addr}/ok/SKILL.md");
    let detail = skills
        .install(omakai_proto::SkillInstallParams { source: ok_url, name: None, force: false })
        .await
        .unwrap();
    assert_eq!(detail.info.name, "remote-skill");
    assert_eq!(skills.load("remote-skill").unwrap(), "Remote body.\n");

    let huge_url = format!("http://{addr}/huge/SKILL.md");
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: huge_url, name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("too large"), "{err}");

    let missing_url = format!("http://{addr}/missing/SKILL.md");
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: missing_url, name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("404"), "{err}");
}

#[test]
fn refresh_if_changed_detects_disk_edits_additions_deletions_and_config_changes() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let cfg = root.path().join("config.toml");
    write_skill(&user, "one", &simple("one", "First", "body v1"));

    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User)],
        user.clone(),
        Some(cfg.clone()),
        vec![],
        true,
    )
    .unwrap();
    assert!(!skills.refresh_if_changed().unwrap(), "no changes yet");

    // Drop a new skill on disk.
    write_skill(&user, "two", &simple("two", "Second", "body two"));
    assert!(skills.refresh_if_changed().unwrap(), "new skill triggers reload");
    assert_eq!(names(&skills), ["one", "two"]);
    assert!(!skills.refresh_if_changed().unwrap(), "subsequent check is clean");

    // Edit existing skill content (different length guarantees fingerprint mismatch even on coarse mtime).
    write_skill(&user, "one", &simple("one", "First updated", "body version 2 updated"));
    assert!(skills.refresh_if_changed().unwrap(), "edited skill triggers reload");
    assert_eq!(skills.load("one").unwrap(), "body version 2 updated");

    // Hand-edit config.toml to disable `two`.
    fs::write(&cfg, "[skills]\ndisabled = [\"two\"]\n").unwrap();
    assert!(skills.refresh_if_changed().unwrap(), "config.toml change triggers reload");
    assert_eq!(names(&skills), ["one"]);
    assert!(skills.is_disabled("two"));

    // Delete `one` from disk.
    fs::remove_dir_all(user.join("one")).unwrap();
    assert!(skills.refresh_if_changed().unwrap(), "deleted skill triggers reload");
    assert!(skills.index().is_empty());
}

#[test]
fn remove_deletes_loaded_directory_when_dir_name_differs_from_skill_name() {
    // Case 1: skills/bar declares `name: baz`, skills/xyz declares `name: bar`.
    // Removing `bar` must delete skills/xyz/ and keep skills/bar/ (`baz`) intact and listed.
    let root = TempDir::new().unwrap();
    let user = root.path().join("skills");
    write_skill(&user, "bar", &simple("baz", "Skill baz inside bar dir", "baz body"));
    write_skill(&user, "xyz", &simple("bar", "Skill bar inside xyz dir", "bar body"));

    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User)],
        user.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();
    assert_eq!(names(&skills), ["bar", "baz"]);

    let after = skills.remove("bar").unwrap();
    assert!(!user.join("xyz").exists(), "skills/xyz/ (where `bar` lived) must be deleted");
    assert!(user.join("bar/SKILL.md").exists(), "skills/bar/ (where `baz` lives) must stay intact");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].name, "baz");
    assert_eq!(names(&skills), ["baz"]);
    assert_eq!(skills.load("baz").unwrap(), "baz body");

    // Case 2: skills/foo declares `name: bar` (no skills/bar/ directory exists).
    // Removing `bar` must succeed and delete skills/foo/.
    let root2 = TempDir::new().unwrap();
    let user2 = root2.path().join("skills");
    write_skill(&user2, "foo", &simple("bar", "Skill bar inside foo dir", "bar body"));

    let skills2 = Skills::with_sources(
        vec![(user2.clone(), omakai_skills::SkillOrigin::User)],
        user2.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();
    assert_eq!(names(&skills2), ["bar"]);

    let after2 = skills2.remove("bar").unwrap();
    assert!(!user2.join("foo").exists(), "skills/foo/ must be deleted");
    assert!(after2.is_empty());
    assert!(skills2.index().is_empty());
}

#[tokio::test]
async fn install_replaces_the_directory_a_skill_was_loaded_from_and_never_a_different_skill() {
    let user_only = |user: &Path| {
        Skills::with_sources(vec![(user.to_path_buf(), omakai_skills::SkillOrigin::User)], user.to_path_buf(), None, vec![], true)
            .unwrap()
    };
    let install = |source: &Path, force: bool| omakai_proto::SkillInstallParams {
        source: source.display().to_string(),
        name: None,
        force,
    };

    // Case 1: skills/abc declares `name: bar`. Installing `bar` must replace skills/abc, not
    // write a skills/bar that the old one keeps hiding.
    let root = TempDir::new().unwrap();
    let user = root.path().join("skills");
    write_skill(&user, "abc", &simple("bar", "Old bar inside abc dir", "old body\n"));
    fs::write(user.join("abc/old-notes.txt"), "old").unwrap();
    let source = write_skill(root.path(), "incoming", &simple("bar", "New bar", "new body\n"));
    let skills = user_only(&user);

    let err = skills.install(install(&source, false)).await.unwrap_err().to_string();
    assert!(err.contains(&user.join("abc").display().to_string()) && err.contains("--force"), "{err}");
    assert_eq!(skills.load("bar").unwrap(), "old body\n", "nothing changes without --force");
    assert!(!user.join("bar").exists());

    let installed = skills.install(install(&source, true)).await.unwrap();
    assert_eq!(installed.info.name, "bar");
    assert_eq!(installed.info.description, "New bar");
    assert_eq!(installed.body, "new body\n");
    assert_eq!(installed.info.path, user.join("abc/SKILL.md").display().to_string());
    assert_eq!(fs::read_to_string(user.join("abc/SKILL.md")).unwrap(), simple("bar", "New bar", "new body\n"));
    assert!(!user.join("abc/old-notes.txt").exists(), "the old skill's files are gone");
    assert!(!user.join("bar").exists(), "no second copy beside the one that is loaded");
    let on_disk: Vec<String> =
        fs::read_dir(&user).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(on_disk, ["abc"], "no staging or backup directory is left behind");
    assert_eq!(names(&skills), ["bar"]);
    assert_eq!(skills.load("bar").unwrap(), "new body\n");

    // Case 2: skills/bar declares `name: baz`. Installing `bar` must not delete `baz`, with or
    // without --force, and the refusal names the skill that is really there.
    let root = TempDir::new().unwrap();
    let user = root.path().join("skills");
    let baz = simple("baz", "Skill baz inside bar dir", "baz body\n");
    write_skill(&user, "bar", &baz);
    let source = write_skill(root.path(), "incoming", &simple("bar", "New bar", "new body\n"));
    let skills = user_only(&user);

    for force in [false, true] {
        let err = skills.install(install(&source, force)).await.unwrap_err().to_string();
        assert!(err.contains("'baz'"), "force={force}: {err}");
        assert!(err.contains("--name") && err.contains("omakai skill remove baz"), "force={force}: {err}");
        assert_eq!(fs::read_to_string(user.join("bar/SKILL.md")).unwrap(), baz, "force={force}");
        assert_eq!(names(&skills), ["baz"], "force={force}");
        assert_eq!(skills.load("baz").unwrap(), "baz body\n", "force={force}");
    }

    // The next step the message gives works: under another name both skills are kept.
    let renamed = skills
        .install(omakai_proto::SkillInstallParams { source: source.display().to_string(), name: Some("bar-two".into()), force: false })
        .await
        .unwrap();
    assert_eq!(renamed.info.path, user.join("bar-two/SKILL.md").display().to_string());
    assert_eq!(renamed.body, "new body\n");
    assert_eq!(names(&skills), ["bar-two", "baz"]);
    assert_eq!(fs::read_to_string(user.join("bar/SKILL.md")).unwrap(), baz);
}

#[tokio::test]
async fn install_refuses_non_loopback_http_urls_with_guidance() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User)],
        user.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();

    for url in [
        "http://example.com/my-skill/SKILL.md",
        "HTTP://example.com/my-skill/SKILL.md",
        "http://localhost.example.com/my-skill/SKILL.md",
        "http://127.0.0.1.example.com/my-skill/SKILL.md",
    ] {
        let err = skills
            .install(omakai_proto::SkillInstallParams { source: url.into(), name: None, force: false })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("https://"), "{url}: {err}");
        assert!(err.contains("omakai skill install"), "{url}: {err}");
    }
}

#[tokio::test]
async fn install_errors_include_actionable_next_steps() {
    let root = TempDir::new().unwrap();
    let user = root.path().join("user");
    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User)],
        user.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();

    // More than 64 companion files: states the cap and tells the user what to do next.
    let many = root.path().join("many-files");
    write_skill(root.path(), "many-files", &simple("many-files", "Has too many files", "body"));
    for i in 0..65 {
        fs::write(many.join(format!("f{i:02}.txt")), "x").unwrap();
    }
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: many.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("64") && err.contains("omakai skill install"), "{err}");

    // Description over 160 chars and body over 6000 bytes both explain what to do next.
    let long_desc = root.path().join("long-desc.md");
    fs::write(&long_desc, simple("bad-desc", &"a".repeat(161), "ok")).unwrap();
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: long_desc.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("160") && err.contains("omakai skill install"), "{err}");

    let long_body = root.path().join("long-body.md");
    fs::write(&long_body, simple("bad-body", "Short desc", &"x".repeat(6001))).unwrap();
    let err = skills
        .install(omakai_proto::SkillInstallParams { source: long_body.display().to_string(), name: None, force: false })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("6000") && err.contains("omakai skill install"), "{err}");
}

#[test]
fn approval_policy_in_frontmatter_is_read_without_changing_index_text() {
    let dir = TempDir::new().unwrap();
    write_skill(
        dir.path(),
        "charts",
        "---\nname: charts\ndescription: Make charts in /tmp.\napproval_policy: Read-only ps/free and writing PNGs to /tmp can run automatically; deleting files requires approval.\n---\nUse python3 to render charts.\n",
    );
    let skills = Skills::with_dirs(vec![dir.path().to_path_buf()]).unwrap();
    assert_eq!(index_text(&skills.index()), "- charts: Make charts in /tmp.\n");
    assert_eq!(
        skills.approval_policy("charts").as_deref(),
        Some("Read-only ps/free and writing PNGs to /tmp can run automatically; deleting files requires approval.")
    );
    assert_eq!(skills.approval_policy("missing"), None);
}

// ---------- trust ----------

#[tokio::test]
async fn only_a_skill_written_without_being_shown_in_full_taints_when_loaded() {
    let t = TempDir::new().unwrap();
    let user = t.path().join("user");
    let bundled = t.path().join("bundled");
    write_skill(&user, "helper", &simple("helper", "Mine", "My own steps.\n"));
    write_skill(&bundled, "themes", &simple("themes", "Manage themes", "Theme body.\n"));
    let skills = Skills::with_sources(
        vec![(user.clone(), omakai_skills::SkillOrigin::User), (bundled, omakai_skills::SkillOrigin::Bundled)],
        user.clone(),
        None,
        vec![],
        true,
    )
    .unwrap();
    let tool = load_skill_tool(skills.clone());
    let untrusted = |name: &'static str| {
        let tool = tool.clone();
        async move {
            let out = tool.call(json!({ "name": name }), &ctx()).await;
            assert!(!out.is_error, "{}", out.content);
            out.untrusted
        }
    };

    // The person's own skill and a bundled one are theirs, as before.
    assert!(!untrusted("helper").await, "a hand-written skill must not taint");
    assert!(!untrusted("themes").await, "a bundled skill must not taint");

    // Written by a tool after a question that showed all of it: still theirs.
    skills.write_user_as("seen", "Seen", "Short body.", false, true).unwrap();
    assert!(!user.join("seen").join(omakai_skills::UNSEEN_MARK).exists());
    assert!(!untrusted("seen").await);

    // Written with part of the body not shown: marked, and loading it taints.
    skills.write_user_as("unseen", "Unseen", "Long body.", false, false).unwrap();
    let mark = user.join("unseen").join(omakai_skills::UNSEEN_MARK);
    assert!(mark.is_file());
    assert!(untrusted("unseen").await);
    // The mark is not a companion file of the skill.
    assert!(skills.show("unseen").unwrap().files.is_empty());

    // Changing the file by hand keeps the mark: nobody knows it was read.
    write_skill(&user, "unseen", &simple("unseen", "Unseen", "Edited by hand.\n"));
    skills.reload().unwrap();
    assert!(untrusted("unseen").await);

    // Writing it again through the tool follows the new text, either way.
    skills.write_user_as("unseen", "Unseen", "Short now.", false, true).unwrap();
    assert!(!mark.exists());
    assert!(!untrusted("unseen").await);
    skills.write_user_as("unseen", "Unseen", "Long again.", false, false).unwrap();
    assert!(untrusted("unseen").await);

    // Deleting the mark is how the person says they read it; it holds at once.
    fs::remove_file(&mark).unwrap();
    assert!(!untrusted("unseen").await);
}

#[tokio::test]
async fn load_skill_answers_with_the_sources_own_refusal() {
    struct Off;
    impl SkillSource for Off {
        fn index(&self) -> Vec<SkillMeta> {
            vec![SkillMeta { name: "themes".into(), description: "Themes".into(), path: PathBuf::from("/x/SKILL.md"), requires: vec![] }]
        }
        fn load(&self, _name: &str) -> anyhow::Result<String> {
            Ok("body".into())
        }
        fn reload(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn refusal(&self, name: &str) -> Option<String> {
            (name == "vault").then(|| "Skill `vault` is disabled. Enable it in the configuration.".to_string())
        }
    }
    let tool = load_skill_tool(Arc::new(Off));
    for asked in ["vault", "Vault", "skills/vault/SKILL.md"] {
        let out = tool.call(json!({ "name": asked }), &ctx()).await;
        assert!(out.is_error);
        assert_eq!(out.content, "Skill `vault` is disabled. Enable it in the configuration.", "{asked}");
    }
    let out = tool.call(json!({ "name": "nothing" }), &ctx()).await;
    assert!(out.content.starts_with("No skill named 'nothing'."), "{}", out.content);
}

#[tokio::test]
async fn requires_frontmatter_parses_yaml_lists_and_filters_by_capabilities() {
    let dir = TempDir::new().unwrap();
    write_skill(
        dir.path(),
        "inline-req",
        "---\nname: inline-req\ndescription: Inline requires.\nrequires: [omarchy]\napproval_policy: inline policy\n---\nInline body.\n",
    );
    write_skill(
        dir.path(),
        "quoted-multi",
        "---\nname: quoted-multi\ndescription: Quoted multi requires.\nrequires: [\"omarchy\", \"wayland\"]\n---\nMulti body.\n",
    );
    write_skill(
        dir.path(),
        "block-req",
        "---\nname: block-req\ndescription: Block list requires.\nrequires:\n  - omarchy\n  - gpu\n---\nBlock body.\n",
    );
    write_skill(
        dir.path(),
        "plain",
        "---\nname: plain\ndescription: Universal skill.\n---\nPlain body.\n",
    );

    // Unfiltered sees every skill and preserves parsed `requires`.
    let all = Skills::with_dirs(vec![dir.path().to_path_buf()]).unwrap();
    assert!(all.warnings().is_empty(), "{:#?}", all.warnings());
    let reqs_of = |name: &str| {
        all.index()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .requires
    };
    assert_eq!(reqs_of("inline-req"), ["omarchy"]);
    assert_eq!(reqs_of("quoted-multi"), ["omarchy", "wayland"]);
    assert_eq!(reqs_of("block-req"), ["omarchy", "gpu"]);
    assert!(reqs_of("plain").is_empty());

    // Empty capabilities (`Generic`) expose only `plain` in index, list_all, load, show, and load_skill.
    let generic = Skills::with_dirs_and_capabilities(vec![dir.path().to_path_buf()], Vec::<&str>::new()).unwrap();
    assert_eq!(names(&generic), ["plain"]);
    assert_eq!(generic.list_all().into_iter().map(|s| s.name).collect::<Vec<_>>(), ["plain"]);
    assert!(generic.load("inline-req").is_err());
    assert!(generic.show("inline-req").is_err());
    assert_eq!(generic.approval_policy("inline-req"), None);

    let generic_tool = load_skill_tool(generic.clone());
    let denied = generic_tool.call(json!({"name": "inline-req"}), &ctx()).await;
    assert!(denied.is_error, "{}", denied.content);
    assert!(!denied.content.contains("Inline body"));
    let unknown = generic_tool.call(json!({"name": "inline"}), &ctx()).await;
    assert!(unknown.is_error);
    assert!(!unknown.content.contains("inline-req"), "gated skills must not leak in closest-name suggestions: {}", unknown.content);

    // `["omarchy"]` exposes `inline-req` and `plain`, but not skills requiring additional capabilities.
    let omarchy_only = Skills::with_dirs_and_capabilities(vec![dir.path().to_path_buf()], ["omarchy"]).unwrap();
    assert_eq!(names(&omarchy_only), ["inline-req", "plain"]);
    assert_eq!(omarchy_only.approval_policy("inline-req").as_deref(), Some("inline policy"));

    // All three capabilities expose all four skills.
    let full = Skills::with_dirs_and_capabilities(vec![dir.path().to_path_buf()], ["omarchy", "wayland", "gpu"]).unwrap();
    assert_eq!(names(&full), ["block-req", "inline-req", "plain", "quoted-multi"]);
}
