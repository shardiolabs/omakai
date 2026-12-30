//! `install/install.sh` and the model: what `--check` reports, and its options.
//!
//! Only `--check` is run here. It changes nothing, so it is safe on any machine, and a
//! stub `omakai` stands in for the real one. The questions the installer asks at the end
//! of a real install need a terminal and a whole install, and are not covered.

use std::path::Path;
use std::process::{Command, Output};

const INSTALLER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install/install.sh");
const UNINSTALLER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install/uninstall.sh");
const GET_SH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install/get.sh");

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

#[test]
fn non_omarchy_headless_install_and_check_succeed_and_print_linger_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let stub_bin = dir.path().join("stub-bin");
    let stage = dir.path().join("stage");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&stub_bin).unwrap();
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // Stage prebuilt binaries (`--from-dir` picks up skills/recipes/install from the repo checkout).
    omakai_testkit::write_executable(
        &stage.join("omakai"),
        "#!/bin/sh\nif [ \"$1\" = \"status\" ] || [ \"$1\" = \"doctor\" ]; then exit 0; fi\nexit 0\n",
    );
    omakai_testkit::write_executable(&stage.join("omakaid"), "#!/bin/sh\nexit 0\n");

    // Stub `systemctl --user` so unit installation and status checks run deterministically without a live bus.
    omakai_testkit::write_executable(
        &stub_bin.join("systemctl"),
        "#!/bin/sh\necho \"systemctl $*\" >> \"$SYSTEMCTL_LOG\"\nexit 0\n",
    );
    let systemctl_log = dir.path().join("systemctl.log");
    let no_omarchy = dir.path().join("no-omarchy");

    // 1. Headless `--from-dir` install on a non-Omarchy machine (no pacman, no omarchy, no Hyprland).
    let install_out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--from-dir"])
        .arg(&stage)
        .arg("--no-model")
        .env("HOME", &home)
        .env("USER", "linuxuser")
        .env("PATH", format!("{}:/usr/bin:/bin", stub_bin.display()))
        .env("OMARCHY_PATH", &no_omarchy)
        .env("SYSTEMCTL_LOG", &systemctl_log)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let install_stdout = String::from_utf8_lossy(&install_out.stdout);
    let install_stderr = String::from_utf8_lossy(&install_out.stderr);
    assert_eq!(install_out.status.code(), Some(0), "stdout:\n{install_stdout}\nstderr:\n{install_stderr}");
    assert!(home.join(".local/bin/omakai").is_file());
    assert!(home.join(".local/bin/omakaid").is_file());
    assert!(home.join(".local/share/omakai/share/skills/quick-reference/SKILL.md").is_file());
    let unit_path = home.join(".config/systemd/user/omakai.service");
    assert!(unit_path.is_file());
    let unit_body = std::fs::read_to_string(&unit_path).unwrap();
    assert!(
        unit_body.contains("WantedBy=default.target"),
        "headless/non-Omarchy unit must target default.target:\n{unit_body}"
    );
    assert!(
        !unit_body.contains("WantedBy=graphical-session.target")
            && !unit_body.contains("PartOf=graphical-session.target")
            && !unit_body.contains("After=graphical-session.target"),
        "headless/non-Omarchy unit must not bind graphical-session.target:\n{unit_body}"
    );
    assert!(!home.join(".config/omarchy").exists(), "must not create Omarchy files when Omarchy is absent");
    assert!(!home.join(".config/hypr").exists(), "must not create Hyprland files when Hyprland is absent");
    assert!(install_stdout.contains("Start a chat with: omakai"), "{install_stdout}");
    assert!(!install_stdout.contains("samurai in the bar"), "{install_stdout}");
    assert!(install_stdout.contains("loginctl enable-linger linuxuser"), "{install_stdout}");

    // 2. `--check` on that non-Omarchy headless install exits 0, skips desktop hooks, and shows linger guidance.
    let local_bin = home.join(".local/bin");
    let check_out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--check", "--no-model"])
        .env("HOME", &home)
        .env("USER", "linuxuser")
        .env("PATH", format!("{}:{}:/usr/bin:/bin", local_bin.display(), stub_bin.display()))
        .env("OMARCHY_PATH", &no_omarchy)
        .env("SYSTEMCTL_LOG", &systemctl_log)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let check_stdout = String::from_utf8_lossy(&check_out.stdout);
    assert_eq!(check_out.status.code(), Some(0), "{check_stdout}");
    assert!(check_stdout.contains("Omakai is installed."), "{check_stdout}");
    assert!(!check_stdout.contains("  missing  "), "nothing should be missing:\n{check_stdout}");
    assert!(check_stdout.contains("loginctl enable-linger linuxuser"), "{check_stdout}");

    // 3. When a display is present (`DISPLAY=:0`), linger guidance is omitted, and a non-Omarchy
    //    desktop still uses `WantedBy=default.target`.
    let gui_check_out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--check", "--no-model"])
        .env("HOME", &home)
        .env("USER", "linuxuser")
        .env("DISPLAY", ":0")
        .env("PATH", format!("{}:{}:/usr/bin:/bin", local_bin.display(), stub_bin.display()))
        .env("OMARCHY_PATH", &no_omarchy)
        .env("SYSTEMCTL_LOG", &systemctl_log)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let gui_stdout = String::from_utf8_lossy(&gui_check_out.stdout);
    assert_eq!(gui_check_out.status.code(), Some(0), "{gui_stdout}");
    assert!(!gui_stdout.contains("loginctl enable-linger"), "{gui_stdout}");
}

