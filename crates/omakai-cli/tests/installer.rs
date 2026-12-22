//! `install/install.sh` and the model: what `--check` reports, and its options.
//!
//! Only `--check` is run here. It changes nothing, so it is safe on any machine, and a
//! stub `omakai` stands in for the real one. The questions the installer asks at the end
//! of a real install need a terminal and a whole install, and are not covered.

use std::path::Path;
use std::process::{Command, Output};

const INSTALLER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install/install.sh");

/// Run the installer in a home of its own, with `omakai` and `omakaid` stubs first on `PATH`.
/// `model_setup_check` is what the stub does for `omakai model setup --check`.
fn install(args: &[&str], model_setup_check: &str) -> (Output, String) {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    let stub = format!("#!/bin/sh\necho \"omakai $*\" >> \"$STUB_LOG\"\nif [ \"$*\" = \"model setup --check\" ]; then\n{model_setup_check}\nfi\nexit 0\n");
    omakai_testkit::write_executable(&bin.join("omakai"), &stub);
    omakai_testkit::write_executable(&bin.join("omakaid"), "#!/bin/sh\nexit 0\n");
    let out = Command::new("bash")
        .arg(INSTALLER)
        .args(args)
        .env("HOME", dir.path().join("home"))
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("STUB_LOG", dir.path().join("log"))
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("OMARCHY_PATH")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap_or_default();
    assert!(left_alone(&dir.path().join("home")), "--check wrote into the home directory");
    (out, log)
}

fn left_alone(home: &Path) -> bool {
    std::fs::read_dir(home).unwrap().next().is_none()
}

const MISSING: &str = "echo 'ok  hardware  NVIDIA GPU with 8192 MiB; qwen fits'\necho '--  keystone  not installed. Install it with: omakai model setup'\necho ''\necho 'Set up what is missing with: omakai model setup'\nexit 1";

#[test]
fn check_reports_what_omakai_model_setup_check_reports() {
    let (out, log) = install(&["--check"], MISSING);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    let model = stdout.split("\nModel\n").nth(1).unwrap_or_else(|| panic!("no Model section:\n{stdout}"));
    assert!(model.starts_with("  missing  no model can be used yet. Set one up with: omakai model setup\n"), "{model}");
    assert!(model.contains("\n           ok  hardware  NVIDIA GPU with 8192 MiB; qwen fits\n           --  keystone  not installed. Install it with: omakai model setup\n\n"), "{model}");
    // It asked, and set nothing up.
    assert_eq!(log, "omakai model setup --check\n");

    // A model that answers is one line.
    let (out, _) = install(&["--check"], "echo 'ok  model     fast (32k context, local)'\nexit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\nModel\n  ok       a model can be used\n"), "{stdout}");

    // An omakai from before the command is told apart from a missing model.
    let (out, _) = install(&["--check"], "echo 'error: unrecognized subcommand' >&2\nexit 2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\nModel\n  missing  this omakai has no 'model setup'"), "{stdout}");
}

#[test]
fn no_model_leaves_the_model_out_and_contradicts_with_keystone() {
    let (out, log) = install(&["--check", "--no-model"], MISSING);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("\nModel\n") && log.is_empty(), "{stdout}\n{log}");

    let (out, log) = install(&["--no-model", "--with-keystone"], MISSING);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--no-model and --with-keystone contradict each other"));
    assert!(log.is_empty());

    let (out, _) = install(&["--check", "--with-keystone"], MISSING);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("unknown option"));
    let (out, _) = install(&["--help"], MISSING);
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--with-keystone") && help.contains("omakai model setup") && help.contains("--no-model"), "{help}");
}

#[test]
fn check_reports_desktop_entry_and_icon_state_on_omarchy() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    omakai_testkit::write_executable(&bin.join("omakai"), "#!/bin/sh\nexit 0\n");
    omakai_testkit::write_executable(&bin.join("omakaid"), "#!/bin/sh\nexit 0\n");
    omakai_testkit::write_executable(&bin.join("omarchy"), "#!/bin/sh\nexit 0\n");

    let run = |home: &Path| {
        Command::new("bash")
            .arg(INSTALLER)
            .args(["--check", "--no-model", "--from-dir"])
            .arg(&repo_root)
            .env("HOME", home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("OMARCHY_PATH")
            .current_dir(dir.path())
            .output()
            .unwrap()
    };

    // Missing both desktop entry and icon.
    let out = run(&home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("App launcher entry"), "{stdout}");
    assert!(stdout.contains("the app launcher entry is missing or outdated"), "{stdout}");
    assert!(stdout.contains("the app icon is missing or outdated"), "{stdout}");

    // Outdated icon is flagged as missing/outdated rather than ok.
    let icon_path = home.join(".local/share/icons/hicolor/scalable/apps/omakai.svg");
    std::fs::create_dir_all(icon_path.parent().unwrap()).unwrap();
    std::fs::write(&icon_path, "<svg>old</svg>").unwrap();
    let out = run(&home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("the app icon is missing or outdated"), "{stdout}");

    // Matching icon passes.
    std::fs::copy(repo_root.join("shell-plugin/logo.svg"), &icon_path).unwrap();
    let out = run(&home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ok       the app icon is in"), "{stdout}");
}
