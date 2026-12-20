//! Isolated tests for non-login shell execution (`bash --noprofile --norc -c`, `BASH_ENV`
//! cleared, usable `PATH`) in `ShellTool`. Lives in its own test binary so setting `HOME`
//! and `BASH_ENV` never races with other tests in `tests/tools.rs`.

use omakai_core::{CancellationToken, Config, ToolCtx};
use omakai_omarchy::{Catalog, Options, core_tools_with};
use serde_json::json;
use std::ffi::OsString;
use tokio::sync::Mutex;

const FIXTURE: &str = include_str!("fixtures/commands.json");

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn set(vars: &[(&'static str, Option<&std::ffi::OsStr>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for (key, val) in vars {
            saved.push((*key, std::env::var_os(key)));
            // SAFETY: serialized by `ENV_LOCK` inside this dedicated integration test binary.
            unsafe {
                match val {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, val) in self.saved.drain(..).rev() {
            // SAFETY: serialized by `ENV_LOCK` inside this dedicated integration test binary.
            unsafe {
                match val {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shell_tool_ignores_bash_env_and_login_profiles_and_keeps_usable_path() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let local_bin = fake_home.join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();

    let marker = dir.path().join("profile-ran");
    let bash_env_script = dir.path().join("bash-env.sh");
    let poison = format!(
        "echo poisoned >> \"{}\"\nexport POISONED_PROFILE=1\n",
        marker.display()
    );
    std::fs::write(&bash_env_script, &poison).unwrap();
    for rc in [".bash_profile", ".bash_login", ".profile", ".bashrc"] {
        std::fs::write(fake_home.join(rc), &poison).unwrap();
    }

    let _guard = EnvGuard::set(&[
        ("HOME", Some(fake_home.as_os_str())),
        ("BASH_ENV", Some(bash_env_script.as_os_str())),
    ]);

    let options = Options {
        catalog: Some(Catalog::from_json(FIXTURE).unwrap()),
        bin_dirs: None,
        runtime_dir: Some(dir.path().join("run")),
        launch_grace: None,
    };

    // Unsandboxed ShellTool.
    let tools = core_tools_with(&Config::default(), options.clone()).await;
    let shell = &tools[2];
    let ctx = ToolCtx::new("s-env", dir.path().to_path_buf(), CancellationToken::new());
    let out = shell
        .call(json!({"command": "printf 'poison=%s;bashenv=%s;path=%s' \"${POISONED_PROFILE:-no}\" \"${BASH_ENV:-unset}\" \"$PATH\""}), &ctx)
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("poison=no;bashenv=unset;"), "{}", out.content);
    assert!(out.content.contains(&local_bin.display().to_string()), "PATH should include ~/.local/bin: {}", out.content);
    assert!(!marker.exists(), "a profile or BASH_ENV script ran: {:?}", std::fs::read_to_string(&marker));

    // Sandboxed ShellTool (with a stub bwrap that execs after `--`).
    let fake_bwrap = dir.path().join("fake-bwrap");
    omakai_testkit::write_executable(
        &fake_bwrap,
        "#!/usr/bin/env bash\nwhile [ \"$#\" -gt 0 ]; do if [ \"$1\" = \"--\" ]; then shift; exec \"$@\"; fi; shift; done\nexit 2\n",
    );
    let mut boxed_cfg = Config::default();
    boxed_cfg.sandbox.shell = true;
    boxed_cfg.sandbox.bwrap_binary = Some(fake_bwrap);
    let boxed_tools = core_tools_with(&boxed_cfg, options).await;
    let boxed_shell = &boxed_tools[2];
    let boxed_out = boxed_shell
        .call(json!({"command": "printf 'poison=%s;bashenv=%s' \"${POISONED_PROFILE:-no}\" \"${BASH_ENV:-unset}\""}), &ctx)
        .await;
    assert!(!boxed_out.is_error, "{}", boxed_out.content);
    assert_eq!(boxed_out.content, "poison=no;bashenv=unset");
    assert!(!marker.exists(), "a profile or BASH_ENV script ran inside sandbox: {:?}", std::fs::read_to_string(&marker));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_write_guard_keeps_home_and_sensitive_dirs_read_only_even_when_cwd_is_home() {
    let Some(abi) = omakai_omarchy::landlock::landlock_abi() else {
        return;
    };
    if abi < omakai_omarchy::landlock::MIN_ABI {
        return;
    }

    let _lock = ENV_LOCK.lock().await;
    // Place fake HOME outside `/tmp` so `/tmp` allow-rule does not cover it.
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let root = tempfile::tempdir_in(&exe_dir).unwrap();
    let fake_home = root.path().join("home");
    for rel in [".ssh", ".config/omakai", ".local/state/omakai", ".config/hypr"] {
        std::fs::create_dir_all(fake_home.join(rel)).unwrap();
    }
    std::fs::write(fake_home.join(".bashrc"), "# original\n").unwrap();

    let _guard = EnvGuard::set(&[("HOME", Some(fake_home.as_os_str()))]);

    let options = Options {
        catalog: Some(Catalog::from_json(FIXTURE).unwrap()),
        bin_dirs: None,
        runtime_dir: Some(root.path().join("run")),
        launch_grace: None,
    };
    let mut cfg = Config::default();
    cfg.sandbox.write_guard = true;
    let shell = core_tools_with(&cfg, options).await.remove(2);

    // cwd == $HOME: Landlock must NOT add $HOME as writable.
    let ctx = ToolCtx::new("s-home-ll", fake_home.clone(), CancellationToken::new());

    // Reading ~/.bashrc still works.
    let read_out = shell.call(json!({ "command": "cat .bashrc" }), &ctx).await;
    assert!(!read_out.is_error && read_out.content.contains("# original"), "{}", read_out.content);

    // Writing to $HOME and sensitive subpaths must all fail with EACCES/EPERM.
    for target in [
        fake_home.join("evil.txt"),
        fake_home.join(".bashrc"),
        fake_home.join(".ssh/authorized_keys"),
        fake_home.join(".config/omakai/config.toml"),
        fake_home.join(".local/state/omakai/state.db"),
        fake_home.join(".config/hypr/hyprland.conf"),
    ] {
        let out = shell
            .call(json!({ "command": format!("echo pwn >> '{}'", target.display()) }), &ctx)
            .await;
        assert!(out.is_error, "expected write to {} to fail: {}", target.display(), out.content);
    }
    assert_eq!(std::fs::read_to_string(fake_home.join(".bashrc")).unwrap(), "# original\n");
    assert!(!fake_home.join("evil.txt").exists());
}