#[test]
fn systemd_unit_target_follows_omarchy_graphical_vs_generic_and_uninstall_cleans_wants() {
    let dir = tempfile::tempdir().unwrap();
    let stage = dir.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    omakai_testkit::write_executable(&stage.join("omakai"), "#!/bin/sh\nexit 0\n");
    omakai_testkit::write_executable(&stage.join("omakaid"), "#!/bin/sh\nexit 0\n");

    // 1. Non-Omarchy graphical desktop (`DISPLAY=:0`, no `omarchy`) uses `WantedBy=default.target`
    //    without `PartOf=graphical-session.target`.
    let generic_bin = dir.path().join("generic-bin");
    let generic_home = dir.path().join("generic-home");
    std::fs::create_dir_all(&generic_bin).unwrap();
    std::fs::create_dir_all(&generic_home).unwrap();
    omakai_testkit::write_executable(&generic_bin.join("systemctl"), "#!/bin/sh\nexit 0\n");

    let out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--from-dir"])
        .arg(&stage)
        .arg("--no-model")
        .env("HOME", &generic_home)
        .env("DISPLAY", ":0")
        .env("PATH", format!("{}:/usr/bin:/bin", generic_bin.display()))
        .env("OMARCHY_PATH", dir.path().join("no-omarchy"))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let generic_unit =
        std::fs::read_to_string(generic_home.join(".config/systemd/user/omakai.service")).unwrap();
    assert!(generic_unit.contains("WantedBy=default.target"), "{generic_unit}");
    assert!(!generic_unit.contains("PartOf=graphical-session.target"), "{generic_unit}");
    assert!(!generic_unit.contains("After=graphical-session.target"), "{generic_unit}");

    // 2. Omarchy graphical desktop (`have omarchy` + `DISPLAY=:0`) retains `graphical-session.target`.
    let omarchy_bin = dir.path().join("omarchy-bin");
    let omarchy_home = dir.path().join("omarchy-home");
    std::fs::create_dir_all(&omarchy_bin).unwrap();
    std::fs::create_dir_all(&omarchy_home).unwrap();
    omakai_testkit::write_executable(&omarchy_bin.join("systemctl"), "#!/bin/sh\nexit 0\n");
    omakai_testkit::write_executable(&omarchy_bin.join("omarchy"), "#!/bin/sh\nexit 0\n");

    let out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--from-dir"])
        .arg(&stage)
        .args(["--no-model", "--no-bind"])
        .env("HOME", &omarchy_home)
        .env("DISPLAY", ":0")
        .env("PATH", format!("{}:/usr/bin:/bin", omarchy_bin.display()))
        .env("OMARCHY_PATH", dir.path().join("no-omarchy"))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let omarchy_unit_path = omarchy_home.join(".config/systemd/user/omakai.service");
    let omarchy_unit = std::fs::read_to_string(&omarchy_unit_path).unwrap();
    assert!(omarchy_unit.contains("WantedBy=graphical-session.target"), "{omarchy_unit}");
    assert!(omarchy_unit.contains("PartOf=graphical-session.target"), "{omarchy_unit}");
    assert!(omarchy_unit.contains("After=graphical-session.target"), "{omarchy_unit}");

    // 3. Re-running/upgrading an Omarchy desktop over SSH (`DISPLAY` and `WAYLAND_DISPLAY`
    //    both unset, while `omarchy` is on `PATH`) MUST retain `graphical-session.target`
    //    rather than rewriting the unit to `default.target`.
    let ssh_out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--from-dir"])
        .arg(&stage)
        .args(["--no-model", "--no-bind"])
        .env("HOME", &omarchy_home)
        .env("PATH", format!("{}:/usr/bin:/bin", omarchy_bin.display()))
        .env("OMARCHY_PATH", dir.path().join("no-omarchy"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        ssh_out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ssh_out.stdout),
        String::from_utf8_lossy(&ssh_out.stderr)
    );
    let omarchy_ssh_unit = std::fs::read_to_string(&omarchy_unit_path).unwrap();
    assert!(
        omarchy_ssh_unit.contains("WantedBy=graphical-session.target"),
        "Omarchy over SSH must retain WantedBy=graphical-session.target:\n{omarchy_ssh_unit}"
    );
    assert!(
        omarchy_ssh_unit.contains("PartOf=graphical-session.target"),
        "Omarchy over SSH must retain PartOf=graphical-session.target:\n{omarchy_ssh_unit}"
    );
    assert!(
        omarchy_ssh_unit.contains("After=graphical-session.target"),
        "Omarchy over SSH must retain After=graphical-session.target:\n{omarchy_ssh_unit}"
    );
    assert!(
        !omarchy_ssh_unit.contains("WantedBy=default.target"),
        "Omarchy over SSH must not rewrite unit to default.target:\n{omarchy_ssh_unit}"
    );

    // 4. Fresh install over SSH on an Omarchy machine (`DISPLAY`/`WAYLAND_DISPLAY` unset)
    //    also writes `graphical-session.target`.
    let omarchy_ssh_fresh_home = dir.path().join("omarchy-ssh-fresh-home");
    std::fs::create_dir_all(&omarchy_ssh_fresh_home).unwrap();
    let fresh_ssh_out = Command::new("bash")
        .arg(INSTALLER)
        .args(["--from-dir"])
        .arg(&stage)
        .args(["--no-model", "--no-bind"])
        .env("HOME", &omarchy_ssh_fresh_home)
        .env("PATH", format!("{}:/usr/bin:/bin", omarchy_bin.display()))
        .env("OMARCHY_PATH", dir.path().join("no-omarchy"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        fresh_ssh_out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&fresh_ssh_out.stdout),
        String::from_utf8_lossy(&fresh_ssh_out.stderr)
    );
    let fresh_ssh_unit = std::fs::read_to_string(
        omarchy_ssh_fresh_home.join(".config/systemd/user/omakai.service"),
    )
    .unwrap();
    assert!(fresh_ssh_unit.contains("WantedBy=graphical-session.target"), "{fresh_ssh_unit}");
    assert!(fresh_ssh_unit.contains("PartOf=graphical-session.target"), "{fresh_ssh_unit}");
    assert!(fresh_ssh_unit.contains("After=graphical-session.target"), "{fresh_ssh_unit}");

    // 5. `uninstall.sh` cleans up both `graphical-session.target.wants/omakai.service` and
    //    `default.target.wants/omakai.service` symlinks even without a live user bus.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let user_units = omarchy_home.join(".config/systemd/user");
        let graph_wants = user_units.join("graphical-session.target.wants");
        let def_wants = user_units.join("default.target.wants");
        std::fs::create_dir_all(&graph_wants).unwrap();
        std::fs::create_dir_all(&def_wants).unwrap();
        symlink(&omarchy_unit_path, graph_wants.join("omakai.service")).unwrap();
        symlink(&omarchy_unit_path, def_wants.join("omakai.service")).unwrap();

        // Simulate unreachable systemd user bus (`systemctl` exits 1).
        omakai_testkit::write_executable(&omarchy_bin.join("systemctl"), "#!/bin/sh\nexit 1\n");
        let un_out = Command::new("bash")
            .arg(UNINSTALLER)
            .env("HOME", &omarchy_home)
            .env("PATH", format!("{}:/usr/bin:/bin", omarchy_bin.display()))
            .env("OMARCHY_PATH", dir.path().join("no-omarchy"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(un_out.status.code(), Some(0), "{}", String::from_utf8_lossy(&un_out.stderr));
        assert!(
            std::fs::symlink_metadata(graph_wants.join("omakai.service")).is_err(),
            "graphical-session.target.wants symlink must be removed"
        );
        assert!(
            std::fs::symlink_metadata(def_wants.join("omakai.service")).is_err(),
            "default.target.wants symlink must be removed"
        );
    }
}

#[test]
fn get_sh_on_aarch64_explains_x86_64_only_tarballs_and_hints_from_source() {
    let dir = tempfile::tempdir().unwrap();
    let stub_bin = dir.path().join("bin");
    std::fs::create_dir_all(&stub_bin).unwrap();

    // Stub `uname` reporting Linux aarch64 and `curl` returning 404 on tarball downloads.
    omakai_testkit::write_executable(
        &stub_bin.join("uname"),
        "#!/bin/sh\nif [ \"$1\" = \"-s\" ]; then echo Linux; elif [ \"$1\" = \"-m\" ]; then echo aarch64; else echo Linux; fi\n",
    );
    omakai_testkit::write_executable(
        &stub_bin.join("curl"),
        "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    */releases/latest) printf 'https://github.com/example/omakai/releases/tag/v0.2.0'; exit 0 ;;\n  esac\ndone\nexit 22\n",
    );

    // 1. With `OMAKAI_VERSION` pinned on aarch64, fails with an explicit x86_64-only + `--from-source` hint.
    let pinned = Command::new("bash")
        .arg(GET_SH)
        .env("PATH", format!("{}:/usr/bin:/bin", stub_bin.display()))
        .env("OMAKAI_VERSION", "0.2.0")
        .env_remove("OMAKAI_FROM_SOURCE")
        .output()
        .unwrap();
    assert_ne!(pinned.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&pinned.stderr);
    assert!(stderr.contains("x86_64 only"), "expected x86_64-only explanation, got:\n{stderr}");
    assert!(stderr.contains("--from-source"), "expected --from-source hint, got:\n{stderr}");

    // 2. Unpinned on aarch64 with `cargo` present logs the clear x86_64-only message and falls back to source build.
    omakai_testkit::write_executable(&stub_bin.join("cargo"), "#!/bin/sh\nexit 0\n");
    omakai_testkit::write_executable(
        &stub_bin.join("git"),
        "#!/bin/sh\necho 'stubbed git clone' >&2\nexit 1\n",
    );
    let fallback = Command::new("bash")
        .arg(GET_SH)
        .env("PATH", format!("{}:/usr/bin:/bin", stub_bin.display()))
        .env_remove("OMAKAI_VERSION")
        .env_remove("OMAKAI_FROM_SOURCE")
        .output()
        .unwrap();
    let fb_stdout = String::from_utf8_lossy(&fallback.stdout);
    let fb_stderr = String::from_utf8_lossy(&fallback.stderr);
    assert!(fb_stderr.contains("x86_64 only"), "stderr:\n{fb_stderr}");
    assert!(
        fb_stdout.contains("Building Omakai from source") && fb_stderr.contains("stubbed git clone"),
        "stdout:\n{fb_stdout}\nstderr:\n{fb_stderr}"
    );
}
