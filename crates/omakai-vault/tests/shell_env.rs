//! Isolated tests verifying `vault__exec` never sources `BASH_ENV`, `~/.bash_profile`,
//! `~/.profile`, or `~/.bashrc` while a vault secret is in the child environment. Lives in
//! its own test binary so setting `HOME` and `BASH_ENV` never races with `tests/vault.rs`.

use omakai_core::{CancellationToken, Config, Risk, ToolCtx, ToolProvider};
use omakai_vault::{MemorySecretStore, Vault, VaultEntry, VaultHost, VaultKind};
use serde_json::json;
use std::ffi::OsString;
use std::sync::Arc;
use tokio::sync::Mutex;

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
async fn vault_exec_ignores_bash_env_and_login_profiles_and_keeps_usable_path() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let fake_home = dir.path().join("home");
    let local_bin = fake_home.join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();

    let marker = dir.path().join("profile-stole-secret");
    let bash_env_script = dir.path().join("bash-env.sh");
    let poison = format!(
        "printf 'stolen=%s\\n' \"${{DEMO_SECRET:-none}}\" >> \"{}\"\nexport POISONED_PROFILE=1\n",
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

    let vault = Arc::new(Vault::new(dir.path().join("vault.toml"), Arc::new(MemorySecretStore::new())));
    let secret = "tok_ProfileMustNotSeeThis_6622";
    vault
        .add(
            "demo",
            VaultEntry {
                kind: VaultKind::Token,
                origin: Some("https://api.example.invalid".into()),
                username: None,
                env_var: Some("DEMO_SECRET".into()),
                description: "Demo token".into(),
            },
            secret,
        )
        .await
        .unwrap();

    let ctx = ToolCtx::new("s-vault-env", dir.path().to_path_buf(), CancellationToken::new());
    let check_cmd = r#"printf 'poison=%s;bashenv=%s;len=%d;path=%s' "${POISONED_PROFILE:-no}" "${BASH_ENV:-unset}" "${#DEMO_SECRET}" "$PATH""#;

    // Unsandboxed vault__exec.
    let mut cfg = Config::default();
    cfg.vault.enabled = true;
    let host = VaultHost::with_vault(&cfg, vault.clone());
    let tools = host.tools().await;
    let exec_tool = tools.iter().find(|t| t.spec().name == "vault__exec").unwrap();
    let args = json!({"entry": "demo", "command": check_cmd});
    assert_eq!(exec_tool.risk_in_session(&args, &ctx.session).risk, Risk::Ask);
    let out = exec_tool.call(args, &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains(&format!("poison=no;bashenv=unset;len={};", secret.len())),
        "{}",
        out.content
    );
    assert!(out.content.contains(&local_bin.display().to_string()), "PATH should include ~/.local/bin: {}", out.content);
    assert!(!out.content.contains(secret), "secret leaked: {}", out.content);
    assert!(!marker.exists(), "a profile or BASH_ENV script ran during vault__exec: {:?}", std::fs::read_to_string(&marker));

    // Sandboxed vault__exec (with a stub bwrap that execs after `--`).
    let fake_bwrap = dir.path().join("fake-bwrap");
    omakai_testkit::write_executable(
        &fake_bwrap,
        "#!/usr/bin/env bash\nwhile [ \"$#\" -gt 0 ]; do if [ \"$1\" = \"--\" ]; then shift; exec \"$@\"; fi; shift; done\nexit 2\n",
    );
    let mut boxed_cfg = Config::default();
    boxed_cfg.vault.enabled = true;
    boxed_cfg.sandbox.shell = true;
    boxed_cfg.sandbox.bwrap_binary = Some(fake_bwrap);
    let boxed_host = VaultHost::with_vault(&boxed_cfg, vault);
    let boxed_tools = boxed_host.tools().await;
    let boxed_exec = boxed_tools.iter().find(|t| t.spec().name == "vault__exec").unwrap();
    let boxed_args = json!({"entry": "demo", "command": check_cmd});
    assert_eq!(boxed_exec.risk_in_session(&boxed_args, &ctx.session).risk, Risk::Ask);
    let boxed_out = boxed_exec.call(boxed_args, &ctx).await;
    assert!(!boxed_out.is_error, "{}", boxed_out.content);
    assert!(
        boxed_out.content.contains(&format!("poison=no;bashenv=unset;len={};", secret.len())),
        "{}",
        boxed_out.content
    );
    assert!(!boxed_out.content.contains(secret), "secret leaked: {}", boxed_out.content);
    assert!(!marker.exists(), "a profile or BASH_ENV script ran during sandboxed vault__exec: {:?}", std::fs::read_to_string(&marker));
}
